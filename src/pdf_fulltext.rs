//! #182 phase 2 — per-page PDF text extraction.
//!
//! Companion to `pdf_metadata`: walks the same lopdf `Document`, but
//! produces per-page (`page_num`, `text`) tuples rather than a
//! single `/Info`-dict synthesis. Feeds the `.tzip/pdf-pages.v1`
//! index so `tzip pdf-search` can report "page 47 of handbook.pdf"
//! instead of just "handbook.pdf".
//!
//! Enabled by `--features pdf-metadata` (same lopdf dep as the
//! metadata extractor).

#![cfg(feature = "pdf-metadata")]

use anyhow::{Context, Result};

/// Page-level extraction cap. lopdf's `extract_text` defaults to
/// 2 GiB of decompressed stream per page; cap at 8 MiB each so a
/// malicious / malformed PDF can't blow through a corpus walk. A
/// legitimate dense-math page is at most a few hundred KB of
/// decompressed stream.
const MAX_PAGE_DECOMPRESSED: usize = 8 * 1024 * 1024;

/// Extract text per page. Returns one `(page_num, text)` tuple per
/// page present in the document, with `page_num` 1-indexed to match
/// how PDFs number themselves. Pages whose extractor errors are
/// skipped (malformed content stream, missing /Font — the common
/// failure modes), so a mostly-OK PDF still yields the pages it
/// could decode.
///
/// Returns an empty vec for a zero-page document; returns `Err` only
/// when lopdf fails to parse the PDF structure at all (not on per-
/// page decode failures).
pub fn extract_pages(pdf: &[u8]) -> Result<Vec<(u32, String)>> {
    let doc = lopdf::Document::load_from(std::io::Cursor::new(pdf))
        .context("parse PDF via lopdf")?;
    let pages = doc.get_pages();
    let mut out = Vec::with_capacity(pages.len());
    for &page_num in pages.keys() {
        // lopdf's chunk extractor returns a Vec<Result<String>> per
        // page — any Err inside is a per-chunk decode failure.
        // Concatenate every successful chunk; silently drop failed
        // chunks so a mostly-decodable page still contributes text.
        let chunks = doc.extract_text_chunks_with_limit(
            &[page_num],
            MAX_PAGE_DECOMPRESSED,
        );
        let mut text = String::new();
        for chunk in chunks {
            if let Ok(s) = chunk {
                text.push_str(&s);
            }
        }
        if !text.is_empty() {
            out.push((page_num, text));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal in-memory PDF with two pages of plain text content
    // streams. Generated via lopdf's own builder so the test doesn't
    // depend on a third-party PDF toolchain.
    fn two_page_pdf(page_a: &str, page_b: &str) -> Vec<u8> {
        use lopdf::content::{Content, Operation};
        use lopdf::dictionary;
        use lopdf::{Document, Object, Stream};

        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });

        let make_page = |doc: &mut Document, text: &str| -> lopdf::ObjectId {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Td", vec![100.into(), 700.into()]),
                    Operation::new(
                        "Tj",
                        vec![Object::string_literal(text.to_string())],
                    ),
                    Operation::new("ET", vec![]),
                ],
            };
            let content_id = doc.add_object(Stream::new(
                dictionary! {},
                content.encode().unwrap(),
            ));
            doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
            })
        };

        let page_a_id = make_page(&mut doc, page_a);
        let page_b_id = make_page(&mut doc, page_b);
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_a_id.into(), page_b_id.into()],
            "Count" => 2,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        };
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut buf: Vec<u8> = Vec::new();
        doc.save_to(&mut buf).unwrap();
        buf
    }

    #[test]
    fn extracts_text_per_page() {
        let pdf = two_page_pdf("alpha omega one", "beta gamma two");
        let pages = extract_pages(&pdf).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].0, 1);
        assert!(
            pages[0].1.contains("alpha"),
            "page 1 text missing 'alpha': {:?}",
            pages[0].1
        );
        assert_eq!(pages[1].0, 2);
        assert!(
            pages[1].1.contains("beta"),
            "page 2 text missing 'beta': {:?}",
            pages[1].1
        );
    }

    #[test]
    fn non_pdf_bytes_error() {
        let bogus = b"not a pdf at all";
        assert!(extract_pages(bogus).is_err());
    }
}
