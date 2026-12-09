//! Change records: the second form of the page WAL.
//!
//! The first form (`E4PWAL02` frames) writes a whole 4 KiB page for every
//! page a commit changes. This form writes a whole page only the first time
//! a page changes after a checkpoint, and after that the bytes that changed.
//! A database has this form only when its header declares `WAL_RECORDS`; a
//! release that does not know the bit refuses the database at its header.
//!
//! One record, little-endian, a multiple of 8 bytes long:
//!
//! ```text
//!   0  magic     4   "E4R1"
//!   4  len       u32 the whole record, this header and the trailer included
//!   8  kind      u8  1 whole page, 2 change, 3 commit
//!   9  zero      u8
//!  10  body_len  u16
//!  12  page      u32 (u32::MAX in a commit)
//!  16  tx        u64
//!  24  hcrc      u32 crc32c of bytes 0..24, seeded with the database identity
//!  28  crc       u32 crc32c of the record with this field zero, same seed
//!  32  body      body_len bytes, then zero bytes up to the trailer
//!  len-4 trailer 4   A5 5A A5 5A
//! ```
//!
//! Bodies:
//!
//! * whole page: `hole_off u16, hole_len u16`, then the page without its
//!   longest run of zero bytes (`hole_len` is 0 when the run is short).
//! * change: any number of `off u16, n u16, n bytes`. Applied in order to
//!   the page as the earlier records of the same page left it.
//! * commit: `pages u32, tx_crc u32`, the committed extent and the crc32c of
//!   every record of the transaction before this one.
//!
//! The rules a writer follows and a reader checks:
//!
//! 1. The first record of a page after a checkpoint is a whole page, so the
//!    WAL alone rebuilds every page it names. A page torn in the data file
//!    by an interrupted checkpoint is rewritten from the WAL.
//! 2. A page has at most `CHAIN_MAX` change records after its whole page.
//!    The next change is written as a whole page again.
//! 3. Every record ends in a trailer that is not zero and starts with a
//!    magic that is not zero. A record that reached the disk therefore has
//!    a first and a last sector that are not zero, which is what tells a
//!    record cut off by a power loss from one that was damaged later.

use super::*;

pub(super) const HDR: usize = 32;
const MAGIC_REC: [u8; 4] = *b"E4R1";
const TRAILER: [u8; 4] = [0xA5, 0x5A, 0xA5, 0x5A];
pub(super) const WHOLE: u8 = 1;
pub(super) const CHANGE: u8 = 2;
pub(super) const COMMIT: u8 = 3;
/// Most change records one page has after its whole page: the most a reader
/// applies to build one page.
pub(super) const CHAIN_MAX: usize = 16;
/// The largest record: a whole page with no run of zeros to leave out.
pub(super) const MAX_LEN: usize = (HDR + 4 + PAGE + TRAILER.len() + 7) & !7;
const MIN_LEN: usize = (HDR + TRAILER.len() + 7) & !7;
/// A run of zeros shorter than this stays in a whole-page record.
const MIN_HOLE: usize = 16;
/// Two changed stretches closer than this are written as one.
const GAP: usize = 8;
const SECTOR: u64 = 512;

/// The value every checksum of one database starts from, so a record of
/// another database never verifies.
pub(super) fn seed(identity: &[u8; 16]) -> u32 {
    crc32c::crc32c(identity)
}

