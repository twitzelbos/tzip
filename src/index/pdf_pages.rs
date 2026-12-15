//! #182 phase 2 — per-page PDF full-text index.
//!
//! Sister sidecar to `.tzip/terms.v1` (`termidx`). Where `termidx`
//! posts `term → [cdr_entry_idx]`, `.tzip/pdf-pages.v1` posts
//! `term → [(cdr_entry_idx, page_num)]` so `tzip pdf-search` can
//! report "page 47 of handbook.pdf" instead of just a file hit.
//!
//! ## Wire format of `.tzip/pdf-pages.v1`
//!
//! ```text
//! +------------+-----------+-------------+------------------+
//! | magic (4)  | ver (2)   | n_terms (4) | mph_blob_len (4) |
//! +------------+-----------+-------------+------------------+
//! | mph_blob (bincode-serialised boomphf::Mphf<Vec<u8>>)    |
//! +---------------------------------------------------------+
//! | slots: for each MPH slot:                               |
//! |   term_len (u16) | term_bytes | posting_len (u32)       |
//! |   posting_list: (entry_idx: u32, page: u32)[]           |
//! +---------------------------------------------------------+
//! ```
//!
//! `page` is 1-indexed to match PDF convention. Posting lists are
//! sorted ascending by (entry_idx, page) and deduplicated per term.
//!
//! Tokenizer is `crate::termidx::tokenize` — same rules, same
//! invariants (min-3, max-64, ASCII case-folded, split on
//! non-alnum). Sharing it means `tzip pdf-search` queries can resolve
//! via the same literal-substring logic that `tzip grep` already
//! encodes.

use anyhow::{bail, Context, Result};
use boomphf::Mphf;
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Cursor, Read, Write};

pub const INDEX_ENTRY_NAME: &str = ".tzip/pdf-pages.v1";
const MAGIC: [u8; 4] = *b"TZPP";
const VERSION: u16 = 1;

/// One posting: a page hit inside a specific CDR entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PagePosting {
    pub entry_idx: u32,
    pub page: u32,
}

/// Build-time accumulator. Feed pages via
/// `add_page(entry_idx, page, text_bytes)`. Multiple pages per
/// entry are fine; duplicate (term, entry, page) triples are
/// coalesced.
pub struct PdfPageIndexBuilder {
    postings: HashMap<Vec<u8>, HashSet<PagePosting>>,
}

impl PdfPageIndexBuilder {
    pub fn new() -> Self {
        Self {
            postings: HashMap::new(),
        }
    }

    /// Tokenize `text` and record one posting per distinct token
    /// for the `(entry_idx, page)` cell.
    pub fn add_page(&mut self, entry_idx: u32, page: u32, text: &[u8]) {
        let mut tokens: HashSet<Vec<u8>> = HashSet::new();
        crate::termidx::tokenize(text, &mut tokens);
        self.add_prepared(entry_idx, page, tokens);
    }

    /// Variant for workers that have already tokenized (shared
    /// `tokenize` call cost with the termidx path).
    pub fn add_prepared(
        &mut self,
        entry_idx: u32,
        page: u32,
        tokens: HashSet<Vec<u8>>,
    ) {
        let posting = PagePosting { entry_idx, page };
        for t in tokens {
            self.postings.entry(t).or_default().insert(posting);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.postings.is_empty()
    }

    /// Serialize as `.tzip/pdf-pages.v1` payload. Empty input OK —
    /// returns a valid zero-term index.
    pub fn finish(self) -> Result<Vec<u8>> {
        let terms: Vec<Vec<u8>> = self.postings.keys().cloned().collect();
        if terms.is_empty() {
            let mut out: Vec<u8> = Vec::new();
            out.write_all(&MAGIC)?;
            out.write_u16::<LittleEndian>(VERSION)?;
            out.write_u32::<LittleEndian>(0)?;
            out.write_u32::<LittleEndian>(0)?;
            return Ok(out);
        }
        let mph = Mphf::new(1.7, &terms);
        let n = terms.len();
        let mut slots: Vec<(Vec<u8>, Vec<PagePosting>)> =
            vec![(Vec::new(), Vec::new()); n];
        for term in &terms {
            let slot = mph
                .try_hash(term)
                .with_context(|| "MPH build dropped term")?
                as usize;
            if slot >= n {
                bail!("MPH slot {} out of range (n={})", slot, n);
            }
            let mut postings: Vec<PagePosting> =
                self.postings[term].iter().copied().collect();
            postings.sort_unstable();
            slots[slot] = (term.clone(), postings);
        }
        let mph_blob = bincode::serialize(&mph).context("serialize pdf-pages MPH")?;
        let mut out: Vec<u8> = Vec::with_capacity(16 + mph_blob.len() + n * 32);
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
                out.write_u32::<LittleEndian>(p.entry_idx)?;
                out.write_u32::<LittleEndian>(p.page)?;
            }
        }
        Ok(out)
    }
}

