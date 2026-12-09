//! Text runs: a full-text index whose live writes cost what they change.
//!
//! Since 0.21.0. Feature bit `0x2000000`, key tags `0x80` and `0x81`.
//!
//! The head tier (tag `0x75`) writes one B-tree entry per `(term, document)`
//! and one term-statistics entry per term. Both keys begin with the term, so
//! every distinct word of a row lands on a different page: a 1 KB row with 61
//! words changed about 114 pages (measured on 0.20.1).
//!
//! A text index in this form writes three shapes instead:
//!
//! * **Pending entry** `[0x80][index][sequence]`: ONE entry per row, holding
//!   that row's terms. Rows saved together are neighbours on the same pages.
//! * **Run** `[0x81][index][run]...`: when the pending entries pass
//!   [`PENDING_LIMIT`], their postings are sorted by term and written as one
//!   run. The run number comes before the term, so a run fills its own pages
//!   back to back. A run is a sequence of BLOCKS; one block is one B-tree
//!   entry of up to [`BLOCK_LIMIT`] bytes holding many terms, each with its
//!   postings, the terms front-coded against the one before.
//! * **Manifest** `[0x80][index]`: the list of runs, oldest first, and the
//!   state of the merge in progress.
//!
//! Eight runs of one level merge into one run of the next level. The merged
//! run is written first, then the manifest switches to it, then the old runs
//! are deleted (Law 3). A merge advances by a bounded number of bytes per
//! flush, so no commit pays for a whole merge.
//!
//! ## One posting, two facts
//!
//! A posting carries `v = tf * 2 + f`. `tf` is the term frequency; `tf = 0`
//! is a tombstone. `f` is 1 when the same `(term, row)` was live in an OLDER
//! source at the moment this posting was written. Reading: the newest source
//! that holds `(term, row)` decides. Counting: each posting contributes
//! `[tf > 0] - f` to the term's document frequency, which is the change it
//! made, so the sum over all sources is the exact number of live rows.
//! A merge of neighbouring sources keeps the newest `tf` and the oldest `f`,
//! which leaves that sum unchanged; a result with `tf = 0` and `f = 0` says
//! nothing and is dropped.
//!
//! Norm rows (`0x76`) and corpus statistics (`0x78`) are written at the save,
//! as in the head tier: a norm key is the row's sequence, so new rows are
//! neighbours there too.
//!
//! Named sacrifices (Law 4): a term is looked up in every run, not in one
//! place; a query reads the pending entries; a merge step holds one term's
//! postings in memory.
use super::*;
use crate::collections::{corrupt, has_prefix, ordered, read_ordered, IndexId, Result};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

pub(crate) const PENDING: u8 = 0x80;
pub(crate) const RUN: u8 = 0x81;
pub(crate) const RUN_FEATURE: u64 = 0x2000000;
const FORMAT: u8 = 1;
/// Pending entries are flushed into a run when they hold this many bytes.
pub(crate) const PENDING_LIMIT: u64 = 128 * 1024;
/// Runs of one level that merge into one run of the next.
const MERGE_FAN: usize = 8;

/// The flush limit in force. `SEKEJAP_TEXT_PENDING_LIMIT` overrides it for a
/// whole process, so a test can reach merges with a small table.
fn pending_limit() -> u64 {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("SEKEJAP_TEXT_PENDING_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(PENDING_LIMIT)
    })
}
/// The flush limit for this database: the limit in force, or less when the
/// database may write only a small WAL per transaction. A flush writes its
/// run and the bounded work below in the one transaction of the save that
/// caused it, and all of that has to fit the WAL allowance.
fn flush_limit(db: &Database) -> u64 {
    let allowance = db.store().map_or(u64::MAX, |store| store.wal_allowance());
    pending_limit().min(allowance / 16).max(512)
}
/// Bytes of merged output one flush may write.
fn merge_budget(db: &Database) -> u64 {
    4 * flush_limit(db)
}
/// Bytes of retired runs one flush may delete.
fn drop_budget(db: &Database) -> u64 {
    8 * flush_limit(db)
}
/// Rows one batch of the sorted build may publish in one transaction: their
/// norms must fit the WAL allowance with room to spare.
fn build_batch_rows(db: &Database) -> usize {
    let allowance = db.store().map_or(u64::MAX, |store| store.wal_allowance());
    build_rows().min((allowance / 2 / 96) as usize).max(64)
}

/// Does a text index CREATED by this process take this form? An existing
/// index is never changed by this switch (Law 8).
static CREATE_RUNS: AtomicBool = AtomicBool::new(true);

pub fn create_runs() -> bool {
    // `SEKEJAP_TEXT_RUNS=0` keeps new indexes in the head-tier form, for the
    // tests that pin that form's bytes.
    CREATE_RUNS.load(AtomicOrdering::Relaxed)
        && std::env::var_os("SEKEJAP_TEXT_RUNS").is_none_or(|v| v != "0")
}
pub fn set_create_runs(on: bool) -> bool {
    CREATE_RUNS.swap(on, AtomicOrdering::Relaxed)
}

