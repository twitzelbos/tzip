//! Hashed inverted term index over text entries.
//!
//! Phase 2 of the Elastic feature-parity roadmap. At create time with
//! `tzip create ... --index-terms '*.json' --index-terms '*.log'`, every
//! matching entry gets tokenized + case-folded and the resulting term
//! set is MPH'd into a `.tzip/terms.v1` entry. At query time,
//! `tzip grep LITERAL archive.zip` consults the index to find the set
//! of entries that even *could* contain the literal; the regex scan
//! then runs only against those. For a 100-entry corpus where the
//! term appears in 3 entries, that's a 33× reduction in body bytes
//! fetched / decompressed / scanned.
//!
//! The index is **a filter, not a ranker**: tzip grep's output still
//! lists every matching line with context, we just dodge entries that
//! literally cannot contain the term.
//!
//! ## Wire format of `.tzip/terms.v1`
//!
//! ```text
//! +------------+-----------+-------------+----------------+
//! | magic (4)  | ver (2)   | n_terms (4) | mph_blob_len (4) |
//! +------------+-----------+-------------+----------------+
//! | mph_blob (bincode-serialised boomphf::Mphf<Vec<u8>>)  |
//! +-------------------------------------------------------+
//! | slots: for each MPH slot:                             |
//! |   term_len (u16) | term_bytes | posting_len (u32)     |
//! |   posting_list: u32[] sorted ascending entry indices  |
//! +-------------------------------------------------------+
//! ```
//!
//! Postings are plain `u32` (unsorted-sized vec of entry indices)
//! rather than varint-delta-compressed — simpler v1, bigger index.
//! A follow-up can tighten the posting encoding.
//!
//! ## Tokenizer
//!
//! ASCII case-folding, split on any non-ASCII-alnum byte. Tokens
//! shorter than 3 chars or longer than 64 are dropped — the short
//! ones are too common to filter usefully ("a", "is", "the"), the
//! long ones are usually hashes or noise. Non-ASCII byte sequences
//! pass through as-is (they still split on ASCII punctuation),
//! which gives reasonable behaviour on UTF-8 text without a full
//! Unicode tokenizer.

use anyhow::{anyhow, bail, Context, Result};
use boomphf::Mphf;
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};

pub const INDEX_ENTRY_NAME: &str = ".tzip/terms.v1";
const MAGIC: [u8; 4] = *b"TZTI";
const VERSION: u16 = 1;

/// Trailer sub-magic. When the term-index payload has bytes left
/// after the slot list, those bytes are the "indexed-entries"
/// trailer: `[sub_magic (4)] [count (u32)] [count × u32]`. Added
/// post-PR-#68 (ChatGPT review issue #1) so grep knows which
/// entries the index covers; entries outside the set always get a
/// linear-scan pass. Old archives (no trailer) → reader reports
/// `indexed_entries = None` and the caller treats "coverage" as
/// unknown.
const TRAILER_MAGIC: [u8; 4] = *b"TZIS";

/// Tokenizer config. Tokens outside `[MIN_TOKEN_LEN, MAX_TOKEN_LEN]`
/// bytes are skipped. 3-char lower bound filters out "a", "is", "to"
/// etc. that would blow up index size for no filter value; 64-char
/// upper bound trims pathological inputs like 1024-char hash strings.
const MIN_TOKEN_LEN: usize = 3;
const MAX_TOKEN_LEN: usize = 64;

/// Tokenize `text`, appending each unique lowercase ASCII token
/// (that passes the length filter) to `out`. Bytes outside
/// `[a-zA-Z0-9]` are token boundaries. Non-ASCII bytes split too
/// (they're treated as part of a run if adjacent to alnum, otherwise
/// as delimiters — the result is "reasonable on UTF-8 text").
pub fn tokenize(text: &[u8], out: &mut HashSet<Vec<u8>>) {
    let mut cur: Vec<u8> = Vec::with_capacity(32);
    for &b in text {
        if b.is_ascii_alphanumeric() {
            cur.push(b.to_ascii_lowercase());
        } else if !cur.is_empty() {
            if cur.len() >= MIN_TOKEN_LEN && cur.len() <= MAX_TOKEN_LEN
                && !out.contains(&cur) {
                    out.insert(cur.clone());
                }
            cur.clear();
        }
    }
    if !cur.is_empty() && cur.len() >= MIN_TOKEN_LEN && cur.len() <= MAX_TOKEN_LEN
        && !out.contains(&cur) {
            out.insert(cur);
        }
}