pub(super) fn encode(kind: u8, page: u32, tx: u64, body: &[u8], seed: u32) -> Vec<u8> {
    let len = (HDR + body.len() + TRAILER.len() + 7) & !7;
    debug_assert!(len <= MAX_LEN && body.len() <= u16::MAX as usize);
    let mut b = vec![0u8; len];
    b[..4].copy_from_slice(&MAGIC_REC);
    b[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    b[8] = kind;
    b[10..12].copy_from_slice(&(body.len() as u16).to_le_bytes());
    b[12..16].copy_from_slice(&page.to_le_bytes());
    b[16..24].copy_from_slice(&tx.to_le_bytes());
    b[HDR..HDR + body.len()].copy_from_slice(body);
    b[len - 4..].copy_from_slice(&TRAILER);
    let hcrc = crc32c::crc32c_append(seed, &b[..24]);
    b[24..28].copy_from_slice(&hcrc.to_le_bytes());
    let crc = crc32c::crc32c_append(seed, &b);
    b[28..32].copy_from_slice(&crc.to_le_bytes());
    b
}

pub(super) fn kind(rec: &[u8]) -> u8 { rec[8] }
pub(super) fn page(rec: &[u8]) -> u32 { u32at(rec, 12) }
pub(super) fn tx(rec: &[u8]) -> u64 { u64at(rec, 16) }
pub(super) fn body(rec: &[u8]) -> &[u8] {
    &rec[HDR..HDR + u16::from_le_bytes([rec[10], rec[11]]) as usize]
}

/// The header verifies and names a length a writer could have written.
fn header_len(hdr: &[u8], seed: u32) -> Option<usize> {
    if hdr[..4] != MAGIC_REC || crc32c::crc32c_append(seed, &hdr[..24]) != u32at(hdr, 24) {
        return None;
    }
    let len = u32at(hdr, 4) as usize;
    let body = u16::from_le_bytes([hdr[10], hdr[11]]) as usize;
    if len % 8 != 0 || !(MIN_LEN..=MAX_LEN).contains(&len) || HDR + body + TRAILER.len() > len || hdr[9] != 0 {
        return None;
    }
    Some(len)
}

/// The whole record verifies: header, checksum and trailer.
fn verifies(rec: &[u8], seed: u32) -> bool {
    if rec.len() < MIN_LEN || header_len(rec, seed) != Some(rec.len()) || rec[rec.len() - 4..] != TRAILER {
        return false;
    }
    let mut crc = crc32c::crc32c_append(seed, &rec[..28]);
    crc = crc32c::crc32c_append(crc, &[0u8; 4]);
    crc = crc32c::crc32c_append(crc, &rec[32..]);
    crc == u32at(rec, 28)
}

// ---- bodies -------------------------------------------------------------

pub(super) fn whole_body(page: &[u8; PAGE]) -> Vec<u8> {
    let (mut best_at, mut best) = (0usize, 0usize);
    let mut i = 0;
    while i < PAGE {
        if page[i] != 0 { i += 1; continue; }
        let start = i;
        while i < PAGE && page[i] == 0 { i += 1; }
        if i - start > best { best = i - start; best_at = start; }
    }
    if best < MIN_HOLE { best = 0; best_at = 0; }
    let mut body = Vec::with_capacity(4 + PAGE - best);
    body.extend_from_slice(&(best_at as u16).to_le_bytes());
    body.extend_from_slice(&(best as u16).to_le_bytes());
    body.extend_from_slice(&page[..best_at]);
    body.extend_from_slice(&page[best_at + best..]);
    body
}

pub(super) fn expand_whole(body: &[u8], dst: &mut [u8]) -> Result<()> {
    if body.len() < 4 { return Err(bad("WAL whole-page record is short")); }
    let off = u16::from_le_bytes([body[0], body[1]]) as usize;
    let hole = u16::from_le_bytes([body[2], body[3]]) as usize;
    if off + hole > PAGE || body.len() != 4 + PAGE - hole {
        return Err(bad("WAL whole-page record shape"));
    }
    dst[..off].copy_from_slice(&body[4..4 + off]);
    dst[off..off + hole].fill(0);
    dst[off + hole..].copy_from_slice(&body[4 + off..]);
    Ok(())
}

/// The bytes of `new` that differ from `old`, as `off, n, bytes` stretches.
/// Empty when the two pages are equal.
pub(super) fn change_body(old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut i = 0;
    while i < PAGE {
        if old[i] == new[i] { i += 1; continue; }
        let start = i;
        let mut end = i + 1;
        let mut j = i + 1;
        while j < PAGE && j < end + GAP {
            if old[j] != new[j] { end = j + 1; }
            j += 1;
        }
        body.extend_from_slice(&(start as u16).to_le_bytes());
        body.extend_from_slice(&((end - start) as u16).to_le_bytes());
        body.extend_from_slice(&new[start..end]);
        i = end;
    }
    body
}

/// Every stretch lies inside the page and the body ends on a stretch.
pub(super) fn check_change(body: &[u8]) -> Result<()> {
    let mut at = 0;
    while at < body.len() {
        if body.len() - at < 4 { return Err(bad("WAL change record shape")); }
        let off = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
        let n = u16::from_le_bytes([body[at + 2], body[at + 3]]) as usize;
        if n == 0 || off + n > PAGE || body.len() - at - 4 < n {
            return Err(bad("WAL change record shape"));
        }
        at += 4 + n;
    }
    Ok(())
}

pub(super) fn apply_change(body: &[u8], dst: &mut [u8]) -> Result<()> {
    check_change(body)?;
    let mut at = 0;
    while at < body.len() {
        let off = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
        let n = u16::from_le_bytes([body[at + 2], body[at + 3]]) as usize;
        dst[off..off + n].copy_from_slice(&body[at + 4..at + 4 + n]);
        at += 4 + n;
    }
    Ok(())
}

pub(super) fn commit_body(pages: u32, tx_crc: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[..4].copy_from_slice(&pages.to_le_bytes());
    b[4..].copy_from_slice(&tx_crc.to_le_bytes());
    b
}

// ---- reading ------------------------------------------------------------

/// The record a reference names, verified, and the same record the
/// reference was made from: a valid older record at a reused offset has
/// another checksum.
pub(super) fn read_indexed(file: &dyn FileIo, reference: FrameRef, seed: u32) -> Result<Vec<u8>> {
    let mut b = vec![0u8; reference.len()];
    file.read_at(&mut b, reference.at())?;
    if !verifies(&b, seed) { return Err(bad("page WAL record checksum/magic")); }
    if u32at(&b, 28) != reference.checksum {
        return Err(bad("WAL record differs from published version"));
    }
    Ok(b)
}

/// Page `p` as its records leave it: the whole page, then each change.
pub(super) fn materialize(file: &dyn FileIo, chain: &Chain, p: u32, seed: u32, dst: &mut [u8]) -> Result<()> {
    let base = read_indexed(file, chain.base, seed)?;
    if kind(&base) != WHOLE || page(&base) != p { return Err(bad("WAL page identity")); }
    expand_whole(body(&base), dst)?;
    for reference in chain.changes() {
        let rec = read_indexed(file, *reference, seed)?;
        if kind(&rec) != CHANGE || page(&rec) != p { return Err(bad("WAL page identity")); }
        apply_change(body(&rec), dst)?;
    }
    Ok(())
}

/// A window over the WAL file, so a walk of many small records reads the
/// file in large pieces. Constant size.
pub(super) struct Window<'a> {
    file: &'a dyn FileIo,
    len: u64,
    buf: Vec<u8>,
    at: u64,
}
const WINDOW: usize = 256 * 1024;

