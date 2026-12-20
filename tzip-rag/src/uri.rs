//! `tzip://` URI parser and emitter.
//!
//! Grammar (per `docs/design/tzip-rag-foundation.md` §3):
//!
//! ```text
//! tzip://<archive-ref>#<fragment-params>
//!
//! archive-ref    := <sha256-hex>              // content-addressed form (implicit ca:)
//!                | ca:<sha256-hex>            // explicit content-addressed
//!                | path:<url-encoded-path>    // local path (transient; resolver may rewrite to ca:)
//!                | url:<url-encoded-url>      // remote URL (transient; resolver may rewrite to ca:)
//!
//! fragment-params:
//!   entry=<url-encoded-entry-name>            // required
//!   page=<N>                                  // optional, 1-indexed, PDFs
//!   bytes=<start>-<end>                       // optional, inclusive on decompressed plaintext
//!   line=<start>-<end>                        // optional, 1-indexed line range (text/code)
//!   chunk=<N>                                 // optional, synthetic chunk index
//! ```
//!
//! When both `page=` and `bytes=` are present, `bytes=` is authoritative;
//! `page=` is a citation hint. Likewise when both `bytes=` and `line=` are
//! present, `bytes=` wins and `line=` is a citation hint.

use serde::{Deserialize, Serialize};
use std::fmt;

/// How the archive is identified. The three forms carry different
/// stability guarantees; see `docs/design/tzip-rag-foundation.md` §5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ArchiveRef {
    /// 64-char lowercase hex SHA-256 of the archive bytes.
    /// The stable, tamper-evident form — what citations should land as
    /// once the archive has been written and hashed.
    Ca { sha256_hex: String },
    /// Local filesystem path (URL-decoded). Transient: resolvers
    /// should compute the archive SHA on open and treat it as `Ca`
    /// for integrity checks.
    Path { path: String },
    /// Remote URL (`s3://…` or `https://…`, URL-decoded). Same
    /// transient contract as `Path`.
    Url { url: String },
}

impl ArchiveRef {
    /// Short preview for log messages. Hex gets truncated to 12 chars.
    pub fn short(&self) -> String {
        match self {
            ArchiveRef::Ca { sha256_hex } => {
                let n = sha256_hex.len().min(12);
                format!("ca:{}", &sha256_hex[..n])
            }
            ArchiveRef::Path { path } => format!("path:{path}"),
            ArchiveRef::Url { url } => format!("url:{url}"),
        }
    }
}