impl Default for PdfPageIndexBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Parsed read-side per-page index.
pub struct PdfPageIndex {
    mph: Option<Mphf<Vec<u8>>>,
    slots: Vec<(Vec<u8>, Vec<PagePosting>)>,
}

impl PdfPageIndex {
    pub fn parse(payload: &[u8]) -> Result<Self> {
        let mut cur = Cursor::new(payload);
        let mut magic = [0u8; 4];
        cur.read_exact(&mut magic).context("read pdf-pages magic")?;
        if magic != MAGIC {
            bail!("pdf-pages index: bad magic {:?}", magic);
        }
        let ver = cur.read_u16::<LittleEndian>()?;
        if ver != VERSION {
            bail!("pdf-pages index: unsupported version {}", ver);
        }
        let n = cur.read_u32::<LittleEndian>()? as usize;
        let mph_len = cur.read_u32::<LittleEndian>()? as usize;
        if n == 0 {
            return Ok(Self {
                mph: None,
                slots: Vec::new(),
            });
        }
        let pos = cur.position() as usize;
        if pos + mph_len > payload.len() {
            bail!("pdf-pages index: mph_blob extends past payload");
        }
        let mph: Mphf<Vec<u8>> =
            bincode::deserialize(&payload[pos..pos + mph_len])
                .context("parse pdf-pages MPH blob")?;
        let slot_start = pos + mph_len;
        let mut cur = Cursor::new(&payload[slot_start..]);
        let mut slots: Vec<(Vec<u8>, Vec<PagePosting>)> = Vec::with_capacity(n);
        for _ in 0..n {
            let tl = cur.read_u16::<LittleEndian>()? as usize;
            let mut term = vec![0u8; tl];
            cur.read_exact(&mut term)?;
            let pl = cur.read_u32::<LittleEndian>()? as usize;
            let mut postings = Vec::with_capacity(pl);
            for _ in 0..pl {
                let entry_idx = cur.read_u32::<LittleEndian>()?;
                let page = cur.read_u32::<LittleEndian>()?;
                postings.push(PagePosting { entry_idx, page });
            }
            slots.push((term, postings));
        }
        Ok(Self { mph: Some(mph), slots })
    }