impl<'a> Window<'a> {
    pub(super) fn new(file: &'a dyn FileIo, len: u64) -> Self {
        Self { file, len, buf: Vec::new(), at: 0 }
    }
    /// `n` bytes at `at`. The caller keeps `at + n` inside the file.
    fn bytes(&mut self, at: u64, n: usize) -> Result<&[u8]> {
        debug_assert!(at + n as u64 <= self.len && n <= WINDOW);
        if at < self.at || at + n as u64 > self.at + self.buf.len() as u64 {
            let take = (self.len - at).min(WINDOW as u64) as usize;
            self.buf.resize(take, 0);
            self.file.read_at(&mut self.buf, at)?;
            self.at = at;
        }
        let from = (at - self.at) as usize;
        Ok(&self.buf[from..from + n])
    }
    /// The offset after the last byte from `from` on that is not zero, or
    /// `from` when all are zero.
    fn last_nonzero(&mut self, from: u64) -> Result<u64> {
        let mut end = self.len;
        while end > from {
            let n = (end - from).min(WINDOW as u64) as usize;
            let chunk = self.bytes(end - n as u64, n)?;
            if let Some(i) = chunk.iter().rposition(|b| *b != 0) {
                return Ok(end - n as u64 + i as u64 + 1);
            }
            end -= n as u64;
        }
        Ok(from)
    }
    fn zero(&mut self, mut at: u64, end: u64) -> Result<bool> {
        while at < end {
            let n = (end - at).min(WINDOW as u64) as usize;
            if self.bytes(at, n)?.iter().any(|b| *b != 0) { return Ok(false); }
            at += n as u64;
        }
        Ok(true)
    }
}

pub(super) enum Next {
    /// A verified record of this length.
    Record(Vec<u8>),
    /// The file ends inside the record that starts here.
    Incomplete,
    /// Bytes are here that are not a verified record.
    Bad,
}

/// What is at `at`. An I/O error is not an answer about the content and
/// leaves as `Err`.
pub(super) fn next(w: &mut Window<'_>, at: u64, seed: u32) -> Result<Next> {
    if w.len - at < HDR as u64 { return Ok(Next::Incomplete); }
    let Some(len) = header_len(w.bytes(at, HDR)?, seed) else { return Ok(Next::Bad) };
    if at + len as u64 > w.len { return Ok(Next::Incomplete); }
    let rec = w.bytes(at, len)?;
    if !verifies(rec, seed) { return Ok(Next::Bad); }
    Ok(Next::Record(rec.to_vec()))
}