/// A parsed `tzip://` URI.
///
/// Construct via [`TzipUri::parse`] or the builder-ish `with_*` methods.
/// Round-trips through [`fmt::Display`] without loss.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TzipUri {
    pub archive: ArchiveRef,
    /// Archive entry name (never URL-encoded internally; emitter encodes
    /// it on `Display`).
    pub entry: String,
    /// Inclusive decompressed-byte range `[start, end]`. When present,
    /// authoritative over `page` / `line`.
    pub bytes: Option<(u64, u64)>,
    /// 1-indexed PDF page. Citation hint only when `bytes` is set.
    pub page: Option<u32>,
    /// 1-indexed inclusive line range for text/code. Citation hint
    /// only when `bytes` is set.
    pub line: Option<(u32, u32)>,
    /// Synthetic chunk index within the entry — counts chunks produced
    /// by a given chunker invocation, not an addressable range.
    pub chunk: Option<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum UriError {
    #[error("tzip URI must start with `tzip://`, got {0:?}")]
    BadScheme(String),
    #[error("tzip URI missing fragment (the part after `#`)")]
    MissingFragment,
    #[error("tzip URI missing required `entry=` parameter")]
    MissingEntry,
    #[error("tzip URI archive-ref is empty")]
    EmptyArchiveRef,
    #[error("tzip URI `ca:` form expects 64-char lowercase hex SHA-256, got {0:?}")]
    BadSha256(String),
    #[error("tzip URI `bytes=` expects `start-end`, got {0:?}")]
    BadBytes(String),
    #[error("tzip URI `line=` expects `start-end`, got {0:?}")]
    BadLine(String),
    #[error("tzip URI `page=` expects a positive integer, got {0:?}")]
    BadPage(String),
    #[error("tzip URI `chunk=` expects a non-negative integer, got {0:?}")]
    BadChunk(String),
    #[error("tzip URI has duplicate `{0}=` parameter")]
    DuplicateParam(&'static str),
    #[error("tzip URI has unknown parameter {0:?}")]
    UnknownParam(String),
    #[error("tzip URI byte range reversed: start {0} > end {1}")]
    ReversedBytes(u64, u64),
    #[error("tzip URI line range reversed: start {0} > end {1}")]
    ReversedLines(u32, u32),
    #[error("tzip URI URL-decoding failed on {field}: {source}")]
    Decode {
        field: &'static str,
        #[source]
        source: std::string::FromUtf8Error,
    },
}

impl TzipUri {
    /// Parse a `tzip://…` URI. See the module-level grammar.
    pub fn parse(raw: &str) -> Result<Self, UriError> {
        let rest = raw
            .strip_prefix("tzip://")
            .ok_or_else(|| UriError::BadScheme(raw.to_string()))?;

        let (archive_part, fragment) =
            rest.split_once('#').ok_or(UriError::MissingFragment)?;
        if archive_part.is_empty() {
            return Err(UriError::EmptyArchiveRef);
        }

        let archive = parse_archive_ref(archive_part)?;

        let mut entry: Option<String> = None;
        let mut bytes: Option<(u64, u64)> = None;
        let mut page: Option<u32> = None;
        let mut line: Option<(u32, u32)> = None;
        let mut chunk: Option<u32> = None;

        for pair in fragment.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            match key {
                "entry" => {
                    if entry.is_some() {
                        return Err(UriError::DuplicateParam("entry"));
                    }
                    entry = Some(decode_component(value, "entry")?);
                }
                "bytes" => {
                    if bytes.is_some() {
                        return Err(UriError::DuplicateParam("bytes"));
                    }
                    bytes = Some(parse_bytes(value)?);
                }
                "page" => {
                    if page.is_some() {
                        return Err(UriError::DuplicateParam("page"));
                    }
                    page = Some(parse_page(value)?);
                }
                "line" => {
                    if line.is_some() {
                        return Err(UriError::DuplicateParam("line"));
                    }
                    line = Some(parse_line(value)?);
                }
                "chunk" => {
                    if chunk.is_some() {
                        return Err(UriError::DuplicateParam("chunk"));
                    }
                    chunk = Some(parse_chunk(value)?);
                }
                _ => return Err(UriError::UnknownParam(key.to_string())),
            }
        }

        Ok(TzipUri {
            archive,
            entry: entry.ok_or(UriError::MissingEntry)?,
            bytes,
            page,
            line,
            chunk,
        })
    }

    /// Minimal constructor: archive + entry, no range params.
    pub fn new(archive: ArchiveRef, entry: impl Into<String>) -> Self {
        Self {
            archive,
            entry: entry.into(),
            bytes: None,
            page: None,
            line: None,
            chunk: None,
        }
    }

    pub fn with_bytes(mut self, start: u64, end: u64) -> Self {
        self.bytes = Some((start, end));
        self
    }

    pub fn with_page(mut self, page: u32) -> Self {
        self.page = Some(page);
        self
    }

    pub fn with_line(mut self, start: u32, end: u32) -> Self {
        self.line = Some((start, end));
        self
    }

    pub fn with_chunk(mut self, idx: u32) -> Self {
        self.chunk = Some(idx);
        self
    }
}

fn parse_archive_ref(raw: &str) -> Result<ArchiveRef, UriError> {
    if let Some(hex) = raw.strip_prefix("ca:") {
        validate_sha256_hex(hex)?;
        Ok(ArchiveRef::Ca {
            sha256_hex: hex.to_string(),
        })
    } else if let Some(enc) = raw.strip_prefix("path:") {
        Ok(ArchiveRef::Path {
            path: decode_component(enc, "path")?,
        })
    } else if let Some(enc) = raw.strip_prefix("url:") {
        Ok(ArchiveRef::Url {
            url: decode_component(enc, "url")?,
        })
    } else {
        // Implicit ca: — bare hex.
        validate_sha256_hex(raw)?;
        Ok(ArchiveRef::Ca {
            sha256_hex: raw.to_string(),
        })
    }
}

fn validate_sha256_hex(s: &str) -> Result<(), UriError> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Err(UriError::BadSha256(s.to_string()));
    }
    Ok(())
}

fn parse_bytes(s: &str) -> Result<(u64, u64), UriError> {
    let (start_s, end_s) = s
        .split_once('-')
        .ok_or_else(|| UriError::BadBytes(s.to_string()))?;
    let start: u64 = start_s
        .parse()
        .map_err(|_| UriError::BadBytes(s.to_string()))?;
    let end: u64 = end_s
        .parse()
        .map_err(|_| UriError::BadBytes(s.to_string()))?;
    if start > end {
        return Err(UriError::ReversedBytes(start, end));
    }
    Ok((start, end))
}

fn parse_line(s: &str) -> Result<(u32, u32), UriError> {
    let (start_s, end_s) = s
        .split_once('-')
        .ok_or_else(|| UriError::BadLine(s.to_string()))?;
    let start: u32 = start_s
        .parse()
        .map_err(|_| UriError::BadLine(s.to_string()))?;
    let end: u32 = end_s
        .parse()
        .map_err(|_| UriError::BadLine(s.to_string()))?;
    if start > end {
        return Err(UriError::ReversedLines(start, end));
    }
    Ok((start, end))
}