    /// Postings for a canonical (lowercase ASCII, tokenizer-shape)
    /// term. Returns the posting list, already sorted by
    /// (entry_idx, page). `None` if the term isn't present.
    pub fn postings(&self, term: &[u8]) -> Option<&[PagePosting]> {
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

    /// Unique entries covered by the index (useful for enumeration
    /// / coverage reports). Derived from the slot postings; order is
    /// ascending.
    pub fn entries(&self) -> Vec<u32> {
        let mut set: BTreeMap<u32, ()> = BTreeMap::new();
        for (_, posts) in &self.slots {
            for p in posts {
                set.insert(p.entry_idx, ());
            }
        }
        set.into_keys().collect()
    }

    /// Candidate pages for a plaintext literal query, mirroring
    /// `TermIndex::candidates` but returning `(entry_idx, page)`
    /// tuples instead of entry indices. Semantics:
    ///
    /// - Query is tokenized exactly like a body (`crate::termidx::tokenize`);
    /// - Each query token resolves to the UNION of postings over every
    ///   indexed term whose bytes contain it (substring-correct — the
    ///   query literal `turp` still matches an indexed `turpentine`);
    /// - Tokens' posting sets are INTERSECTED so the final set is
    ///   `(entry_idx, page)` tuples containing every query token.
    ///
    /// `None` is returned when the query tokenizes to nothing OR any
    /// token has an empty substring-union — the caller MUST fall
    /// through to a full-page extraction in both cases because the
    /// index can't prove the literal is absent.
    pub fn candidates(&self, query: &str) -> Option<HashSet<PagePosting>> {
        let mut tokens: HashSet<Vec<u8>> = HashSet::new();
        crate::termidx::tokenize(query.as_bytes(), &mut tokens);
        if tokens.is_empty() {
            return None;
        }
        let mut sets: Vec<HashSet<PagePosting>> = Vec::with_capacity(tokens.len());
        for t in &tokens {
            let union = self.substring_union(t);
            if union.is_empty() {
                return None;
            }
            sets.push(union);
        }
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

    /// Union of postings for every indexed term whose bytes contain
    /// `needle` as a substring. Walks all slots — O(n_terms ×
    /// term_len), which is microseconds for the token counts we see
    /// in practice. Shared shape with `TermIndex::substring_union`.
    fn substring_union(&self, needle: &[u8]) -> HashSet<PagePosting> {
        let mut acc: HashSet<PagePosting> = HashSet::new();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_single_entry_multiple_pages() {
        let mut b = PdfPageIndexBuilder::new();
        b.add_page(5, 1, b"alpha omega one");
        b.add_page(5, 2, b"alpha beta two");
        b.add_page(5, 3, b"gamma delta three");
        let blob = b.finish().unwrap();
        let idx = PdfPageIndex::parse(&blob).unwrap();

        // "alpha" hits pages 1 and 2 of entry 5.
        let alpha = idx.postings(b"alpha").unwrap();
        assert_eq!(
            alpha,
            &[
                PagePosting { entry_idx: 5, page: 1 },
                PagePosting { entry_idx: 5, page: 2 },
            ],
        );
        // "gamma" only hits page 3.
        let gamma = idx.postings(b"gamma").unwrap();
        assert_eq!(gamma, &[PagePosting { entry_idx: 5, page: 3 }]);
        // Missing term returns None.
        assert!(idx.postings(b"notpresent").is_none());
    }

    #[test]
    fn roundtrip_multiple_entries_and_pages() {
        let mut b = PdfPageIndexBuilder::new();
        b.add_page(1, 1, b"shared term alpha");
        b.add_page(2, 7, b"shared term omega");
        b.add_page(3, 42, b"nothing in common");
        let blob = b.finish().unwrap();
        let idx = PdfPageIndex::parse(&blob).unwrap();
        let shared = idx.postings(b"shared").unwrap();
        assert_eq!(
            shared,
            &[
                PagePosting { entry_idx: 1, page: 1 },
                PagePosting { entry_idx: 2, page: 7 },
            ],
        );
        let entries = idx.entries();
        assert_eq!(entries, vec![1, 2, 3]);
    }

    #[test]
    fn empty_index_round_trips() {
        let b = PdfPageIndexBuilder::new();
        let blob = b.finish().unwrap();
        let idx = PdfPageIndex::parse(&blob).unwrap();
        assert!(idx.postings(b"anything").is_none());
        assert!(idx.entries().is_empty());
    }

    #[test]
    fn candidates_substring_match_covers_token_prefix() {
        let mut b = PdfPageIndexBuilder::new();
        b.add_page(5, 1, b"turpentine diaspora");
        b.add_page(5, 2, b"nothing relevant here");
        b.add_page(7, 3, b"something else turpentine");
        let blob = b.finish().unwrap();
        let idx = PdfPageIndex::parse(&blob).unwrap();
        // Query "turp" is a prefix of "turpentine" — the substring
        // resolver must still return the matching pages.
        let got = idx.candidates("turp").expect("non-empty result");
        assert_eq!(got.len(), 2);
        assert!(got.contains(&PagePosting { entry_idx: 5, page: 1 }));
        assert!(got.contains(&PagePosting { entry_idx: 7, page: 3 }));
    }

    #[test]
    fn candidates_intersection_of_multiple_tokens() {
        let mut b = PdfPageIndexBuilder::new();
        b.add_page(1, 1, b"alpha beta gamma");
        b.add_page(2, 1, b"alpha only");
        b.add_page(3, 1, b"beta only");
        let blob = b.finish().unwrap();
        let idx = PdfPageIndex::parse(&blob).unwrap();
        // Query with two tokens must intersect: only (1, 1) has both.
        let got = idx.candidates("alpha beta").expect("non-empty result");
        assert_eq!(got.len(), 1);
        assert!(got.contains(&PagePosting { entry_idx: 1, page: 1 }));
    }

    #[test]
    fn candidates_returns_none_when_token_missing() {
        let mut b = PdfPageIndexBuilder::new();
        b.add_page(1, 1, b"alpha beta gamma");
        let blob = b.finish().unwrap();
        let idx = PdfPageIndex::parse(&blob).unwrap();
        // "zzz" doesn't appear in any indexed token — the caller
        // must fall through to a full scan rather than claim 0.
        assert!(idx.candidates("zzz").is_none());
    }
}