pub(crate) fn enabled(db: &Database) -> bool {
    db.index_header
        .is_some_and(|header| header.features & RUN_FEATURE != 0)
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn read_varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes
            .get(*at)
            .ok_or_else(|| corrupt("text run varint is truncated"))?;
        *at += 1;
        if shift >= 64 {
            return Err(corrupt("text run varint overflows 64 bits"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// `[0x80][index]`: the manifest, and the prefix of every pending entry.
pub(crate) fn pending_prefix(id: IndexId) -> Vec<u8> {
    index_prefix(PENDING, id)
}
fn pending_key(id: IndexId, sequence: u64) -> Vec<u8> {
    let mut key = pending_prefix(id);
    key.extend(ordered(sequence));
    key
}
fn run_prefix(id: IndexId, run: u64) -> Vec<u8> {
    let mut key = index_prefix(RUN, id);
    key.extend(ordered(run));
    key
}
const BLOCK: u8 = 1;
const STATS: u8 = 2;
/// The largest block value. A leaf record must stay under 4,052 bytes with
/// its key, and the longest block key is under 160 bytes.
const BLOCK_LIMIT: usize = 1024;
/// The largest dictionary block. Small, because a word lookup and every far
/// seek of a dictionary walk decode one block from its start: measured, 127
/// such seeks per typo-tolerant search over 6 runs.
const DICT_LIMIT: usize = 512;
/// Every this-many dictionary entries, one is written whole and its offset
/// kept at the end of the block.
const DICT_RESTART: u64 = 8;

/// `[0x81][index][run][1]`: every block of a run.
fn block_prefix(id: IndexId, run: u64) -> Vec<u8> {
    let mut key = run_prefix(id, run);
    key.push(BLOCK);
    key
}
/// `[0x81][index][run][1][term][NUL]`: every block that BEGINS with `term`.
fn block_term_prefix(id: IndexId, run: u64, term: &[u8]) -> Vec<u8> {
    let mut key = block_prefix(id, run);
    key.extend_from_slice(term);
    key.push(0);
    key
}
/// A block is keyed by its first term and that term's first row in it, so
/// blocks ascend by `(term, row)`.
fn block_key(id: IndexId, run: u64, term: &[u8], first: u64) -> Vec<u8> {
    let mut key = block_term_prefix(id, run, term);
    key.extend(ordered(first));
    key
}
/// `[0x81][index][run][2]`: the run's DICTIONARY: every term once, with
/// `(positive, over)`, in blocks keyed by their first term. A word lookup or
/// a dictionary walk reads these and never the postings.
fn dict_prefix(id: IndexId, run: u64) -> Vec<u8> {
    let mut key = run_prefix(id, run);
    key.push(STATS);
    key
}
fn dict_key(id: IndexId, run: u64, term: &[u8]) -> Vec<u8> {
    let mut key = dict_prefix(id, run);
    key.extend_from_slice(term);
    key
}
const WORDS: u8 = 3;
/// `[0x81][index][run 0][3][term][NUL]`: the WORD LIST of the index. Run
/// numbers start at 1, so run 0 names no run. The list and the recent words
/// (below) together have every term that was ever flushed into a run. A walk
/// over the words of the index (typo-tolerant and prefix search) reads the
/// list, the recent words and the pending entries, and not one dictionary
/// per run, so its cost does not grow with the number of runs. Nothing
/// removes a term, so a term whose rows are all gone stays and a reader
/// skips it when its document frequency is zero.
fn words_prefix(id: IndexId) -> Vec<u8> {
    let mut key = run_prefix(id, 0);
    key.push(WORDS);
    key
}
fn words_key(id: IndexId, term: &[u8]) -> Vec<u8> {
    let mut key = words_prefix(id);
    key.extend_from_slice(term);
    key.push(0);
    key
}
const RECENT: u8 = 4;
/// `[0x81][index][run 0][4][run][chunk]`: the RECENT WORDS. A flush writes
/// the terms it brings that neither the word list nor an earlier chunk has,
/// as one or more chunks of sorted, front-coded words. Adding a word to the
/// sorted word list changes the page it falls in, so words added one flush
/// at a time would each change a page of their own. Kept here first and
/// added together once there are [`RECENT_WORDS`] of them, many fall into
/// each page and the page is written once for all of them. A reader holds
/// the recent words in memory, so their number is bounded.
fn recent_prefix(id: IndexId) -> Vec<u8> {
    let mut key = run_prefix(id, 0);
    key.push(RECENT);
    key
}
fn recent_key(id: IndexId, run: u64, chunk: u64) -> Vec<u8> {
    let mut key = recent_prefix(id);
    key.extend(ordered(run));
    key.extend(ordered(chunk));
    key
}
/// Recent words are added to the word list when there are this many.
const RECENT_WORDS: usize = 16 * 1024;
/// The number in force. `SEKEJAP_TEXT_RECENT_WORDS` overrides it for a whole
/// process, so a test with few words reaches the step that adds them.
fn recent_limit() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("SEKEJAP_TEXT_RECENT_WORDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(RECENT_WORDS)
    })
}
/// The largest chunk of recent words, in bytes.
const RECENT_CHUNK: usize = 2048;

/// Sorted words as chunks: `[FORMAT][varint n]` then `(shared, length,
/// suffix)` per word, each word against the one before it in the chunk.
fn encode_words(words: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    let mut body: Vec<u8> = Vec::new();
    let mut count = 0u64;
    let mut previous: &[u8] = &[];
    let mut close = |body: &mut Vec<u8>, count: &mut u64| {
        if *count != 0 {
            let mut value = vec![FORMAT];
            put_varint(&mut value, *count);
            value.extend_from_slice(body);
            chunks.push(value);
            body.clear();
            *count = 0;
        }
    };
    for word in words {
        if body.len() + word.len() + 4 > RECENT_CHUNK {
            close(&mut body, &mut count);
            previous = &[];
        }
        let shared = previous.iter().zip(word.iter()).take_while(|(a, b)| a == b).count();
        put_varint(&mut body, shared as u64);
        put_varint(&mut body, (word.len() - shared) as u64);
        body.extend_from_slice(&word[shared..]);
        count += 1;
        previous = word;
    }
    close(&mut body, &mut count);
    chunks
}
fn decode_words(v: &[u8], out: &mut Vec<Vec<u8>>) -> Result<()> {
    if v.first() != Some(&FORMAT) {
        return Err(corrupt("unknown text recent-words format"));
    }
    let mut at = 1;
    let count = read_varint(v, &mut at)?;
    let mut previous: Vec<u8> = Vec::new();
    for _ in 0..count {
        let shared = read_varint(v, &mut at)? as usize;
        let length = read_varint(v, &mut at)? as usize;
        if shared > previous.len() || v.len() - at < length {
            return Err(corrupt("text recent-words chunk overruns"));
        }
        previous.truncate(shared);
        previous.extend_from_slice(&v[at..at + length]);
        at += length;
        out.push(previous.clone());
    }
    if at != v.len() {
        return Err(corrupt("text recent-words chunk has trailing bytes"));
    }
    Ok(())
}
/// Every recent word of `id`, in no order and possibly repeated, and the
/// keys that hold them.
fn recent_words(db: &Database, id: IndexId) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let prefix = recent_prefix(id);
    let mut words = Vec::new();
    let mut keys = Vec::new();
    let mut iter = db.store()?.range(&prefix)?;
    while let Some((key, value)) = iter.peek_ref()? {
        if !has_prefix(key, &prefix) {
            break;
        }
        keys.push(key.to_vec());
        decode_words(value, &mut words)?;
        iter.step();
    }
    Ok((words, keys))
}

fn varint_len(mut value: u64) -> usize {
    let mut n = 1;
    while value >= 0x80 {
        value >>= 7;
        n += 1;
    }
    n
}

pub(crate) type Record = (Vec<u8>, Vec<(u64, u32)>);

/// Decode one block into `(term, postings)` records, ascending by term.
fn decode_block(v: &[u8], out: &mut Vec<Record>) -> Result<()> {
    out.clear();
    if v.first() != Some(&FORMAT) {
        return Err(corrupt("unknown text run block format"));
    }
    let mut at = 1;
    let n = read_varint(v, &mut at)?;
    if n == 0 || n > v.len() as u64 {
        return Err(corrupt("text run block record count"));
    }
    let mut previous: Vec<u8> = Vec::new();
    for record in 0..n {
        let shared = read_varint(v, &mut at)? as usize;
        let len = read_varint(v, &mut at)? as usize;
        let end = at
            .checked_add(len)
            .filter(|end| *end <= v.len())
            .ok_or_else(|| corrupt("text run block term is truncated"))?;
        if shared > previous.len() {
            return Err(corrupt("text run block term prefix"));
        }
        let mut term = previous[..shared].to_vec();
        term.extend_from_slice(&v[at..end]);
        at = end;
        if record != 0 && term <= previous {
            return Err(corrupt("text run block terms do not ascend"));
        }
        let count = read_varint(v, &mut at)?;
        if count == 0 || count > (v.len() - at) as u64 {
            return Err(corrupt("text run block posting count"));
        }
        let mut postings = Vec::with_capacity(count as usize);
        let mut sequence = 0u64;
        for _ in 0..count {
            let delta = read_varint(v, &mut at)?;
            let value = read_varint(v, &mut at)?;
            if delta == 0 || value == 0 || value > u64::from(u32::MAX) {
                return Err(corrupt("text run block posting bounds"));
            }
            sequence = sequence
                .checked_add(delta)
                .ok_or_else(|| corrupt("text run block sequence overflow"))?;
            postings.push((sequence, value as u32));
        }
        previous = term.clone();
        out.push((term, postings));
    }
    if at != v.len() {
        return Err(corrupt("text run block has trailing bytes"));
    }
    Ok(())
}

/// The last block of a run whose key is at or before `key`.
fn block_at_or_before(
    db: &Database,
    blocks: &[u8],
    key: &[u8],
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut to = key.to_vec();
    to.push(0);
    let mut walk = db.store()?.range_reverse(&to)?;
    Ok(match walk.peek_ref()? {
        Some((k, v)) if has_prefix(k, blocks) => Some((k.to_vec(), v.to_vec())),
        _ => None,
    })
}

/// Skip one varint.
fn skip_varint(v: &[u8], at: &mut usize) -> Result<()> {
    loop {
        let byte = *v
            .get(*at)
            .ok_or_else(|| corrupt("text run varint is truncated"))?;
        *at += 1;
        if byte & 0x80 == 0 {
            return Ok(());
        }
    }
}

/// Find `term` in one block without decoding the other terms' postings.
///
/// Returns its postings, if the block holds it, and whether a LATER block
/// could hold more of it: true only when no term of this block is above it.
fn scan_block(
    v: &[u8],
    term: &[u8],
    name: &mut Vec<u8>,
) -> Result<(Option<Vec<(u64, u32)>>, bool)> {
    if v.first() != Some(&FORMAT) {
        return Err(corrupt("unknown text run block format"));
    }
    let mut at = 1;
    let n = read_varint(v, &mut at)?;
    name.clear();
    let mut found = None;
    for _ in 0..n {
        let shared = read_varint(v, &mut at)? as usize;
        let len = read_varint(v, &mut at)? as usize;
        let end = at
            .checked_add(len)
            .filter(|end| *end <= v.len())
            .ok_or_else(|| corrupt("text run block term is truncated"))?;
        if shared > name.len() {
            return Err(corrupt("text run block term prefix"));
        }
        name.truncate(shared);
        name.extend_from_slice(&v[at..end]);
        at = end;
        let count = read_varint(v, &mut at)?;
        match name.as_slice().cmp(term) {
            Ordering::Less => {
                for _ in 0..count.saturating_mul(2) {
                    skip_varint(v, &mut at)?;
                }
            }
            Ordering::Equal => {
                if count > (v.len() - at) as u64 {
                    return Err(corrupt("text run block posting count"));
                }
                let mut postings = Vec::with_capacity(count as usize);
                let mut sequence = 0u64;
                for _ in 0..count {
                    let delta = read_varint(v, &mut at)?;
                    let value = read_varint(v, &mut at)?;
                    if delta == 0 || value == 0 || value > u64::from(u32::MAX) {
                        return Err(corrupt("text run block posting bounds"));
                    }
                    sequence = sequence
                        .checked_add(delta)
                        .ok_or_else(|| corrupt("text run block sequence overflow"))?;
                    postings.push((sequence, value as u32));
                }
                found = Some(postings);
            }
            // A later term: nothing of `term` follows in this run.
            Ordering::Greater => return Ok((found, false)),
        }
    }
    Ok((found, true))
}

fn count_pair(postings: &[(u64, u32)]) -> (u64, u64) {
    let positive = postings.iter().filter(|(_, v)| v >> 1 != 0).count() as u64;
    let over = postings.iter().filter(|(_, v)| v & 1 == 1).count() as u64;
    (positive, over)
}

/// `(positive, over)` of `term` in one run: postings with `tf > 0`, and
/// postings that replaced a live older one. One dictionary block is read.
fn term_counts(db: &Database, id: IndexId, run: u64, term: &[u8]) -> Result<Option<(u64, u64)>> {
    let Some((_, value)) =
        block_at_or_before(db, &dict_prefix(id, run), &dict_key(id, run, term))?
    else {
        return Ok(None);
    };
    dict_find(&value, term)
}

/// The frame of one dictionary block: where its entries begin and end, how
/// many there are, and its restart offsets.
struct DictFrame {
    count: u64,
    body: usize,
    end: usize,
    restarts: usize,
}

impl DictFrame {
    fn open(v: &[u8]) -> Result<Self> {
        if v.first() != Some(&FORMAT) {
            return Err(corrupt("unknown text run dictionary format"));
        }
        let mut at = 1;
        let count = read_varint(v, &mut at)?;
        if count == 0 || v.len() < at + 2 {
            return Err(corrupt("text run dictionary term count"));
        }
        let restarts = usize::from(u16::from_le_bytes([v[v.len() - 2], v[v.len() - 1]]));
        let end = (v.len() - 2)
            .checked_sub(restarts * 2)
            .filter(|end| *end >= at)
            .ok_or_else(|| corrupt("text run dictionary restart table"))?;
        if restarts as u64 != count.div_ceil(DICT_RESTART) {
            return Err(corrupt("text run dictionary restart count"));
        }
        Ok(Self {
            count,
            body: at,
            end,
            restarts,
        })
    }

    /// Where restart `i` begins.
    fn offset(&self, v: &[u8], i: usize) -> Result<usize> {
        let at = self.end + i * 2;
        let offset = self.body + usize::from(u16::from_le_bytes([v[at], v[at + 1]]));
        if offset >= self.end {
            return Err(corrupt("text run dictionary restart offset"));
        }
        Ok(offset)
    }

    /// The term written whole at restart `i`.
    fn term<'v>(&self, v: &'v [u8], i: usize) -> Result<&'v [u8]> {
        let mut at = self.offset(v, i)?;
        let shared = read_varint(v, &mut at)?;
        let len = read_varint(v, &mut at)? as usize;
        let end = at
            .checked_add(len)
            .filter(|end| *end <= self.end)
            .ok_or_else(|| corrupt("text run dictionary term is truncated"))?;
        if shared != 0 {
            return Err(corrupt("text run dictionary restart is not whole"));
        }
        Ok(&v[at..end])
    }

    /// The last restart whose term is at or before `from`, if any.
    fn floor(&self, v: &[u8], from: &[u8]) -> Result<Option<usize>> {
        let (mut low, mut high) = (0, self.restarts);
        while low < high {
            let mid = (low + high) / 2;
            if self.term(v, mid)? <= from {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low.checked_sub(1))
    }
}