/// Build-time accumulator. Feed each selected entry's body via
/// `add_entry(entry_idx, body)`, then call `finish()` to get the
/// serialized index blob.
pub struct TermIndexBuilder {
    /// term → sorted-set of entry indices that contain it
    postings: HashMap<Vec<u8>, Vec<u32>>,
    /// Every entry index that was fed to `add_entry` /
    /// `add_prepared`, in insertion order. Serialised as the
    /// index-coverage trailer so grep can distinguish
    /// "entry-was-indexed-and-didn't-match" from
    /// "entry-was-never-indexed" at query time (the latter must
    /// be linearly scanned; the former can be skipped).
    indexed: Vec<u32>,
}

impl TermIndexBuilder {
    pub fn new() -> Self {
        Self {
            postings: HashMap::new(),
            indexed: Vec::new(),
        }
    }

    pub fn add_entry(&mut self, entry_idx: u32, body: &[u8]) {
        let mut tokens: HashSet<Vec<u8>> = HashSet::new();
        tokenize(body, &mut tokens);
        self.add_prepared(entry_idx, tokens.into_iter().collect());
    }

    /// Add already-tokenized unique terms (produced by `tokenize` in
    /// the encode worker, then shipped to the main thread so posting
    /// indices match CDR-emit order).
    pub fn add_prepared(&mut self, entry_idx: u32, tokens: Vec<Vec<u8>>) {
        // Record coverage even if the body produced no indexable
        // tokens — "I was fed to the index" is distinct from "I
        // had something to contribute."
        if self.indexed.last() != Some(&entry_idx) {
            self.indexed.push(entry_idx);
        }
        for t in tokens {
            // Deduplicate per-entry: a term can appear 1000× in one
            // body but should only contribute one posting entry.
            let list = self.postings.entry(t).or_default();
            if list.last() != Some(&entry_idx) {
                list.push(entry_idx);
            }
        }
    }

    /// Serialize as `.tzip/terms.v1` payload. Empty input OK — returns
    /// a valid empty-index payload that readers parse as
    /// zero-posting.
    pub fn finish(self) -> Result<Vec<u8>> {
        let terms: Vec<Vec<u8>> = self.postings.keys().cloned().collect();
        let mut indexed = self.indexed.clone();
        if terms.is_empty() {
            // Emit a valid "no-terms" index. Reader treats as
            // never-hits.
            let mut out: Vec<u8> = Vec::new();
            out.write_all(&MAGIC)?;
            out.write_u16::<LittleEndian>(VERSION)?;
            out.write_u32::<LittleEndian>(0)?;
            out.write_u32::<LittleEndian>(0)?;
            append_coverage_trailer(&mut out, &mut indexed)?;
            return Ok(out);
        }
        let mph = Mphf::new(1.7, &terms);
        // Layout: one slot per term, keyed by MPH slot index.
        let n = terms.len();
        let mut slots: Vec<(Vec<u8>, Vec<u32>)> = vec![(Vec::new(), Vec::new()); n];
        for term in &terms {
            let slot = mph
                .try_hash(term)
                .ok_or_else(|| anyhow!("MPH build dropped term"))? as usize;
            if slot >= n {
                bail!("MPH slot {} out of range (n={})", slot, n);
            }
            let mut postings = self.postings[term].clone();
            postings.sort_unstable();
            postings.dedup();
            slots[slot] = (term.clone(), postings);
        }
        let mph_blob = bincode::serialize(&mph).context("serialize MPH over terms")?;
        let mut out: Vec<u8> = Vec::with_capacity(16 + mph_blob.len() + n * 24);
        out.write_all(&MAGIC)?;
        out.write_u16::<LittleEndian>(VERSION)?;
        out.write_u32::<LittleEndian>(n as u32)?;
        out.write_u32::<LittleEndian>(mph_blob.len() as u32)?;
        out.write_all(&mph_blob)?;
        for (term, postings) in &slots {
            if term.len() > u16::MAX as usize {
                bail!("term too long: {} bytes", term.len());
            }
            out.write_u16::<LittleEndian>(term.len() as u16)?;
            out.write_all(term)?;
            out.write_u32::<LittleEndian>(postings.len() as u32)?;
            for p in postings {
                out.write_u32::<LittleEndian>(*p)?;
            }
        }
        append_coverage_trailer(&mut out, &mut indexed)?;
        Ok(out)
    }
}