/// The bytes from `at` to the end of the file are what a power loss leaves
/// behind an unfinished save, and nothing more: no record after `at`
/// verifies, and nothing after `at` reached the disk whole.
///
/// Records are appended with no barrier until the commit, so a power loss
/// can keep the length of the file and lose sectors of it; a lost sector
/// reads as zeros. From the first record that does not verify:
///
/// * a record that verifies means the log went on past the damage: refuse;
/// * a record whose header verifies and whose last sector is zero did not
///   reach the disk whole: step over it. If its last sector is not zero it
///   did reach the disk and was damaged later: refuse;
/// * where the header does not verify the length is unknown. Every record
///   ends in the trailer, so if the last bytes of the file that are not zero
///   are a trailer at a record boundary, a record after this point reached
///   the disk whole: refuse. Otherwise the bytes are the start of a record
///   that was cut off.
///
/// A committed record damaged later is refused by these rules, the last
/// commit record included, unless the damage covers both its header and its
/// trailer. This errs towards refusing: a refusal is cleared by the repair
/// tool; a committed save discarded as an unfinished tail could not be
/// recovered.
pub(super) fn torn_tail(w: &mut Window<'_>, mut at: u64, seed: u32) -> Result<bool> {
    let len = w.len;
    loop {
        if at >= len || w.zero(at, len)? { return Ok(true); }
        if len - at < HDR as u64 { return Ok(true); }
        match header_len(w.bytes(at, HDR)?, seed) {
            Some(n) => {
                let end = at + n as u64;
                if end > len { return Ok(true); }
                if verifies(w.bytes(at, n)?, seed) { return Ok(false); }
                let last = ((end - 1) / SECTOR * SECTOR).max(at);
                if !w.zero(last, end)? { return Ok(false); }
                at = end;
            }
            None => {
                let end = w.last_nonzero(at)?;
                let n = end - at;
                let whole_record_after = n >= MIN_LEN as u64 && n % 8 == 0 && w.bytes(end - 4, 4)? == TRAILER;
                return Ok(!whole_record_after);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }
    fn random_page(r: &mut Lcg, zeros: bool) -> [u8; PAGE] {
        let mut p = [0u8; PAGE];
        let used = if zeros { (r.next() % PAGE as u64) as usize } else { PAGE };
        for b in p.iter_mut().take(used / 2) { *b = r.next() as u8; }
        for b in p.iter_mut().skip(PAGE - used / 2) { *b = r.next() as u8; }
        p
    }

    #[test]
    fn a_whole_page_record_gives_back_the_page() {
        let mut r = Lcg(1);
        for round in 0..200 {
            let p = random_page(&mut r, round % 2 == 0);
            let body = whole_body(&p);
            let mut out = [0xFFu8; PAGE];
            expand_whole(&body, &mut out).unwrap();
            assert_eq!(out, p);
        }
    }

    #[test]
    fn a_change_record_turns_the_old_page_into_the_new_one() {
        let mut r = Lcg(2);
        for _ in 0..200 {
            let old = random_page(&mut r, true);
            let mut new = old;
            for _ in 0..(r.next() % 40) {
                let at = (r.next() % PAGE as u64) as usize;
                let n = (r.next() % 64) as usize;
                for b in new.iter_mut().skip(at).take(n) { *b = r.next() as u8; }
            }
            let body = change_body(&old, &new);
            check_change(&body).unwrap();
            let mut out = old;
            apply_change(&body, &mut out).unwrap();
            assert_eq!(out, new);
            assert_eq!(body.is_empty(), old == new);
        }
    }

    #[test]
    fn a_record_verifies_only_whole_and_only_for_its_database() {
        let seed_a = seed(&[7; 16]);
        let seed_b = seed(&[8; 16]);
        let rec = encode(CHANGE, 9, 3, &[4, 0, 2, 0, 0xAA, 0xBB], seed_a);
        assert_eq!(rec.len() % 8, 0);
        assert!(verifies(&rec, seed_a));
        assert!(!verifies(&rec, seed_b));
        assert_eq!((kind(&rec), page(&rec), tx(&rec)), (CHANGE, 9, 3));
        assert_eq!(body(&rec), &[4, 0, 2, 0, 0xAA, 0xBB]);
        for i in 0..rec.len() {
            let mut damaged = rec.clone();
            damaged[i] ^= 1;
            assert!(!verifies(&damaged, seed_a), "byte {i}");
        }
    }

    #[test]
    fn a_change_record_that_leaves_the_page_is_refused() {
        assert!(check_change(&[0xFF, 0x0F, 2, 0, 1, 1]).is_err());
        assert!(check_change(&[0, 0, 0, 0]).is_err());
        assert!(check_change(&[0, 0, 4, 0, 1]).is_err());
        assert!(check_change(&[0, 0, 1]).is_err());
    }
}