fn parse_page(s: &str) -> Result<u32, UriError> {
    let n: u32 = s.parse().map_err(|_| UriError::BadPage(s.to_string()))?;
    if n == 0 {
        return Err(UriError::BadPage(s.to_string()));
    }
    Ok(n)
}

fn parse_chunk(s: &str) -> Result<u32, UriError> {
    s.parse().map_err(|_| UriError::BadChunk(s.to_string()))
}

/// Percent-decode a URI component.
fn decode_component(s: &str, field: &'static str) -> Result<String, UriError> {
    let mut bytes = Vec::with_capacity(s.len());
    let mut iter = s.as_bytes().iter().copied();
    while let Some(b) = iter.next() {
        if b == b'%' {
            let hi = iter.next();
            let lo = iter.next();
            match (hi, lo) {
                (Some(h), Some(l)) if h.is_ascii_hexdigit() && l.is_ascii_hexdigit() => {
                    let byte = (hex_val(h) << 4) | hex_val(l);
                    bytes.push(byte);
                }
                _ => {
                    bytes.push(b'%');
                    if let Some(h) = hi {
                        bytes.push(h);
                    }
                    if let Some(l) = lo {
                        bytes.push(l);
                    }
                }
            }
        } else if b == b'+' {
            // `+` inside fragments is literal, NOT space (unlike query strings).
            // We keep the standard URI semantics.
            bytes.push(b'+');
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).map_err(|source| UriError::Decode { field, source })
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

/// Percent-encode everything that isn't an "unreserved" character per
/// RFC 3986 §2.3. Deliberately strict — we want deterministic output
/// so URI round-trips are byte-identical.
fn encode_component(s: &str, out: &mut String) {
    for &b in s.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
}

impl fmt::Display for ArchiveRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveRef::Ca { sha256_hex } => {
                // Always emit the explicit `ca:` prefix on write — the
                // bare-hex implicit form is a read-time convenience
                // only. Deterministic emission is the whole point.
                write!(f, "ca:{sha256_hex}")
            }
            ArchiveRef::Path { path } => {
                let mut enc = String::new();
                encode_component(path, &mut enc);
                write!(f, "path:{enc}")
            }
            ArchiveRef::Url { url } => {
                let mut enc = String::new();
                encode_component(url, &mut enc);
                write!(f, "url:{enc}")
            }
        }
    }
}