impl Default for TermIndexBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Emit the index-coverage trailer. Shape:
///
/// ```text
/// [TRAILER_MAGIC (4)] [count u32] [count × entry_idx u32]
/// ```
///
/// Readers that encounter the marker consume the trailer; readers
/// that don't understand it still parse the slot list correctly —
/// the trailer sits past the point where the mandatory block ends.
fn append_coverage_trailer(out: &mut Vec<u8>, indexed: &mut Vec<u32>) -> Result<()> {
    indexed.sort_unstable();
    indexed.dedup();
    out.write_all(&TRAILER_MAGIC)?;
    out.write_u32::<LittleEndian>(indexed.len() as u32)?;
    for idx in indexed {
        out.write_u32::<LittleEndian>(*idx)?;
    }
    Ok(())
}

/// Parsed read-side term index.
pub struct TermIndex {
    mph: Option<Mphf<Vec<u8>>>,
    /// Parallel to the MPH's slot space. Each slot holds
    /// `(canonical_term, posting_list)`. Empty when `mph` is `None`
    /// (zero-term archive).
    slots: Vec<(Vec<u8>, Vec<u32>)>,
    /// Which CDR-entry indices this segment was built from.
    /// `Some(set)` when the trailer was present (post-fix format);
    /// `None` for old archives that predate the trailer — callers
    /// must assume coverage is unknown and scan non-candidate
    /// entries conservatively.
    indexed: Option<std::collections::HashSet<u32>>,
}

impl TermIndex {
    pub fn parse(payload: &[u8]) -> Result<Self> {
        let mut cur = Cursor::new(payload);
        let mut magic = [0u8; 4];
        cur.read_exact(&mut magic).context("read terms magic")?;
        if magic != MAGIC {
            bail!("term index: bad magic {:?}", magic);
        }
        let ver = cur.read_u16::<LittleEndian>()?;
        if ver != VERSION {
            bail!("term index: unsupported version {}", ver);
        }
        let n = cur.read_u32::<LittleEndian>()? as usize;
        let mph_len = cur.read_u32::<LittleEndian>()? as usize;
        if n == 0 {
            let pos = cur.position() as usize;
            return Ok(Self {
                mph: None,
                slots: Vec::new(),
                indexed: parse_coverage_trailer(&payload[pos..]),
            });
        }
        let pos = cur.position() as usize;
        if pos + mph_len > payload.len() {
            bail!("term index: mph_blob extends past payload");
        }
        let mph: Mphf<Vec<u8>> =
            bincode::deserialize(&payload[pos..pos + mph_len]).context("parse MPH blob")?;
        let slot_start = pos + mph_len;
        let mut cur = Cursor::new(&payload[slot_start..]);
        let mut slots: Vec<(Vec<u8>, Vec<u32>)> = Vec::with_capacity(n);
        for _ in 0..n {
            let tl = cur.read_u16::<LittleEndian>()? as usize;
            let mut term = vec![0u8; tl];
            cur.read_exact(&mut term)?;
            let pl = cur.read_u32::<LittleEndian>()? as usize;
            let mut postings = Vec::with_capacity(pl);
            for _ in 0..pl {
                postings.push(cur.read_u32::<LittleEndian>()?);
            }
            slots.push((term, postings));
        }
        let trailer_pos = slot_start + cur.position() as usize;
        let indexed = parse_coverage_trailer(&payload[trailer_pos..]);
        Ok(Self {
            mph: Some(mph),
            slots,
            indexed,
        })
    }

    /// `Some(true)` if `idx` was fed to this index at build time;
    /// `Some(false)` if it wasn't; `None` for old-format archives
    /// where the coverage trailer isn't present. Callers treat
    /// `Some(false)` and `None` the same way — scan the entry
    /// conservatively — but the distinction lets `tzip grep` warn
    /// on legacy archives if it wants to.
    pub fn covers(&self, idx: u32) -> Option<bool> {
        self.indexed.as_ref().map(|set| set.contains(&idx))
    }

    /// Postings for a known-canonical lowercase term. `None` if the
    /// term wasn't in the index.
    pub fn postings(&self, term: &[u8]) -> Option<&[u32]> {
        let mph = self.mph.as_ref()?;
        let slot = mph.try_hash(&term.to_vec())? as usize;
        if slot >= self.slots.len() {
            return None;
        }
        let (canon, posts) = &self.slots[slot];
        if canon == term {
            Some(posts)
        } else {
            None
        }
    }

