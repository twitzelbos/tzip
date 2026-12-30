//! #182 phase 1 — PDF metadata extraction.
//!
//! Parses a PDF's `/Info` dict + top-level structure to produce
//! the columnar-friendly `PdfMetadata` struct used by phase 2's
//! `--pdf-metadata` encoder hook. Enabled only with
//! `--features pdf-metadata` (because `lopdf` pulls in a nontrivial
//! parsing surface we'd rather not force on every default build).
//!
//! What this module does NOT do:
//! - XMP metadata parsing (follow-up; XMP is a separate RDF/XML
//!   sidecar inside PDFs that `lopdf` doesn't surface directly).
//! - Full-text extraction (that's the other half of #182, filed
//!   as its own scope — needs `pdf-extract` or equivalent plus
//!   page-level posting into the term index).
//! - DOI/arxiv_id regex extraction from body text. Needs full-text
//!   first.
//!
//! What it DOES do:
//! - Parse `/Info` dict: title, author, subject, keywords,
//!   creator, producer, creation_date, mod_date.
//! - Count pages via `Document::get_pages()`.
//! - Read the PDF version from the header.

#![cfg(feature = "pdf-metadata")]

use anyhow::{Context, Result};

/// Columnar-friendly PDF metadata. Every field is `Option<String>`
/// because real-world PDFs are inconsistent about which fields they
/// populate; `None` serialises as JSON `null`, which the columnar
/// builder handles as a missing cell.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PdfMetadata {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub keywords: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
    /// Raw PDF-date string like `D:20250101120000+00'00'`. Cleaning
    /// into ISO 8601 is left to the columnar query; the columnar
    /// schema has it as a string column.
    pub creation_date: Option<String>,
    pub mod_date: Option<String>,
    /// Page count. `None` only on malformed PDFs where
    /// `Document::get_pages()` returned nothing — `0` means a
    /// zero-page PDF, which is valid.
    pub page_count: Option<u32>,
    /// PDF version from the header (`%PDF-1.4`, `%PDF-2.0`, …).
    pub pdf_version: Option<String>,
}

/// Parse a PDF from raw bytes and extract its metadata. Returns
/// `Ok(PdfMetadata::default())` on any `/Info` field that's absent;
/// returns `Err` only when the PDF itself fails to parse.
pub fn extract(pdf: &[u8]) -> Result<PdfMetadata> {
    let doc = lopdf::Document::load_from(std::io::Cursor::new(pdf))
        .context("parse PDF via lopdf")?;

    let mut m = PdfMetadata::default();

    // PDF version — lopdf exposes it as a `String` field at
    // `doc.version` (e.g. `"1.4"`).
    if !doc.version.is_empty() {
        m.pdf_version = Some(doc.version.clone());
    }

    // Page count.
    let n_pages = doc.get_pages().len();
    m.page_count = Some(n_pages as u32);

    // `/Info` dict pulled through the trailer. Some PDFs omit it
    // entirely — that's a `None` for every text field below.
    if let Ok(info_ref) = doc.trailer.get(b"Info") {
        if let Ok((_, object_id)) = info_ref.as_reference().map(|r| ((), r)) {
            if let Ok(obj) = doc.get_object(object_id) {
                if let Ok(info) = obj.as_dict() {
                    m.title = get_string_field(info, b"Title");
                    m.author = get_string_field(info, b"Author");
                    m.subject = get_string_field(info, b"Subject");
                    m.keywords = get_string_field(info, b"Keywords");
                    m.creator = get_string_field(info, b"Creator");
                    m.producer = get_string_field(info, b"Producer");
                    m.creation_date = get_string_field(info, b"CreationDate");
                    m.mod_date = get_string_field(info, b"ModDate");
                }
            }
        }
    }

    Ok(m)
}