impl fmt::Display for TzipUri {
    /// Canonical form: `tzip://<archive>#entry=<enc>[&bytes=…][&page=…][&line=…][&chunk=…]`.
    /// Parameter order is fixed — entry, bytes, page, line, chunk — so
    /// two URIs with the same semantics render identically.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tzip://{}#entry=", self.archive)?;
        let mut enc = String::new();
        encode_component(&self.entry, &mut enc);
        f.write_str(&enc)?;
        if let Some((s, e)) = self.bytes {
            write!(f, "&bytes={s}-{e}")?;
        }
        if let Some(p) = self.page {
            write!(f, "&page={p}")?;
        }
        if let Some((s, e)) = self.line {
            write!(f, "&line={s}-{e}")?;
        }
        if let Some(c) = self.chunk {
            write!(f, "&chunk={c}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "3a7f1c9d2e4b5a6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c";

    #[test]
    fn parse_ca_full() {
        let u = TzipUri::parse(&format!(
            "tzip://ca:{SHA}#entry=docs/paper.pdf&page=3&bytes=1024-2048"
        ))
        .unwrap();
        assert_eq!(u.archive, ArchiveRef::Ca { sha256_hex: SHA.to_string() });
        assert_eq!(u.entry, "docs/paper.pdf");
        assert_eq!(u.bytes, Some((1024, 2048)));
        assert_eq!(u.page, Some(3));
        assert_eq!(u.line, None);
        assert_eq!(u.chunk, None);
    }

    #[test]
    fn parse_bare_hex_implies_ca() {
        let u = TzipUri::parse(&format!("tzip://{SHA}#entry=a.txt")).unwrap();
        assert_eq!(u.archive, ArchiveRef::Ca { sha256_hex: SHA.to_string() });
    }

    #[test]
    fn parse_path() {
        let u = TzipUri::parse("tzip://path:.%2Fcorpus.zip#entry=src/lib.rs&chunk=7").unwrap();
        assert_eq!(u.archive, ArchiveRef::Path { path: "./corpus.zip".into() });
        assert_eq!(u.entry, "src/lib.rs");
        assert_eq!(u.chunk, Some(7));
    }

    #[test]
    fn parse_url_s3() {
        let u = TzipUri::parse(
            "tzip://url:s3%3A%2F%2Fbucket%2Farchive.zip#entry=notes.md",
        )
        .unwrap();
        assert_eq!(u.archive, ArchiveRef::Url { url: "s3://bucket/archive.zip".into() });
    }

    #[test]
    fn parse_line_range() {
        let u = TzipUri::parse(&format!("tzip://ca:{SHA}#entry=src/lib.rs&line=42-99")).unwrap();
        assert_eq!(u.line, Some((42, 99)));
    }

    #[test]
    fn display_roundtrip_ca() {
        let u = TzipUri::new(
            ArchiveRef::Ca { sha256_hex: SHA.to_string() },
            "docs/paper.pdf",
        )
        .with_bytes(1024, 2048)
        .with_page(3);
        let s = u.to_string();
        assert_eq!(s, format!("tzip://ca:{SHA}#entry=docs/paper.pdf&bytes=1024-2048&page=3"));
        let parsed = TzipUri::parse(&s).unwrap();
        assert_eq!(parsed, u);
    }

    #[test]
    fn display_roundtrip_path_encodes() {
        let u = TzipUri::new(
            ArchiveRef::Path { path: "/tmp/with space.zip".into() },
            "a b/c.txt",
        );
        let s = u.to_string();
        assert!(s.contains("%20"), "expected space to be percent-encoded, got {s}");
        let parsed = TzipUri::parse(&s).unwrap();
        assert_eq!(parsed, u);
    }

    #[test]
    fn param_order_canonical() {
        // Construction order shouldn't change display order.
        let u = TzipUri::new(ArchiveRef::Ca { sha256_hex: SHA.to_string() }, "x")
            .with_chunk(1)
            .with_line(2, 3)
            .with_page(4)
            .with_bytes(5, 6);
        let s = u.to_string();
        assert_eq!(s, format!("tzip://ca:{SHA}#entry=x&bytes=5-6&page=4&line=2-3&chunk=1"));
    }

    #[test]
    fn rejects_bad_scheme() {
        assert!(matches!(
            TzipUri::parse("https://example.com/#entry=x"),
            Err(UriError::BadScheme(_))
        ));
    }

    #[test]
    fn rejects_missing_fragment() {
        assert!(matches!(
            TzipUri::parse(&format!("tzip://ca:{SHA}")),
            Err(UriError::MissingFragment)
        ));
    }

    #[test]
    fn rejects_missing_entry() {
        let e = TzipUri::parse(&format!("tzip://ca:{SHA}#bytes=0-1")).unwrap_err();
        assert!(matches!(e, UriError::MissingEntry), "got {e:?}");
    }

    #[test]
    fn rejects_bad_sha() {
        let e = TzipUri::parse("tzip://ca:notahex#entry=x").unwrap_err();
        assert!(matches!(e, UriError::BadSha256(_)), "got {e:?}");
    }

    #[test]
    fn rejects_uppercase_sha() {
        let uc = "3A7F1C9D2E4B5A6C7D8E9F0A1B2C3D4E5F6A7B8C9D0E1F2A3B4C5D6E7F8A9B0C";
        assert!(matches!(
            TzipUri::parse(&format!("tzip://ca:{uc}#entry=x")),
            Err(UriError::BadSha256(_))
        ));
    }

    #[test]
    fn rejects_reversed_bytes() {
        let e = TzipUri::parse(&format!("tzip://ca:{SHA}#entry=x&bytes=10-5")).unwrap_err();
        assert!(matches!(e, UriError::ReversedBytes(10, 5)), "got {e:?}");
    }

    #[test]
    fn rejects_zero_page() {
        let e = TzipUri::parse(&format!("tzip://ca:{SHA}#entry=x&page=0")).unwrap_err();
        assert!(matches!(e, UriError::BadPage(_)), "got {e:?}");
    }

    #[test]
    fn rejects_duplicate_entry() {
        let e = TzipUri::parse(&format!("tzip://ca:{SHA}#entry=a&entry=b")).unwrap_err();
        assert!(matches!(e, UriError::DuplicateParam("entry")), "got {e:?}");
    }

    #[test]
    fn rejects_unknown_param() {
        let e = TzipUri::parse(&format!("tzip://ca:{SHA}#entry=x&wat=y")).unwrap_err();
        assert!(matches!(e, UriError::UnknownParam(ref k) if k == "wat"), "got {e:?}");
    }

    #[test]
    fn short_truncates_hex() {
        let r = ArchiveRef::Ca { sha256_hex: SHA.to_string() };
        assert_eq!(r.short(), "ca:3a7f1c9d2e4b");
    }
}