    /// Resolve a grep query to the set of entry indices that could
    /// contain it as a literal substring, preserving the
    /// indexed/unindexed equivalence invariant.
    ///
    /// grep's literal is a **substring** match, not a whole-word
    /// match. The index records only whole-token postings, so an
    /// exact-term lookup on each query token would drop entries
    /// whose bodies spell the substring across a longer token. For
    /// example, a body `"errBadFooBar"` tokenizes to
    /// `errbadfoobar`; a query for `"errBadFoo"` tokenizes to
    /// `errbadfoo`; `postings("errbadfoo")` returns nothing from
    /// that body even though the literal is present. Without this
    /// care, grep would silently drop the hit — exactly the P0
    /// regression #185 called out.
    ///
    /// The sound rule: for each query token, union the posting
    /// lists of **every index term that contains the token as a
    /// substring**. That covers prefix, infix, and suffix matches
    /// of the token inside any tokenized word, which is where all
    /// literal substring hits inside tokenizable byte runs have to
    /// live.
    ///
    /// Returns:
    /// - `None` when the query has no usable tokens (all too short,
    ///   pure punctuation) — caller must skip the index and fall
    ///   through to linear scan.
    /// - `None` when any query token has an empty substring-union
    ///   — a safe fall-through: a match could only live in a
    ///   non-tokenizable byte run the index can't describe, and the
    ///   full scan will find it.
    /// - `Some(empty)` when every query token hits some index term
    ///   but their postings intersect to nothing — caller can
    ///   safely skip the grep entirely.
    pub fn candidates(&self, query: &str) -> Option<HashSet<u32>> {
        let mut tokens: HashSet<Vec<u8>> = HashSet::new();
        tokenize(query.as_bytes(), &mut tokens);
        if tokens.is_empty() {
            return None;
        }
        let mut sets: Vec<HashSet<u32>> = Vec::with_capacity(tokens.len());
        for t in &tokens {
            let union = self.substring_union(t);
            if union.is_empty() {
                return None;
            }
            sets.push(union);
        }
        // Start from the smallest set; intersect the rest.
        sets.sort_by_key(|s| s.len());
        let mut acc = sets.remove(0);
        for s in &sets {
            acc.retain(|k| s.contains(k));
            if acc.is_empty() {
                break;
            }
        }
        Some(acc)
    }

    /// Union of postings for every term in this segment whose bytes
    /// contain `needle` as a substring. O(n_terms × term_len) per
    /// call, fine for the term counts we see in practice (tens of
    /// thousands is microseconds).
    fn substring_union(&self, needle: &[u8]) -> HashSet<u32> {
        let mut acc: HashSet<u32> = HashSet::new();
        for (term, posts) in &self.slots {
            if term_contains(term, needle) {
                for p in posts {
                    acc.insert(*p);
                }
            }
        }
        acc
    }
}