/// Find `term` in one dictionary block: a jump to the restart before it,
/// then at most [`DICT_RESTART`] entries.
fn dict_find(v: &[u8], term: &[u8]) -> Result<Option<(u64, u64)>> {
    let frame = DictFrame::open(v)?;
    let Some(restart) = frame.floor(v, term)? else {
        return Ok(None);
    };
    let mut at = frame.offset(v, restart)?;
    let mut name: Vec<u8> = Vec::new();
    while at < frame.end {
        let shared = read_varint(v, &mut at)? as usize;
        let len = read_varint(v, &mut at)? as usize;
        let end = at
            .checked_add(len)
            .filter(|end| *end <= frame.end)
            .ok_or_else(|| corrupt("text run dictionary term is truncated"))?;
        if shared > name.len() {
            return Err(corrupt("text run dictionary term prefix"));
        }
        name.truncate(shared);
        name.extend_from_slice(&v[at..end]);
        at = end;
        let positive = read_varint(v, &mut at)?;
        let over = read_varint(v, &mut at)?;
        match name.as_slice().cmp(term) {
            Ordering::Less => {}
            Ordering::Equal => return Ok(Some((positive, over))),
            Ordering::Greater => return Ok(None),
        }
    }
    Ok(None)
}

/// Writes a run: terms in ascending order, each with ascending postings.
struct BlockWriter {
    id: IndexId,
    run: u64,
    body: Vec<u8>,
    records: u64,
    first: Option<(Vec<u8>, u64)>,
    previous: Vec<u8>,
    bytes: u64,
    out: Vec<(Vec<u8>, Vec<u8>)>,
    /// The dictionary block being filled.
    dict: Vec<u8>,
    dict_terms: u64,
    dict_first: Vec<u8>,
    dict_previous: Vec<u8>,
    /// Offsets in `dict` of the entries written whole (every
    /// [`DICT_RESTART`]th), so a reader can jump instead of stepping.
    dict_restarts: Vec<u16>,
    /// One record's postings while they are packed; kept between terms.
    packed: Vec<u8>,
}

impl BlockWriter {
    fn new(id: IndexId, run: u64) -> Self {
        Self {
            id,
            run,
            body: Vec::new(),
            records: 0,
            first: None,
            previous: Vec::new(),
            bytes: 0,
            out: Vec::new(),
            dict: Vec::new(),
            dict_terms: 0,
            dict_first: Vec::new(),
            dict_previous: Vec::new(),
            dict_restarts: Vec::new(),
            packed: Vec::new(),
        }
    }

    fn close_dict(&mut self) {
        if self.dict_terms == 0 {
            return;
        }
        let key = dict_key(self.id, self.run, &self.dict_first);
        let mut value = Vec::with_capacity(self.dict.len() + 4);
        value.push(FORMAT);
        put_varint(&mut value, self.dict_terms);
        value.extend_from_slice(&self.dict);
        for offset in &self.dict_restarts {
            value.extend_from_slice(&offset.to_le_bytes());
        }
        value.extend_from_slice(&(self.dict_restarts.len() as u16).to_le_bytes());
        self.bytes += (key.len() + value.len()) as u64;
        self.out.push((key, value));
        self.dict.clear();
        self.dict_terms = 0;
        self.dict_previous.clear();
        self.dict_restarts.clear();
    }

    fn close(&mut self) {
        let Some((term, first)) = self.first.take() else {
            return;
        };
        let key = block_key(self.id, self.run, &term, first);
        let mut value = Vec::with_capacity(self.body.len() + 4);
        value.push(FORMAT);
        put_varint(&mut value, self.records);
        value.extend_from_slice(&self.body);
        self.bytes += (key.len() + value.len()) as u64;
        self.out.push((key, value));
        self.body.clear();
        self.records = 0;
        self.previous.clear();
    }

    fn term(&mut self, term: &[u8], postings: &[(u64, u32)]) -> Result<()> {
        let mut at = 0;
        let mut chunks = 0;
        let mut last = 0u64;
        while at < postings.len() {
            let shared = if self.records == 0 {
                0
            } else {
                self.previous
                    .iter()
                    .zip(term)
                    .take_while(|(a, b)| a == b)
                    .count()
            };
            let suffix = &term[shared..];
            let head = varint_len(shared as u64) + varint_len(suffix.len() as u64) + suffix.len() + 5;
            let room = BLOCK_LIMIT.saturating_sub(self.body.len() + head);
            let mut packed = std::mem::take(&mut self.packed);
            packed.clear();
            let mut count = 0u64;
            let mut previous = 0u64;
            let start = at;
            while at < postings.len() {
                let (sequence, v) = postings[at];
                if v == 0 || sequence <= last {
                    return Err(corrupt("text run postings must ascend and say something"));
                }
                let width = varint_len(sequence - previous) + varint_len(u64::from(v));
                if packed.len() + width > room && (count > 0 || self.records > 0) {
                    break;
                }
                put_varint(&mut packed, sequence - previous);
                put_varint(&mut packed, u64::from(v));
                previous = sequence;
                last = sequence;
                count += 1;
                at += 1;
            }
            if count == 0 {
                self.packed = packed;
                self.close();
                continue;
            }
            if self.records == 0 {
                self.first = Some((term.to_vec(), postings[start].0));
            }
            put_varint(&mut self.body, shared as u64);
            put_varint(&mut self.body, suffix.len() as u64);
            self.body.extend_from_slice(suffix);
            put_varint(&mut self.body, count);
            self.body.extend_from_slice(&packed);
            self.packed = packed;
            self.records += 1;
            self.previous.clear();
            self.previous.extend_from_slice(term);
            chunks += 1;
            if at < postings.len() {
                self.close();
            }
        }
        if chunks != 0 {
            let (positive, over) = count_pair(postings);
            if self.dict.len() + term.len() + 24 > DICT_LIMIT {
                self.close_dict();
            }
            if self.dict_terms == 0 {
                self.dict_first = term.to_vec();
            }
            let shared = if self.dict_terms % DICT_RESTART == 0 {
                self.dict_restarts.push(self.dict.len() as u16);
                0
            } else {
                self.dict_previous
                    .iter()
                    .zip(term)
                    .take_while(|(a, b)| a == b)
                    .count()
            };
            put_varint(&mut self.dict, shared as u64);
            put_varint(&mut self.dict, (term.len() - shared) as u64);
            self.dict.extend_from_slice(&term[shared..]);
            put_varint(&mut self.dict, positive);
            put_varint(&mut self.dict, over);
            self.dict_terms += 1;
            self.dict_previous.clear();
            self.dict_previous.extend_from_slice(term);
        }
        Ok(())
    }