/// Pull a text field from a PDF dict. Returns `None` when the field
/// is absent, isn't a string, or contains no bytes. PDF text
/// strings can be either literal (parenthesised, PDFDocEncoding)
/// or hex (angle-bracketed). `lopdf` surfaces both as byte strings
/// via `as_str()`; we decode via `Document::decode_text` for
/// correct handling of UTF-16BE BOM-prefixed strings.
fn get_string_field(dict: &lopdf::Dictionary, key: &[u8]) -> Option<String> {
    let obj = dict.get(key).ok()?;
    let bytes = obj.as_str().ok()?;
    if bytes.is_empty() {
        return None;
    }
    // Simple heuristic for UTF-16 BOM; falls back to lossy UTF-8.
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        // UTF-16BE with BOM.
        let (pairs, _rem) = bytes[2..].as_chunks::<2>();
        let u16s: Vec<u16> = pairs
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return Some(String::from_utf16_lossy(&u16s));
    }
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// Serialise `PdfMetadata` as a JSON object matching the
/// `schemas/pdf-paper.json` columnar schema. Fields that are `None`
/// serialise as JSON `null`.
pub fn to_json(m: &PdfMetadata) -> String {
    use std::fmt::Write as _;
    let mut s = String::from("{");
    let mut first = true;

    fn field<T: std::fmt::Display>(s: &mut String, first: &mut bool, key: &str, v: Option<T>) {
        if !*first {
            s.push(',');
        }
        *first = false;
        write!(s, "\"{}\":", key).unwrap();
        match v {
            Some(val) => {
                let val_s = val.to_string();
                write!(s, "{}", json_string(&val_s)).unwrap();
            }
            None => s.push_str("null"),
        }
    }
    fn num_field(s: &mut String, first: &mut bool, key: &str, v: Option<u32>) {
        if !*first {
            s.push(',');
        }
        *first = false;
        match v {
            Some(val) => write!(s, "\"{}\":{}", key, val).unwrap(),
            None => write!(s, "\"{}\":null", key).unwrap(),
        }
    }

    field(&mut s, &mut first, "title", m.title.as_deref());
    field(&mut s, &mut first, "author", m.author.as_deref());
    field(&mut s, &mut first, "subject", m.subject.as_deref());
    field(&mut s, &mut first, "keywords", m.keywords.as_deref());
    field(&mut s, &mut first, "creator", m.creator.as_deref());
    field(&mut s, &mut first, "producer", m.producer.as_deref());
    field(&mut s, &mut first, "creation_date", m.creation_date.as_deref());
    field(&mut s, &mut first, "mod_date", m.mod_date.as_deref());
    num_field(&mut s, &mut first, "page_count", m.page_count);
    field(&mut s, &mut first, "pdf_version", m.pdf_version.as_deref());

    s.push('}');
    s.push('\n');
    s
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-crafted minimal PDF with a populated /Info dict.
    /// Exercises the parser against a known shape.
    fn tiny_pdf_with_info() -> Vec<u8> {
        // Simplest valid PDF layout: header + 3 objects (catalog,
        // pages, info) + xref + trailer + EOF. Byte offsets are
        // computed inline so the xref is correct.
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let off_1 = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off_2 = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let off_3 = pdf.len();
        pdf.extend_from_slice(
            b"3 0 obj\n<< /Title (My Tiny PDF) /Author (Thomas) \
              /Subject (Testing) /Keywords (pdf, test) \
              /Creator (tzip test harness) /Producer (hand-rolled) \
              /CreationDate (D:20260101120000Z) >>\nendobj\n",
        );
        let xref_off = pdf.len();
        pdf.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_1).as_bytes());
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_2).as_bytes());
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_3).as_bytes());
        pdf.extend_from_slice(
            b"trailer\n<< /Size 4 /Root 1 0 R /Info 3 0 R >>\nstartxref\n",
        );
        pdf.extend_from_slice(format!("{}\n", xref_off).as_bytes());
        pdf.extend_from_slice(b"%%EOF\n");
        pdf
    }

    #[test]
    fn extracts_info_dict_fields() {
        let pdf = tiny_pdf_with_info();
        let m = extract(&pdf).unwrap();
        assert_eq!(m.title.as_deref(), Some("My Tiny PDF"));
        assert_eq!(m.author.as_deref(), Some("Thomas"));
        assert_eq!(m.subject.as_deref(), Some("Testing"));
        assert_eq!(m.keywords.as_deref(), Some("pdf, test"));
        assert_eq!(m.creator.as_deref(), Some("tzip test harness"));
        assert_eq!(m.producer.as_deref(), Some("hand-rolled"));
        assert_eq!(m.creation_date.as_deref(), Some("D:20260101120000Z"));
        assert_eq!(m.mod_date, None, "ModDate was intentionally omitted");
        assert_eq!(m.page_count, Some(0));
        assert_eq!(m.pdf_version.as_deref(), Some("1.4"));
    }

    #[test]
    fn to_json_round_trips_through_serde_json() {
        let m = PdfMetadata {
            title: Some("A \"Quoted\" Title".into()),
            author: Some("Someone".into()),
            subject: None,
            keywords: None,
            creator: None,
            producer: None,
            creation_date: Some("D:20250101".into()),
            mod_date: None,
            page_count: Some(42),
            pdf_version: Some("1.7".into()),
        };
        let s = to_json(&m);
        let v: serde_json::Value = serde_json::from_str(&s)
            .unwrap_or_else(|e| panic!("to_json produced invalid JSON: {e}\n{s}"));
        assert_eq!(v["title"], "A \"Quoted\" Title");
        assert_eq!(v["author"], "Someone");
        assert_eq!(v["subject"], serde_json::Value::Null);
        assert_eq!(v["page_count"], 42);
        assert_eq!(v["pdf_version"], "1.7");
    }

    #[test]
    fn to_json_handles_newline_in_text() {
        let m = PdfMetadata {
            title: Some("Line 1\nLine 2\tTabbed".into()),
            ..Default::default()
        };
        let s = to_json(&m);
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["title"], "Line 1\nLine 2\tTabbed");
    }

    #[test]
    fn extract_handles_pdf_without_info_dict() {
        // Same catalog + pages tree, no /Info at all.
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.7\n");
        let off_1 = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off_2 = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let xref_off = pdf.len();
        pdf.extend_from_slice(b"xref\n0 3\n0000000000 65535 f \n");
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_1).as_bytes());
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_2).as_bytes());
        pdf.extend_from_slice(b"trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n");
        pdf.extend_from_slice(format!("{}\n", xref_off).as_bytes());
        pdf.extend_from_slice(b"%%EOF\n");

        let m = extract(&pdf).unwrap();
        assert_eq!(m.title, None);
        assert_eq!(m.author, None);
        assert_eq!(m.page_count, Some(0));
        assert_eq!(m.pdf_version.as_deref(), Some("1.7"));
    }

    #[test]
    fn extract_handles_utf16_bom_text() {
        // /Title as UTF-16BE with BOM `<FEFF 0048 0069>` = "Hi".
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let off_1 = pdf.len();
        pdf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off_2 = pdf.len();
        pdf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let off_3 = pdf.len();
        pdf.extend_from_slice(
            b"3 0 obj\n<< /Title <FEFF00480069> >>\nendobj\n",
        );
        let xref_off = pdf.len();
        pdf.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_1).as_bytes());
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_2).as_bytes());
        pdf.extend_from_slice(format!("{:010} 00000 n \n", off_3).as_bytes());
        pdf.extend_from_slice(b"trailer\n<< /Size 4 /Root 1 0 R /Info 3 0 R >>\nstartxref\n");
        pdf.extend_from_slice(format!("{}\n", xref_off).as_bytes());
        pdf.extend_from_slice(b"%%EOF\n");
        let m = extract(&pdf).unwrap();
        assert_eq!(m.title.as_deref(), Some("Hi"));
    }

    #[test]
    fn extract_returns_err_on_malformed_pdf() {
        let garbage = b"not a PDF";
        assert!(extract(garbage).is_err());
    }
}