fn term_contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Try to parse the index-coverage trailer. Returns `None` when
/// the trailing bytes are empty, don't start with the magic, or
/// are truncated — all of which mean "pre-fix format, coverage
/// unknown."
fn parse_coverage_trailer(bytes: &[u8]) -> Option<std::collections::HashSet<u32>> {
    if bytes.len() < 8 {
        return None;
    }
    if bytes[..4] != TRAILER_MAGIC {
        return None;
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let needed = 8 + count * 4;
    if bytes.len() < needed {
        return None;
    }
    let mut set = std::collections::HashSet::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * 4;
        let v = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?);
        set.insert(v);
    }
    Some(set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_splits_on_punctuation() {
        let mut out = HashSet::new();
        tokenize(b"Hello, World! Error: OutOfMemoryError at line 42", &mut out);
        let got: HashSet<&str> = out
            .iter()
            .map(|v| std::str::from_utf8(v).unwrap())
            .collect();
        assert!(got.contains("hello"));
        assert!(got.contains("world"));
        assert!(got.contains("error"));
        assert!(got.contains("outofmemoryerror"));
        assert!(got.contains("line"));
        // "42" is 2 chars, filtered.
        assert!(!got.contains("42"));
        // "at" is 2 chars, filtered.
        assert!(!got.contains("at"));
    }

    #[test]
    fn roundtrip_build_parse_query() {
        let mut b = TermIndexBuilder::new();
        b.add_entry(0, b"one two three four");
        b.add_entry(1, b"two three");
        b.add_entry(2, b"three four five");
        b.add_entry(3, b"six seven eight");
        let blob = b.finish().unwrap();
        let idx = TermIndex::parse(&blob).unwrap();

        // "three" appears in 0, 1, 2
        let c = idx.candidates("three").unwrap();
        assert_eq!(c, [0, 1, 2].into_iter().collect::<HashSet<_>>());

        // "two three" intersects: {0,1,2} ∩ {0,1} = {0,1}
        let c = idx.candidates("two three").unwrap();
        assert_eq!(c, [0, 1].into_iter().collect::<HashSet<_>>());

        // "nine" doesn't exist as a substring of any indexed term →
        // None (unknown-token short-circuit → full-scan fallback).
        assert!(idx.candidates("nine").is_none());

        // Query with only sub-min-length tokens → None
        assert!(idx.candidates("a b c").is_none());
    }

    /// Regression test for #185: a query token that is a SUBSTRING
    /// of a longer index term must still include that term's
    /// postings in the candidate set. `candidates()` used to return
    /// only exact-match postings — a body `errBadFooBar` would be
    /// silently dropped for query `errBadFoo` because the token
    /// `errbadfoo` isn't in the index.
    #[test]
    fn candidates_includes_terms_that_contain_the_query_token() {
        let mut b = TermIndexBuilder::new();
        // Entry 0 tokenizes to {errbadfoobar, here} — no exact
        // `errbadfoo` token.
        b.add_entry(0, b"errBadFooBar here");
        // Entry 1 tokenizes to {errbadfoo, there} — exact match.
        b.add_entry(1, b"errBadFoo there");
        let blob = b.finish().unwrap();
        let idx = TermIndex::parse(&blob).unwrap();

        let got = idx.candidates("errBadFoo").expect("expected a candidate set, not None");
        let want: HashSet<u32> = [0, 1].into_iter().collect();
        assert_eq!(got, want,
            "both entries must appear: entry 0 as a substring hit, entry 1 as an exact hit");
    }

    /// Multi-token substring: one token hits as a substring in some
    /// terms, the other as an exact term. Their intersection must
    /// be the entry in both posting sets.
    #[test]
    fn candidates_multi_token_substring_intersection() {
        let mut b = TermIndexBuilder::new();
        // Entry 0: tokens {errbadfoobar, pineapple}. `errbadfoo`
        // substring-hits `errbadfoobar`; `apple` substring-hits
        // `pineapple`.
        b.add_entry(0, b"errBadFooBar pineapple");
        // Entry 1: tokens {errbadfoo, coconut}. `errbadfoo`
        // exact-hits; `apple` doesn't hit coconut.
        b.add_entry(1, b"errBadFoo coconut");
        // Entry 2: tokens {othertext, pineapple}. `apple` hits
        // `pineapple`; `errbadfoo` doesn't hit `othertext`.
        b.add_entry(2, b"othertext pineapple");
        let blob = b.finish().unwrap();
        let idx = TermIndex::parse(&blob).unwrap();

        // Query has `errbadfoo` (3+ chars) and `apple` (5 chars).
        // Candidates = union(errbadfoo){0,1} ∩ union(apple){0,2} = {0}.
        let got = idx.candidates("errBadFoo apple").expect("Some");
        assert_eq!(got, [0].into_iter().collect::<HashSet<_>>());
    }

    /// A query token with zero substring hits across any index term
    /// falls through to a full scan (returns None), so grep still
    /// finds matches that live in non-tokenizable byte runs.
    #[test]
    fn candidates_falls_through_when_no_term_contains_the_token() {
        let mut b = TermIndexBuilder::new();
        b.add_entry(0, b"alpha beta gamma");
        b.add_entry(1, b"delta epsilon zeta");
        let blob = b.finish().unwrap();
        let idx = TermIndex::parse(&blob).unwrap();

        assert!(idx.candidates("nonexistentneedle").is_none(),
            "missing substring must fall through to full-scan, not narrow to empty");
    }

    #[test]
    fn term_contains_handles_empty_and_longer_needles() {
        assert!(term_contains(b"anything", b""));
        assert!(!term_contains(b"ab", b"abc"));
        assert!(term_contains(b"errbadfoobar", b"errbadfoo"));
        assert!(term_contains(b"errbadfoobar", b"foobar"));
        assert!(term_contains(b"errbadfoobar", b"badfoo"));
        assert!(!term_contains(b"errbadfoobar", b"errfoo"));
    }

    #[test]
    fn case_folding_works() {
        let mut b = TermIndexBuilder::new();
        b.add_entry(0, b"OutOfMemoryError happened");
        let blob = b.finish().unwrap();
        let idx = TermIndex::parse(&blob).unwrap();
        assert!(idx.candidates("outofmemoryerror").is_some());
        assert!(idx.candidates("OutOfMemoryError").is_some());
        assert!(idx.candidates("OUTOFMEMORYERROR").is_some());
    }

    #[test]
    fn empty_builder_produces_parsable_index() {
        let b = TermIndexBuilder::new();
        let blob = b.finish().unwrap();
        let idx = TermIndex::parse(&blob).unwrap();
        assert!(idx.postings(b"anything").is_none());
        assert!(idx.candidates("anything").is_none());
    }
}