    fn finish(mut self) -> (Vec<(Vec<u8>, Vec<u8>)>, u64) {
        self.close();
        self.close_dict();
        (self.out, self.bytes)
    }
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub(crate) no: u64,
    pub(crate) level: u32,
    pub(crate) bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Merge {
    /// Position of the first input in `runs`; the inputs are neighbours.
    start: usize,
    count: usize,
    out: u64,
    out_bytes: u64,
    /// The last term already merged; the next step resumes after it.
    cursor: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Manifest {
    next_run: u64,
    pub(crate) pending_bytes: u64,
    /// Oldest first.
    pub(crate) runs: Vec<Run>,
    merge: Option<Merge>,
    /// Retired runs whose entries are still being deleted.
    dropping: Vec<u64>,
}

impl Manifest {
    fn encode(&self) -> Vec<u8> {
        let mut v = vec![FORMAT];
        put_varint(&mut v, self.next_run);
        put_varint(&mut v, self.pending_bytes);
        put_varint(&mut v, self.runs.len() as u64);
        for run in &self.runs {
            put_varint(&mut v, run.no);
            put_varint(&mut v, u64::from(run.level));
            put_varint(&mut v, run.bytes);
        }
        match &self.merge {
            None => v.push(0),
            Some(m) => {
                v.push(1);
                put_varint(&mut v, m.start as u64);
                put_varint(&mut v, m.count as u64);
                put_varint(&mut v, m.out);
                put_varint(&mut v, m.out_bytes);
                match &m.cursor {
                    None => put_varint(&mut v, 0),
                    Some(term) => {
                        put_varint(&mut v, term.len() as u64 + 1);
                        v.extend_from_slice(term);
                    }
                }
            }
        }
        put_varint(&mut v, self.dropping.len() as u64);
        for run in &self.dropping {
            put_varint(&mut v, *run);
        }
        v
    }

    fn decode(v: &[u8]) -> Result<Self> {
        if v.first() != Some(&FORMAT) {
            return Err(corrupt("unknown text run manifest format"));
        }
        let mut at = 1;
        let next_run = read_varint(v, &mut at)?;
        let pending_bytes = read_varint(v, &mut at)?;
        let n = read_varint(v, &mut at)?;
        if n > v.len() as u64 {
            return Err(corrupt("text run manifest run count"));
        }
        let mut runs = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let no = read_varint(v, &mut at)?;
            let level = u32::try_from(read_varint(v, &mut at)?)
                .map_err(|_| corrupt("text run level"))?;
            let bytes = read_varint(v, &mut at)?;
            if no == 0 || no >= next_run {
                return Err(corrupt("text run number out of bounds"));
            }
            runs.push(Run { no, level, bytes });
        }
        let merge = match v.get(at) {
            Some(0) => {
                at += 1;
                None
            }
            Some(1) => {
                at += 1;
                let start = read_varint(v, &mut at)? as usize;
                let count = read_varint(v, &mut at)? as usize;
                let out = read_varint(v, &mut at)?;
                let out_bytes = read_varint(v, &mut at)?;
                let len = read_varint(v, &mut at)? as usize;
                let cursor = if len == 0 {
                    None
                } else {
                    let end = at
                        .checked_add(len - 1)
                        .filter(|end| *end <= v.len())
                        .ok_or_else(|| corrupt("text run merge cursor is truncated"))?;
                    let term = v[at..end].to_vec();
                    at = end;
                    Some(term)
                };
                if count < 2
                    || start.checked_add(count).is_none_or(|end| end > runs.len())
                    || out == 0
                    || out >= next_run
                {
                    return Err(corrupt("text run merge is out of bounds"));
                }
                Some(Merge {
                    start,
                    count,
                    out,
                    out_bytes,
                    cursor,
                })
            }
            _ => return Err(corrupt("text run manifest merge state")),
        };
        let n = read_varint(v, &mut at)?;
        if n > v.len() as u64 {
            return Err(corrupt("text run manifest drop count"));
        }
        let mut dropping = Vec::with_capacity(n as usize);
        for _ in 0..n {
            dropping.push(read_varint(v, &mut at)?);
        }
        if at != v.len() {
            return Err(corrupt("text run manifest has trailing bytes"));
        }
        Ok(Self {
            next_run,
            pending_bytes,
            runs,
            merge,
            dropping,
        })
    }
}

/// The manifest of `id`, or `None` when the index is in the head-tier form.
pub(crate) fn manifest(db: &Database, id: IndexId) -> Result<Option<Manifest>> {
    if !enabled(db) {
        return Ok(None);
    }
    db.store()?
        .get(&pending_prefix(id))?
        .map(|bytes| Manifest::decode(&bytes))
        .transpose()
}

fn put_manifest(db: &mut Database, id: IndexId, m: &Manifest) -> Result<()> {
    db.writer()?.put(&pending_prefix(id), &m.encode())?;
    Ok(())
}

/// Give a new, empty text index this form. Same transaction as its creation.
pub(crate) fn create(db: &mut Database, id: IndexId) -> Result<()> {
    db.enable_index_feature(RUN_FEATURE)?;
    put_manifest(
        db,
        id,
        &Manifest {
            next_run: 1,
            ..Manifest::default()
        },
    )
}

// ---------------------------------------------------------------------------
// Pending entries
// ---------------------------------------------------------------------------

fn encode_entry(terms: &[(&str, u32)]) -> Vec<u8> {
    let mut v = vec![FORMAT];
    put_varint(&mut v, terms.len() as u64);
    for (term, value) in terms {
        put_varint(&mut v, term.len() as u64);
        v.extend_from_slice(term.as_bytes());
        put_varint(&mut v, u64::from(*value));
    }
    v
}

/// Visit `(term, v)` of one pending entry, in ascending term order. The
/// visitor returns `false` to stop early.
fn visit_entry(v: &[u8], mut each: impl FnMut(&str, u32) -> bool) -> Result<()> {
    if v.first() != Some(&FORMAT) {
        return Err(corrupt("unknown text pending entry format"));
    }
    let mut at = 1;
    let n = read_varint(v, &mut at)?;
    let mut previous: Option<&str> = None;
    for _ in 0..n {
        let len = read_varint(v, &mut at)? as usize;
        let end = at
            .checked_add(len)
            .filter(|end| *end <= v.len())
            .ok_or_else(|| corrupt("text pending term is truncated"))?;
        let term = std::str::from_utf8(&v[at..end])
            .map_err(|_| corrupt("text pending term is not UTF-8"))?;
        at = end;
        let value = u32::try_from(read_varint(v, &mut at)?)
            .map_err(|_| corrupt("text pending posting bounds"))?;
        if value == 0 || previous.is_some_and(|p| p >= term) {
            return Err(corrupt("text pending entry order"));
        }
        previous = Some(term);
        if !each(term, value) {
            return Ok(());
        }
    }
    if at != v.len() {
        return Err(corrupt("text pending entry has trailing bytes"));
    }
    Ok(())
}

/// Visit every pending entry of `id` as `(sequence, value bytes)`.
fn scan_pending(
    db: &Database,
    id: IndexId,
    mut each: impl FnMut(u64, &[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let prefix = pending_prefix(id);
    for row in db.store()?.range(&prefix)? {
        let (key, value) = row?;
        if !has_prefix(&key, &prefix) {
            break;
        }
        if key.len() == prefix.len() {
            continue; // the manifest
        }
        let mut at = prefix.len();
        let sequence = read_ordered(&key, &mut at)?;
        if at != key.len() || sequence == 0 {
            return Err(corrupt("text pending key identity"));
        }
        each(sequence, &key, &value)?;
    }
    Ok(())
}

/// What a reader holds about one index in this form: its manifest and its
/// pending postings by term. Built once per handle and per write (it lives
/// in `Database::text_runs_cache`, emptied by every mutation).
pub(crate) struct Cached {
    pub(crate) manifest: Manifest,
    /// Pending postings: term -> `(row, v)`, rows ascending.
    pending: BTreeMap<Vec<u8>, Vec<(u64, u32)>>,
    /// The pending terms and the recent words in order, for a walk over the
    /// words.
    pending_terms: Vec<Vec<u8>>,
    /// Document frequencies already summed, and the runs whose dictionary
    /// lists the term. A reader of the term opens only those runs: a word of
    /// few rows is held by few runs, and seeking into every other run found
    /// nothing at the cost of a descent and a block scan each.
    df: std::sync::Mutex<std::collections::HashMap<String, (u64, std::sync::Arc<[u64]>)>>,
    /// The last word walk this view answered: its tokens, whether typos were
    /// allowed, and the result. A search compiles its expansion and then
    /// prepares it, which is the same walk twice in a row.
    pub(crate) expansion:
        std::sync::Mutex<Option<(Vec<(String, bool)>, bool, super::fuzzy::Expansion)>>,
}

/// The reader's view of `id`, or `None` when the index is in the head-tier
/// form.
pub(crate) fn view(db: &Database, id: IndexId) -> Result<Option<std::sync::Arc<Cached>>> {
    if !enabled(db) {
        return Ok(None);
    }
    if let Some((_, found)) = db
        .text_runs_cache
        .borrow()
        .iter()
        .find(|(known, _)| *known == id)
    {
        return Ok(found.clone());
    }
    let loaded = match manifest(db, id)? {
        None => None,
        Some(manifest) => {
            let mut pending: BTreeMap<Vec<u8>, Vec<(u64, u32)>> = BTreeMap::new();
            scan_pending(db, id, |sequence, _, value| {
                visit_entry(value, |term, v| {
                    pending
                        .entry(term.as_bytes().to_vec())
                        .or_default()
                        .push((sequence, v));
                    true
                })
            })?;
            // What a word walk merges with the word list: the pending terms
            // and the recent words, in order, each once.
            let (mut pending_terms, _) = recent_words(db, id)?;
            pending_terms.extend(pending.keys().cloned());
            pending_terms.sort_unstable();
            pending_terms.dedup();
            Some(std::sync::Arc::new(Cached {
                manifest,
                pending,
                pending_terms,
                df: Default::default(),
                expansion: Default::default(),
            }))
        }
    };
    db.text_runs_cache.borrow_mut().push((id, loaded.clone()));
    Ok(loaded)
}

impl Cached {
    /// The exact document frequency of `term`: the sum of what every posting
    /// changed, over the runs and the pending entries.
    pub(crate) fn df(&self, db: &Database, id: IndexId, term: &str) -> Result<u64> {
        Ok(self.term(db, id, term)?.0)
    }

    /// The runs that hold `term`, oldest first.
    pub(crate) fn holders(&self, db: &Database, id: IndexId, term: &str) -> Result<std::sync::Arc<[u64]>> {
        Ok(self.term(db, id, term)?.1)
    }

    fn term(&self, db: &Database, id: IndexId, term: &str) -> Result<(u64, std::sync::Arc<[u64]>)> {
        if let Some(known) = self.df.lock().unwrap().get(term) {
            return Ok(known.clone());
        }
        let mut total = 0i64;
        let mut holders = Vec::new();
        for run in &self.manifest.runs {
            if let Some((positive, over)) = term_counts(db, id, run.no, term.as_bytes())? {
                total += positive as i64 - over as i64;
                holders.push(run.no);
            }
        }
        if let Some(postings) = self.pending.get(term.as_bytes()) {
            let (positive, over) = count_pair(postings);
            total += positive as i64 - over as i64;
        }
        let total = u64::try_from(total)
            .map_err(|_| corrupt("text run document frequency is negative"))?;
        let known = (total, std::sync::Arc::from(holders));
        self.df.lock().unwrap().insert(term.to_owned(), known.clone());
        Ok(known)
    }
}

// ---------------------------------------------------------------------------
// The write
// ---------------------------------------------------------------------------

/// One row's change, for an index in this form. The counterpart of the head
/// tier's `apply_transition`, with the same checks against the norm row.
pub(super) fn apply(
    db: &mut Database,
    index: &IndexInfo,
    entity: EntityId,
    old: Option<&Analysis>,
    new: Option<&Analysis>,
    mut m: Manifest,
) -> Result<()> {
    let id = index.id;
    let norm_key = norm_key(id, entity.sequence);
    // Head row first; it overrides a packed block. The block is read only
    // for a row that had an old value: an insert is a new sequence, which no
    // build has packed. A delete reads it even under a head row, because
    // deleting that row would uncover the block's length.
    let head = db.store()?.get(&norm_key)?;
    let in_block = if old.is_some() && (head.is_none() || new.is_none()) {
        packed_length(db, id, entity.sequence)?
    } else {
        None
    };
    let persisted = match head.as_deref() {
        Some(bytes) => decode_norm(bytes, true)?,
        None => in_block,
    };
    let contributed = persisted.is_some();
    if let Some(length) = persisted {
        let old = old.ok_or_else(|| corrupt("text norm exists for absent old value"))?;
        if length != old.length {
            return Err(corrupt("text norm disagrees with primary text"));
        }
    } else if old.is_some() && index.state == IndexState::Ready {
        return Err(corrupt("ready text index is missing a document norm"));
    }
    let old = if contributed { old } else { None };

    // Which terms of this row are live in a run? The pending entry, when
    // there is one, already says (`f = 1`); otherwise it is every term of the
    // contributed old value.
    let pending_key = pending_key(id, entity.sequence);
    let existing = db.store()?.get(&pending_key)?;
    let mut base: BTreeSet<String> = BTreeSet::new();
    match &existing {
        Some(bytes) => visit_entry(bytes, |term, v| {
            if v & 1 == 1 {
                base.insert(term.to_owned());
            }
            true
        })?,
        None => {
            if let Some(old) = old {
                base.extend(old.terms.keys().cloned());
            }
        }
    }
    let mut terms: BTreeMap<&str, u32> = BTreeMap::new();
    for term in &base {
        terms.insert(term.as_str(), 1);
    }
    if let Some(new) = new {
        for (term, tf) in &new.terms {
            if *tf == 0 || *tf > u32::MAX / 2 {
                return Err(corrupt("text posting frequency bounds"));
            }
            let live = u32::from(base.contains(term.as_str()));
            terms.insert(term.as_str(), tf * 2 + live);
        }
    }
    let before = existing.as_ref().map_or(0, |v| pending_key.len() + v.len()) as u64;
    let after = if terms.is_empty() {
        if existing.is_some() {
            db.writer()?.delete(&pending_key)?;
        }
        0
    } else {
        let list: Vec<(&str, u32)> = terms.into_iter().collect();
        let value = encode_entry(&list);
        db.writer()?.put(&pending_key, &value)?;
        (pending_key.len() + value.len()) as u64
    };
    m.pending_bytes = m.pending_bytes.saturating_sub(before) + after;

    // Norm and corpus, exactly as the head tier keeps them.
    let mut corpus = read_corpus(db, id)?;
    let old_length = old.map_or(0, |a| u64::from(a.length));
    let new_length = new.map_or(0, |a| u64::from(a.length));
    if contributed && (corpus.documents == 0 || corpus.tokens < old_length) {
        return Err(corrupt("text corpus statistics underflow"));
    }
    let was = corpus_pair(corpus);
    corpus.documents = corpus.documents - u64::from(contributed) + u64::from(new.is_some());
    corpus.tokens = (corpus.tokens - old_length)
        .checked_add(new_length)
        .ok_or_else(|| corrupt("text token count overflow"))?;
    match new {
        Some(analysis) if !contributed || u64::from(analysis.length) != old_length => {
            db.writer()?.put(&norm_key, &analysis.length.to_be_bytes())?
        }
        Some(_) => {}
        // The block cannot be rewritten for one document; the empty head
        // value says the document is gone.
        None if in_block.is_some() => db.writer()?.put(&norm_key, &[])?,
        None if contributed => {
            db.writer()?.delete(&norm_key)?;
        }
        None => {}
    }
    if corpus_pair(corpus) != was {
        put_corpus(db, id, corpus)?;
    }

    if m.pending_bytes >= flush_limit(db) {
        flush(db, id, &mut m)?;
        maintain(db, id, &mut m)?;
    }
    put_manifest(db, id, &m)
}

fn corpus_pair(corpus: Corpus) -> (u64, u64) {
    (corpus.documents, corpus.tokens)
}

/// A chunk of rows for an index that is being built over rows that already
/// exist. The rows that have not contributed yet are written as one run,
/// with their norms and the corpus counts, and never pass through pending
/// entries: that would write an entry per row, a manifest per row and a
/// corpus record per row, and then delete the entries again at the flush.
///
/// A row that has a norm has contributed through a live write and is left
/// alone. A chunk too small to be worth a run of its own takes the row by
/// row path.
pub(super) fn build(
    db: &mut Database,
    index: &IndexInfo,
    documents: Vec<(EntityId, Option<Analysis>)>,
) -> Result<()> {
    let id = index.id;
    let size: u64 = documents
        .iter()
        .filter_map(|(_, analysis)| analysis.as_ref())
        .flat_map(|analysis| analysis.terms.keys())
        .map(|term| term.len() as u64 + 6)
        .sum();
    // Blocks exist only where a sorted build wrote them; without any, a
    // head row alone says whether a row has contributed.
    let blocks = has_norm_blocks(db, id)?;
    let contributed = |db: &Database, sequence: u64| -> Result<bool> {
        Ok(match db.store()?.get(&norm_key(id, sequence))? {
            Some(bytes) => decode_norm(&bytes, true)?.is_some(),
            None => blocks && packed_length(db, id, sequence)?.is_some(),
        })
    };
    if size < flush_limit(db) / 32 {
        for (entity, analysis) in documents {
            if contributed(db, entity.sequence)? {
                continue;
            }
            let manifest =
                manifest(db, id)?.ok_or_else(|| corrupt("text run manifest disappeared"))?;
            apply(db, index, entity, None, analysis.as_ref(), manifest)?;
        }
        return Ok(());
    }
    let mut m = manifest(db, id)?.ok_or_else(|| corrupt("text run manifest disappeared"))?;
    let mut corpus = read_corpus(db, id)?;
    let mut postings: Vec<(String, u64, u32)> = Vec::new();
    let mut norms: Vec<(u64, u32)> = Vec::new();
    for (entity, analysis) in documents {
        if contributed(db, entity.sequence)? {
            continue;
        }
        let Some(analysis) = analysis else { continue };
        norms.push((entity.sequence, analysis.length));
        corpus.documents = corpus
            .documents
            .checked_add(1)
            .ok_or_else(|| corrupt("text document count overflow"))?;
        corpus.tokens = corpus
            .tokens
            .checked_add(u64::from(analysis.length))
            .ok_or_else(|| corrupt("text token count overflow"))?;
        for (term, tf) in analysis.terms {
            if tf == 0 || tf > u32::MAX / 2 {
                return Err(corrupt("text posting frequency bounds"));
            }
            // No older posting of this row exists, so nothing is carried.
            postings.push((term, entity.sequence, tf * 2));
        }
    }
    if norms.is_empty() {
        return Ok(());
    }
    postings.sort_unstable();
    write_run(db, id, &mut m, &postings)?;
    for (sequence, length) in norms {
        db.writer()?.put(&norm_key(id, sequence), &length.to_be_bytes())?;
    }
    put_corpus(db, id, corpus)?;
    maintain(db, id, &mut m)?;
    put_manifest(db, id, &m)
}

/// The length a packed `0x7B` block holds for `sequence`, if any.
fn packed_length(db: &Database, id: IndexId, sequence: u64) -> Result<Option<u32>> {
    let key = segments::norm_block_key(id, segments::norm_block_of(sequence));
    match db.store()?.get(&key)? {
        Some(value) => segments::norm_in_block(&value, sequence),
        None => Ok(None),
    }
}

fn has_norm_blocks(db: &Database, id: IndexId) -> Result<bool> {
    let prefix = index_prefix(segments::NORM_BLOCK, id);
    let found = db.store()?.range(&prefix)?.next();
    Ok(match found {
        Some(row) => row?.0.starts_with(&prefix),
        None => false,
    })
}

/// Pack strictly ascending `(sequence, length)` pairs into `0x7B` blocks.
/// The first block may already hold earlier documents of the same build;
/// they are kept, and a document it already holds is refused.
fn write_norm_blocks(db: &mut Database, id: IndexId, norms: &[(u64, u32)]) -> Result<()> {
    let Some(&(first, _)) = norms.first() else {
        return Ok(());
    };
    let mut packer = segments::NormPacker::new();
    let first_block = segments::norm_block_of(first);
    if let Some(value) = db
        .store()?
        .get(&segments::norm_block_key(id, first_block))?
    {
        let mut held = Vec::new();
        segments::decode_norm_block(&value, &mut held)?;
        for (slot, length) in held {
            let sequence = first_block * segments::NORM_BLOCK_SPAN + slot as u64;
            if sequence >= first {
                return Err(corrupt("text norm block already holds a document being built"));
            }
            packer.push(sequence, length)?;
        }
    }
    for &(sequence, length) in norms {
        if let Some((block, value)) = packer.push(sequence, length)? {
            db.writer()?.put(&segments::norm_block_key(id, block), &value)?;
        }
    }
    if let Some((block, value)) = packer.finish()? {
        db.writer()?.put(&segments::norm_block_key(id, block), &value)?;
    }
    Ok(())
}

/// Turn every pending entry into one new run.
fn flush(db: &mut Database, id: IndexId, m: &mut Manifest) -> Result<()> {
    let mut postings: Vec<(String, u64, u32)> = Vec::new();
    let mut keys: Vec<Vec<u8>> = Vec::new();
    scan_pending(db, id, |sequence, key, value| {
        keys.push(key.to_vec());
        visit_entry(value, |term, v| {
            postings.push((term.to_owned(), sequence, v));
            true
        })
    })?;
    postings.sort_unstable();
    write_run(db, id, m, &postings)?;
    for key in keys {
        db.writer()?.delete(&key)?;
    }
    m.pending_bytes = 0;
    Ok(())
}

/// Write `postings`, ascending by `(term, row)`, as one new run of level 0,
/// and add the terms the index has not seen to its words.
fn write_run(
    db: &mut Database,
    id: IndexId,
    m: &mut Manifest,
    postings: &[(String, u64, u32)],
) -> Result<()> {
    let mut write = RunWrite::begin(db, id, m)?;
    let mut at = 0;
    let mut group: Vec<(u64, u32)> = Vec::new();
    while at < postings.len() {
        let term = postings[at].0.as_str();
        group.clear();
        while at < postings.len() && postings[at].0 == term {
            group.push((postings[at].1, postings[at].2));
            at += 1;
        }
        write.term(db, id, term.as_bytes(), &group, false)?;
    }
    write.finish(db, id, m, false).map(|_| ())
}

/// One run being written: its blocks, and the terms it brings that neither
/// the word list nor the recent words have yet.
struct RunWrite {
    run: u64,
    writer: BlockWriter,
    recent: Vec<Vec<u8>>,
    recent_keys: Vec<Vec<u8>>,
    words: Vec<Vec<u8>>,
    /// The index has no word yet, listed or recent: every term of this run
    /// is new, and the caller that knows the terms adds them (`build_sorted`).
    fresh: bool,
    /// A word-list key being built; kept between terms.
    key: Vec<u8>,
}

impl RunWrite {
    fn begin(db: &Database, id: IndexId, m: &Manifest) -> Result<Self> {
        let (mut recent, recent_keys) = recent_words(db, id)?;
        recent.sort_unstable();
        recent.dedup();
        let prefix = words_prefix(id);
        let listed = match db.store()?.range(&prefix)?.next() {
            Some(row) => row?.0.starts_with(&prefix),
            None => false,
        };
        Ok(Self {
            run: m.next_run,
            writer: BlockWriter::new(id, m.next_run),
            fresh: !listed && recent.is_empty(),
            recent,
            recent_keys,
            words: Vec::new(),
            key: prefix,
        })
    }

    /// The next term, in ascending order, with its postings ascending by row.
    fn term(&mut self, db: &Database, id: IndexId, term: &[u8], postings: &[(u64, u32)], whole: bool) -> Result<()> {
        // A whole-table build into an index with no words adds every term
        // itself afterwards, from the names it already holds.
        if !(whole && self.fresh) && self.recent.binary_search_by(|known| known.as_slice().cmp(term)).is_err() {
            self.key.truncate(words_prefix(id).len());
            self.key.extend_from_slice(term);
            self.key.push(0);
            if db.store()?.get(&self.key)?.is_none() {
                self.words.push(term.to_vec());
            }
        }
        self.writer.term(term, postings)
    }

    /// Put the run's entries and its words, and list the run in `m`. The
    /// caller saves the manifest.
    ///
    /// `whole` is the sorted build of a whole table: the run can be larger
    /// than one transaction may write, so the entries are committed as they
    /// go (a run the manifest does not list is read by no one), every new
    /// word goes straight into the word list, and the run takes the level
    /// its size has. Returns the commits made.
    fn finish(self, db: &mut Database, id: IndexId, m: &mut Manifest, whole: bool) -> Result<usize> {
        let Self { run, writer, mut recent, recent_keys, words, .. } = self;
        let (out, bytes) = writer.finish();
        let mut commits = 0;
        let mut step = |db: &mut Database, n: usize| -> Result<()> {
            let _ = n;
            if whole && db.wal_step_spent() {
                db.commit()?;
                commits += 1;
            }
            Ok(())
        };
        for (n, (key, value)) in out.into_iter().enumerate() {
            db.writer()?.put(&key, &value)?;
            step(db, n)?;
        }
        if whole {
            for (n, word) in words.iter().enumerate() {
                db.writer()?.put(&words_key(id, word), &[])?;
                step(db, n)?;
            }
        } else if recent.len() + words.len() < recent_limit() || db.wal_step_spent() {
            // The new words join the recent words, as chunks of their own.
            for (chunk, value) in encode_words(&words).into_iter().enumerate() {
                db.writer()?.put(&recent_key(id, run, chunk as u64), &value)?;
            }
        } else {
            // Enough of them: every recent word goes into the word list, lowest
            // first, so that the words of one page are added together. A save
            // may write only so much; when this one has, the words not yet
            // added stay recent and the next flush goes on.
            recent.extend(words);
            recent.sort_unstable();
            let mut added = 0;
            while added < recent.len() && !(added % 64 == 0 && db.wal_step_spent()) {
                db.writer()?.put(&words_key(id, &recent[added]), &[])?;
                added += 1;
            }
            for key in recent_keys {
                db.writer()?.delete(&key)?;
            }
            for (chunk, value) in encode_words(&recent[added..]).into_iter().enumerate() {
                db.writer()?.put(&recent_key(id, run, chunk as u64), &value)?;
            }
        }
        if bytes != 0 {
            m.next_run = run.checked_add(1).ok_or_else(|| corrupt("text run number overflow"))?;
            m.runs.push(Run {
                no: run,
                level: if whole { level_of(bytes) } else { 0 },
                bytes,
            });
        }
        Ok(commits)
    }
}

/// The level a run of `bytes` would have reached through merges: level 0 is
/// one flush, and each level is [`MERGE_FAN`] times the one below. A run
/// written whole by a build takes this level, so that the small runs of
/// later saves merge among themselves first and not with it.
fn level_of(bytes: u64) -> u32 {
    let mut level = 0;
    let mut size = pending_limit().max(1);
    while size < bytes && level < 20 {
        size = size.saturating_mul(MERGE_FAN as u64);
        level += 1;
    }
    level
}

/// Postings one batch of the sorted build holds in memory, 16 bytes each.
const BUILD_POSTINGS: usize = 1 << 21;
/// Rows one batch of the sorted build publishes. Their norms are written in
/// the one transaction that lists the batch's run.
const BUILD_ROWS: usize = 100_000;
/// The number in force. `SEKEJAP_TEXT_BUILD_ROWS` overrides it for a whole
/// process, so a test with a small table builds it in several batches.
fn build_rows() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("SEKEJAP_TEXT_BUILD_ROWS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(BUILD_ROWS)
    })
}

/// Build the index over the rows of a table that already exist, from a clean
/// slate: `sorted_build_possible` has found that no row has contributed.
///
/// The rows are read in batches of at most [`BUILD_POSTINGS`] postings, so
/// the memory held does not grow with the table. Each batch is sorted by term
/// and written as ONE run, in key order. A table whose postings fit one batch
/// gets one run and no merge. Then one transaction lists the run, writes the
/// norms of the batch's rows, adds them to the corpus counts and moves the
/// build's cursor. A norm is what says a row has contributed, so a stop
/// between batches leaves every row either wholly in the index or not at
/// all, and the row by row builder can go on from the cursor.
pub(super) fn build_sorted(
    db: &mut Database,
    i: &mut IndexInfo,
    chunk_rows: usize,
    max_commits: Option<usize>,
) -> Result<usize> {
    let id = i.id;
    // Whatever an interrupted attempt left behind is read by no one: remove
    // it and begin with an empty manifest.
    loop {
        let mut keys = Vec::new();
        for tag in [PENDING, RUN, segments::NORM_BLOCK] {
            let prefix = index_prefix(tag, id);
            for row in db.store()?.range(&prefix)? {
                let (key, _) = row?;
                if !key.starts_with(&prefix) || keys.len() >= 4096 {
                    break;
                }
                keys.push(key);
            }
        }
        let last = keys.len() < 4096;
        for key in &keys {
            db.writer()?.delete(key)?;
        }
        if last {
            break;
        }
        db.commit()?;
    }
    create(db, id)?;
    let mut corpus = Corpus { documents: 0, tokens: 0 };
    if corpus_pair(read_corpus(db, id)?) != (0, 0) {
        put_corpus(db, id, corpus)?;
    }
    db.commit()?;

    let mut analyzer = build_analyzer(i);
    let mut after = 0u64;
    let mut commits = 0usize;
    loop {
        let mut postings: Vec<(u32, u64, u32)> = Vec::new();
        let mut norms: Vec<(u64, u32)> = Vec::new();
        let mut exhausted = false;
        let batch_rows = build_batch_rows(db);
        while !exhausted && postings.len() < BUILD_POSTINGS && norms.len() < batch_rows {
            let source: &Database = db;
            let index = &*i;
            let analyzer = &mut analyzer;
            let postings = &mut postings;
            let norms = &mut norms;
            let (last, done) =
                source.scan_collection_rows_from(index.collection, after, batch_rows.min(4096), |eid, row| {
                    let Some(length) = analyze_row_bytes_into(source, index, row, analyzer)? else {
                        return Ok(());
                    };
                    for &(term, tf) in analyzer.document() {
                        if tf == 0 || tf > u32::MAX / 2 {
                            return Err(corrupt("text posting frequency bounds"));
                        }
                        postings.push((term, eid.sequence, tf * 2));
                    }
                    norms.push((eid.sequence, length));
                    Ok(())
                })?;
            after = last;
            exhausted = done;
        }
        if !norms.is_empty() {
            // The analyzer numbers terms as it meets them; a run wants them
            // in the order of their bytes.
            let names = analyzer.names();
            let mut by_name: Vec<u32> = (0..names.len() as u32).collect();
            by_name.sort_unstable_by(|a, b| names[*a as usize].as_bytes().cmp(names[*b as usize].as_bytes()));
            let mut rank = vec![0u32; names.len()];
            for (place, term) in by_name.iter().enumerate() {
                rank[*term as usize] = place as u32;
            }
            postings.sort_unstable_by_key(|(term, row, _)| (rank[*term as usize], *row));
            let mut m = manifest(db, id)?.ok_or_else(|| corrupt("text run manifest disappeared"))?;
            let mut write = RunWrite::begin(db, id, &m)?;
            let mut group: Vec<(u64, u32)> = Vec::new();
            let mut at = 0;
            while at < postings.len() {
                let term = postings[at].0;
                group.clear();
                while at < postings.len() && postings[at].0 == term {
                    group.push((postings[at].1, postings[at].2));
                    at += 1;
                }
                write.term(db, id, names[term as usize].as_bytes(), &group, true)?;
            }
            drop(postings);
            let fresh = write.fresh;
            commits += write.finish(db, id, &mut m, true)?;
            if fresh {
                // Every name the analyzer holds is a term of this first
                // batch, and none is in the word list yet. In order, so the
                // list is written from its first page to its last.
                let mut key = words_prefix(id);
                let prefix = key.len();
                for (n, term) in by_name.iter().enumerate() {
                    key.truncate(prefix);
                    key.extend_from_slice(names[*term as usize].as_bytes());
                    key.push(0);
                    db.writer()?.put(&key, &[])?;
                    let _ = n;
                    if db.wal_step_spent() {
                        db.commit()?;
                        commits += 1;
                    }
                }
            }
            // One transaction: the run is listed, its rows have norms, the
            // corpus counts them and the cursor is past them. It starts on
            // its own, so that it has the whole allowance.
            db.commit()?;
            commits += 1;
            // The lengths go into packed blocks of 256 documents, one value
            // per block instead of one row per document. Rows ascend across
            // batches, so only a batch's first block can already exist: the
            // previous batch ended inside it.
            write_norm_blocks(db, id, &norms)?;
            for (_, length) in &norms {
                corpus.tokens = corpus
                    .tokens
                    .checked_add(u64::from(*length))
                    .ok_or_else(|| corrupt("text token count overflow"))?;
            }
            corpus.documents = corpus
                .documents
                .checked_add(norms.len() as u64)
                .ok_or_else(|| corrupt("text document count overflow"))?;
            put_corpus(db, id, corpus)?;
            put_manifest(db, id, &m)?;
        }
        let stop = !exhausted && max_commits.is_some_and(|n| commits + 1 >= n);
        i.state = if exhausted { IndexState::Ready } else { IndexState::Building { after } };
        db.save_index(i)?;
        db.commit()?;
        commits += 1;
        if exhausted || stop {
            return Ok((after as usize).div_ceil(chunk_rows.max(1)).max(1));
        }
    }
}

/// The bounded background work of one flush: delete retired runs, then
/// advance (or begin) a merge.
fn maintain(db: &mut Database, id: IndexId, m: &mut Manifest) -> Result<()> {
    drop_step(db, id, m, drop_budget(db))?;
    if m.merge.is_none() {
        let mut at = 0;
        while at + MERGE_FAN <= m.runs.len() {
            let level = m.runs[at].level;
            if m.runs[at..at + MERGE_FAN].iter().all(|r| r.level == level) {
                m.merge = Some(Merge {
                    start: at,
                    count: MERGE_FAN,
                    out: m.next_run,
                    out_bytes: 0,
                    cursor: None,
                });
                m.next_run += 1;
                break;
            }
            at += 1;
        }
    }
    if m.merge.is_some() {
        merge_step(db, id, m, merge_budget(db))?;
    }
    Ok(())
}

fn drop_step(db: &mut Database, id: IndexId, m: &mut Manifest, budget: u64) -> Result<()> {
    let mut spent = 0u64;
    while spent < budget {
        let Some(&run) = m.dropping.first() else {
            return Ok(());
        };
        let prefix = run_prefix(id, run);
        let mut keys = Vec::new();
        let mut finished = true;
        for row in db.store()?.range(&prefix)? {
            let (key, value) = row?;
            if !has_prefix(&key, &prefix) {
                break;
            }
            if spent >= budget {
                finished = false;
                break;
            }
            spent += (key.len() + value.len()) as u64;
            keys.push(key);
        }
        for key in keys {
            db.writer()?.delete(&key)?;
        }
        if !finished {
            return Ok(());
        }
        m.dropping.remove(0);
    }
    Ok(())
}

/// One input of a merge: a run read block by block, one record at a time.
struct Input<'a> {
    inner: RangeIter<'a>,
    blocks: Vec<u8>,
    queue: std::collections::VecDeque<Record>,
    scratch: Vec<Record>,
    done: bool,
}

impl Input<'_> {
    /// The term of the next record, loading the next block when needed.
    fn term(&mut self) -> Result<Option<&[u8]>> {
        while self.queue.is_empty() && !self.done {
            match self.inner.next() {
                Some(row) => {
                    let (key, value) = row?;
                    if !has_prefix(&key, &self.blocks) {
                        self.done = true;
                        break;
                    }
                    decode_block(&value, &mut self.scratch)?;
                    self.queue.extend(self.scratch.drain(..));
                }
                None => self.done = true,
            }
        }
        Ok(self.queue.front().map(|(term, _)| term.as_slice()))
    }
}

fn merge_step(db: &mut Database, id: IndexId, m: &mut Manifest, budget: u64) -> Result<()> {
    let merge = m.merge.clone().expect("a merge is in progress");
    let inputs: Vec<u64> = m.runs[merge.start..merge.start + merge.count]
        .iter()
        .map(|r| r.no)
        .collect();
    let mut writer = BlockWriter::new(id, merge.out);
    let mut cursor = merge.cursor.clone();
    let finished;
    {
        let store = db.store()?;
        let mut sources = Vec::with_capacity(inputs.len());
        for run in &inputs {
            let blocks = block_prefix(id, *run);
            let mut start = blocks.clone();
            let mut queue = std::collections::VecDeque::new();
            if let Some(term) = &cursor {
                // Every block that begins with `term` is `term ++ NUL ++ ...`,
                // so this is the first block that begins after it.
                start.extend_from_slice(term);
                start.push(1);
                // The block before that one may end with later terms.
                let mut walk = store.range_reverse(&start)?;
                if let Some((key, value)) = walk.peek_ref()? {
                    if has_prefix(key, &blocks) {
                        let mut records = Vec::new();
                        decode_block(value, &mut records)?;
                        queue.extend(records.into_iter().filter(|(t, _)| t > term));
                    }
                }
            }
            sources.push(Input {
                inner: store.range(&start)?,
                blocks,
                queue,
                scratch: Vec::new(),
                done: false,
            });
        }
        let mut lists: Vec<Vec<(u64, u32)>> = vec![Vec::new(); sources.len()];
        let mut merged: Vec<(u64, u32)> = Vec::new();
        loop {
            let mut lowest: Option<Vec<u8>> = None;
            for source in &mut sources {
                if let Some(term) = source.term()? {
                    if lowest.as_deref().is_none_or(|l| term < l) {
                        lowest = Some(term.to_vec());
                    }
                }
            }
            let Some(term) = lowest else {
                finished = true;
                break;
            };
            if writer.bytes >= budget {
                finished = false;
                break;
            }
            for (source, list) in sources.iter_mut().zip(&mut lists) {
                list.clear();
                while source.term()?.is_some_and(|t| t == term.as_slice()) {
                    let (_, postings) = source.queue.pop_front().unwrap();
                    list.extend(postings);
                }
            }
            // Ascending by row; among the inputs that hold a row, the newest
            // gives `tf` and the oldest gives `f`.
            merged.clear();
            let mut at = vec![0usize; lists.len()];
            loop {
                let Some(sequence) = lists
                    .iter()
                    .zip(&at)
                    .filter_map(|(l, a)| l.get(*a).map(|p| p.0))
                    .min()
                else {
                    break;
                };
                let mut oldest = None;
                let mut newest = 0u32;
                for (list, a) in lists.iter().zip(at.iter_mut()) {
                    if list.get(*a).is_some_and(|p| p.0 == sequence) {
                        let v = list[*a].1;
                        oldest.get_or_insert(v);
                        newest = v;
                        *a += 1;
                    }
                }
                let v = (newest & !1) | (oldest.unwrap() & 1);
                if v != 0 {
                    merged.push((sequence, v));
                }
            }
            writer.term(&term, &merged)?;
            cursor = Some(term);
        }
    }
    let (out, written) = writer.finish();
    for (key, value) in out {
        db.writer()?.put(&key, &value)?;
    }
    let state = m.merge.as_mut().unwrap();
    state.out_bytes += written;
    state.cursor = cursor;
    if finished {
        let merge = m.merge.take().unwrap();
        let level = m.runs[merge.start].level + 1;
        let retired: Vec<Run> = m
            .runs
            .drain(merge.start..merge.start + merge.count)
            .collect();
        m.dropping.extend(retired.iter().map(|r| r.no));
        if merge.out_bytes != 0 {
            m.runs.insert(
                merge.start,
                Run {
                    no: merge.out,
                    level,
                    bytes: merge.out_bytes,
                },
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading one term as a stream
// ---------------------------------------------------------------------------

enum Source<'a> {
    Run {
        db: &'a Database,
        /// The blocks that BEGIN with the term, after the one already read.
        /// Opened only when the term can continue past that block.
        inner: Option<RangeIter<'a>>,
        start: Vec<u8>,
        prefix: Vec<u8>,
        buffer: Vec<(u64, u32)>,
        at: usize,
        done: bool,
        scratch: Vec<Record>,
    },
    Pending {
        items: Vec<(u64, u32)>,
        at: usize,
    },
}

impl Source<'_> {
    #[inline]
    fn head(&mut self) -> Result<Option<(u64, u32)>> {
        // The common case: the decoded block still has postings.
        if let Source::Run { buffer, at, .. } = self {
            if let Some(&posting) = buffer.get(*at) {
                return Ok(Some(posting));
            }
        }
        match self {
            Source::Pending { items, at } => Ok(items.get(*at).copied()),
            Source::Run {
                db,
                inner,
                start,
                prefix,
                buffer,
                at,
                done,
                scratch,
            } => {
                while !*done && *at >= buffer.len() {
                    if inner.is_none() {
                        *inner = Some(db.store()?.range(start)?);
                    }
                    let Some(row) = inner.as_mut().unwrap().next() else {
                        *done = true;
                        break;
                    };
                    let (key, value) = row?;
                    if !has_prefix(&key, prefix) {
                        *done = true;
                        break;
                    }
                    decode_block(&value, scratch)?;
                    // A block keyed by this term begins with it. More of the
                    // term can follow only when it is the block's only term.
                    *done = scratch.len() > 1;
                    *buffer = std::mem::take(&mut scratch[0].1);
                    *at = 0;
                }
                Ok(buffer.get(*at).copied())
            }
        }
    }
    #[inline]
    fn step(&mut self) {
        match self {
            Source::Pending { at, .. } | Source::Run { at, .. } => *at += 1,
        }
    }
}

/// One term's postings over every run and the pending entries, ascending.
pub(crate) struct RunStream<'a> {
    /// Oldest first; the pending entries last.
    sources: Vec<Source<'a>>,
}

impl<'a> RunStream<'a> {
    pub(crate) fn open(
        db: &'a Database,
        id: IndexId,
        view: &Cached,
        term: &str,
        from: u64,
    ) -> Result<Self> {
        let term_bytes = term.as_bytes();
        let mut sources = Vec::with_capacity(view.manifest.runs.len() + 1);
        let mut name = Vec::new();
        let holders = view.holders(db, id, term)?;
        for run in view.manifest.runs.iter().filter(|run| holders.contains(&run.no)) {
            let blocks = block_prefix(id, run.no);
            let prefix = block_term_prefix(id, run.no, term_bytes);
            let mut start = prefix.clone();
            let mut buffer = Vec::new();
            let mut more = true;
            // The block at or before `(term, from)` holds the postings that
            // reach `from`: in its middle when it begins with an earlier
            // term, or as its first record.
            if let Some((key, value)) =
                block_at_or_before(db, &blocks, &block_key(id, run.no, term_bytes, from))?
            {
                let (chunk, later) = scan_block(&value, term_bytes, &mut name)?;
                buffer = chunk.unwrap_or_default();
                more = later;
                if has_prefix(&key, &prefix) {
                    start = key;
                    start.push(0);
                }
            }
            let at = buffer.partition_point(|(sequence, _)| *sequence < from);
            sources.push(Source::Run {
                db,
                inner: None,
                start,
                prefix,
                buffer,
                at,
                done: !more,
                scratch: Vec::new(),
            });
        }
        let items = match view.pending.get(term_bytes) {
            Some(postings) => {
                let at = postings.partition_point(|(sequence, _)| *sequence < from);
                postings[at..].to_vec()
            }
            None => Vec::new(),
        };
        if !items.is_empty() {
            sources.push(Source::Pending { items, at: 0 });
        }
        // A source with nothing for this term takes no part in the merge.
        // The order of the others, oldest first, is kept.
        sources.retain(|source| match source {
            Source::Run { buffer, at, done, .. } => !(*done && *at >= buffer.len()),
            Source::Pending { .. } => true,
        });
        Ok(Self { sources })
    }

    /// The next row that any source holds for this term: `Some((row, tf))`,
    /// where `tf = 0` is a row whose newest posting is a tombstone.
    #[inline]
    pub(crate) fn next(&mut self) -> Result<Option<(u64, u32)>> {
        // One source, which is a freshly built index or one whose runs have
        // merged: its postings are the answer, with no merge.
        if let [only] = self.sources.as_mut_slice() {
            let head = only.head()?;
            if head.is_some() {
                only.step();
            }
            return Ok(head.map(|(sequence, v)| (sequence, v >> 1)));
        }
        let mut lowest = None;
        for source in &mut self.sources {
            if let Some((sequence, _)) = source.head()? {
                lowest = Some(lowest.map_or(sequence, |l: u64| l.min(sequence)));
            }
        }
        let Some(sequence) = lowest else {
            return Ok(None);
        };
        let mut newest = 0;
        for source in &mut self.sources {
            if let Some((s, v)) = source.head()? {
                if s == sequence {
                    newest = v;
                    source.step();
                }
            }
        }
        Ok(Some((sequence, newest >> 1)))
    }
}

// ---------------------------------------------------------------------------
// Reading one (term, row)
// ---------------------------------------------------------------------------

struct Window {
    run: u64,
    term: String,
    lower: u64,
    upper: u64,
    entries: Vec<(u64, u32)>,
}

/// What one query holds about one index in this form, for point reads.
pub(crate) struct RunView {
    pub(crate) index: IndexId,
    view: std::sync::Arc<Cached>,
    windows: Vec<Window>,
    name: Vec<u8>,
}

impl RunView {
    pub(crate) fn new(id: IndexId, view: std::sync::Arc<Cached>) -> Self {
        Self {
            index: id,
            view,
            windows: Vec::new(),
            name: Vec::new(),
        }
    }

    /// The live term frequency of `(term, sequence)`: the newest source that
    /// holds the pair decides.
    pub(crate) fn posting(
        &mut self,
        db: &Database,
        term: &str,
        sequence: u64,
    ) -> Result<Option<u32>> {
        if let Some(postings) = self.view.pending.get(term.as_bytes()) {
            if let Ok(at) = postings.binary_search_by_key(&sequence, |(s, _)| *s) {
                let tf = postings[at].1 >> 1;
                return Ok((tf != 0).then_some(tf));
            }
        }
        let holders = self.view.holders(db, self.index, term)?;
        for run in self.view.manifest.runs.iter().rev().filter(|run| holders.contains(&run.no)) {
            let at = match self
                .windows
                .iter()
                .position(|w| w.run == run.no && w.term == term)
            {
                Some(at) => at,
                None => {
                    self.windows.push(Window {
                        run: run.no,
                        term: term.to_owned(),
                        lower: 1,
                        upper: 0,
                        entries: Vec::new(),
                    });
                    self.windows.len() - 1
                }
            };
            let window = &mut self.windows[at];
            if sequence < window.lower || sequence > window.upper {
                let term = term.as_bytes();
                let blocks = block_prefix(self.index, run.no);
                let prefix = block_term_prefix(self.index, run.no, term);
                window.entries.clear();
                window.lower = 0;
                window.upper = sequence;
                if let Some((key, value)) = block_at_or_before(
                    db,
                    &blocks,
                    &block_key(self.index, run.no, term, sequence),
                )? {
                    if let Some(chunk) = scan_block(&value, term, &mut self.name)?.0 {
                        window.entries = chunk;
                    }
                    if has_prefix(&key, &prefix) {
                        let mut at = prefix.len();
                        window.lower = read_ordered(&key, &mut at)?;
                    }
                    if let Some((last, _)) = window.entries.last() {
                        window.upper = window.upper.max(*last);
                    }
                }
            }
            if let Ok(found) = window
                .entries
                .binary_search_by_key(&sequence, |(sequence, _)| *sequence)
            {
                let tf = window.entries[found].1 >> 1;
                return Ok((tf != 0).then_some(tf));
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// The word walk, for typo-tolerant and prefix search
// ---------------------------------------------------------------------------

/// A walk over the words of the index in order: the word list, and the
/// terms of the pending entries that are not flushed yet. It yields each
/// term once, as a key in the `0x77` shape the head-tier walk yields, with
/// an empty value: the document frequency of a term is asked for only when
/// the walk's caller accepts the term (`Cached::df`). A term may be one
/// whose rows are all gone; the caller skips a frequency of zero.
pub(crate) struct WordWalk<'a> {
    db: &'a Database,
    view: std::sync::Arc<Cached>,
    words: Vec<u8>,
    tree: Option<RangeIter<'a>>,
    /// Position in the view's pending terms of the next one not yet passed.
    pending: usize,
    stats_prefix: Vec<u8>,
    key: Vec<u8>,
    term: Vec<u8>,
    live: bool,
}

impl<'a> WordWalk<'a> {
    pub(crate) fn open(db: &'a Database, id: IndexId) -> Result<Option<Self>> {
        let Some(view) = view(db, id)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            db,
            view,
            words: words_prefix(id),
            tree: None,
            pending: 0,
            key: index_prefix(TERM_STATS, id),
            stats_prefix: index_prefix(TERM_STATS, id),
            term: Vec::new(),
            live: false,
        }))
    }

    pub(crate) fn view(&self) -> &std::sync::Arc<Cached> {
        &self.view
    }

    /// Stand on the first term whose statistics key is at or after `start`
    /// (a key in the `0x77` shape).
    pub(crate) fn seek(&mut self, start: &[u8]) -> Result<()> {
        let mut from = start
            .get(self.stats_prefix.len()..)
            .unwrap_or_default()
            .to_vec();
        // A statistics key ends in NUL; the term it names is what precedes it.
        if let Some(nul) = from.iter().position(|b| *b == 0) {
            from.truncate(nul);
        }
        let mut key = self.words.clone();
        key.extend_from_slice(&from);
        self.tree = Some(self.db.store()?.range(&key)?);
        self.pending = self
            .view
            .pending_terms
            .partition_point(|term| term.as_slice() < from.as_slice());
        self.settle()
    }

    /// Stand on the lowest term either source has, and move that source on.
    fn settle(&mut self) -> Result<()> {
        self.live = false;
        self.term.clear();
        let mut listed = false;
        if let Some(tree) = self.tree.as_mut() {
            if let Some((key, _)) = tree.peek_ref()? {
                if has_prefix(key, &self.words) {
                    let raw = &key[self.words.len()..];
                    if raw.last() != Some(&0) {
                        return Err(corrupt("text word list key"));
                    }
                    self.term.extend_from_slice(&raw[..raw.len() - 1]);
                    listed = true;
                }
            }
        }
        match self.view.pending_terms.get(self.pending) {
            Some(pending) if !listed || pending.as_slice() <= self.term.as_slice() => {
                if !listed || pending.as_slice() != self.term.as_slice() {
                    listed = false;
                    self.term.clear();
                    self.term.extend_from_slice(pending);
                }
                self.pending += 1;
            }
            _ if !listed => return Ok(()),
            _ => {}
        }
        if listed {
            if let Some(tree) = self.tree.as_mut() {
                tree.step();
            }
        }
        self.key.truncate(self.stats_prefix.len());
        self.key.extend_from_slice(&self.term);
        self.key.push(0);
        self.live = true;
        Ok(())
    }

    pub(crate) fn peek_ref(&self) -> Option<(&[u8], &[u8])> {
        self.live.then(|| (self.key.as_slice(), [].as_slice()))
    }

    pub(crate) fn step(&mut self) -> Result<()> {
        if !self.live {
            return Ok(());
        }
        self.settle()
    }
}

// ---------------------------------------------------------------------------
// For the verifier
// ---------------------------------------------------------------------------

/// The keys and the decoders of this form with no database handle, for the
/// index verifier, which reads the file with a reader of its own.
pub(crate) mod raw {
    use super::*;

    /// The manifest's key. Every pending entry's key begins with it.
    pub(crate) fn manifest_key(id: IndexId) -> Vec<u8> {
        pending_prefix(id)
    }
    pub(crate) fn decode_manifest(v: &[u8]) -> Result<Manifest> {
        Manifest::decode(v)
    }
    /// The runs a reader reads, oldest first: `(number, bytes)`.
    pub(crate) fn live_runs(m: &Manifest) -> Vec<(u64, u64)> {
        m.runs.iter().map(|run| (run.no, run.bytes)).collect()
    }
    /// Runs that hold entries and that no reader reads: the output of a
    /// merge under way, and retired runs still being deleted.
    pub(crate) fn other_runs(m: &Manifest) -> Vec<u64> {
        let mut runs = m.dropping.clone();
        runs.extend(m.merge.as_ref().map(|merge| merge.out));
        runs
    }
    /// The row a pending entry's key names.
    pub(crate) fn pending_row(id: IndexId, key: &[u8]) -> Result<u64> {
        let mut at = pending_prefix(id).len();
        let row = read_ordered(key, &mut at)?;
        if at != key.len() {
            return Err(corrupt("text pending key has trailing bytes"));
        }
        Ok(row)
    }
    /// A pending entry's `(term, v)` pairs, ascending by term.
    pub(crate) fn decode_pending(v: &[u8]) -> Result<Vec<(String, u32)>> {
        let mut out: Vec<(String, u32)> = Vec::new();
        let mut ordered = true;
        visit_entry(v, |term, value| {
            ordered &= out.last().is_none_or(|(last, _)| last.as_str() < term);
            out.push((term.to_owned(), value));
            true
        })?;
        if !ordered {
            return Err(corrupt("text pending entry terms are not ascending"));
        }
        Ok(out)
    }
    /// `[0x81][index]`: every run of the index and its word list.
    pub(crate) fn runs_prefix(id: IndexId) -> Vec<u8> {
        index_prefix(RUN, id)
    }
    pub(crate) fn run_prefix(id: IndexId, run: u64) -> Vec<u8> {
        super::run_prefix(id, run)
    }
    pub(crate) fn blocks_prefix(id: IndexId, run: u64) -> Vec<u8> {
        block_prefix(id, run)
    }
    pub(crate) fn block_key(id: IndexId, run: u64, term: &[u8], first: u64) -> Vec<u8> {
        super::block_key(id, run, term, first)
    }
    pub(crate) fn dictionary_prefix(id: IndexId, run: u64) -> Vec<u8> {
        dict_prefix(id, run)
    }
    pub(crate) fn dictionary_key(id: IndexId, run: u64, term: &[u8]) -> Vec<u8> {
        dict_key(id, run, term)
    }
    /// A posting block's `(term, [(row, v)])` records.
    pub(crate) fn decode_block(v: &[u8]) -> Result<Vec<Record>> {
        let mut out = Vec::new();
        super::decode_block(v, &mut out)?;
        Ok(out)
    }
    /// A dictionary block's `(term, positive, over)` entries. Every restart
    /// offset must be where the entry it stands for begins, and that entry
    /// must be written whole.
    pub(crate) fn decode_dictionary(v: &[u8]) -> Result<Vec<(Vec<u8>, u64, u64)>> {
        let frame = DictFrame::open(v)?;
        let mut at = frame.body;
        let mut name: Vec<u8> = Vec::new();
        let mut out = Vec::new();
        for entry in 0..frame.count {
            let begins = at;
            let shared = read_varint(v, &mut at)? as usize;
            let len = read_varint(v, &mut at)? as usize;
            let end = at
                .checked_add(len)
                .filter(|end| *end <= frame.end)
                .ok_or_else(|| corrupt("text run dictionary term is truncated"))?;
            if shared > name.len() {
                return Err(corrupt("text run dictionary term prefix"));
            }
            if entry % DICT_RESTART == 0
                && (shared != 0 || frame.offset(v, (entry / DICT_RESTART) as usize)? != begins)
            {
                return Err(corrupt("text run dictionary restart point"));
            }
            name.truncate(shared);
            name.extend_from_slice(&v[at..end]);
            at = end;
            let positive = read_varint(v, &mut at)?;
            let over = read_varint(v, &mut at)?;
            out.push((name.clone(), positive, over));
        }
        if at != frame.end {
            return Err(corrupt("text run dictionary block has trailing bytes"));
        }
        Ok(out)
    }
    pub(crate) const WORDS: u8 = super::WORDS;
    pub(crate) const RECENT: u8 = super::RECENT;
    pub(crate) fn words_key(id: IndexId, term: &[u8]) -> Vec<u8> {
        super::words_key(id, term)
    }
    pub(crate) fn decode_words(v: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        super::decode_words(v, &mut out)?;
        Ok(out)
    }
}

/// Every key of `id` in this form, for a drop.
pub(crate) const TAGS: [u8; 2] = [PENDING, RUN];

