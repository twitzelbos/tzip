//! Format dispatch — pick a chunking strategy based on entry name
//! and config, then drive it.

use super::{code, pdf, text, ChunkConfig, ChunkFormat, RawChunk};

/// Resolve `ChunkFormat::Auto` to a concrete format by inspecting the
/// entry name's extension. Anything we don't know is treated as text.
pub fn pick_format(entry_name: &str, hint: ChunkFormat) -> ChunkFormat {
    if hint != ChunkFormat::Auto {
        return hint;
    }
    let lower = entry_name.to_ascii_lowercase();
    if lower.ends_with(".pdf") {
        return ChunkFormat::Pdf;
    }
    for ext in [
        ".rs", ".py", ".js", ".ts", ".tsx", ".jsx", ".go", ".c", ".h", ".hpp", ".cpp",
        ".cc", ".java", ".kt", ".swift", ".rb", ".php", ".cs", ".scala", ".sh",
        ".bash", ".zsh", ".sql",
    ] {
        if lower.ends_with(ext) {
            return ChunkFormat::Code;
        }
    }
    ChunkFormat::Text
}

/// Input to a chunker. Either we have a UTF-8 decoded string (text,
/// code, or PDF-extracted text) or a list of per-page PDF strings.
#[derive(Debug)]
pub enum ChunkInput<'a> {
    Text(&'a str),
    PdfPages(&'a [String]),
}

/// Drive the chunker for one entry. Returns raw chunks (caller pairs
/// them with a URI via `finalize_chunks` in the parent module).
pub fn chunk_entry(input: ChunkInput<'_>, format: ChunkFormat, cfg: &ChunkConfig) -> Vec<RawChunk> {
    match (format, input) {
        (ChunkFormat::Text, ChunkInput::Text(s)) => text::chunk_text(s, cfg.chunk_size, cfg.chunk_overlap, 0),
        (ChunkFormat::Code, ChunkInput::Text(s)) => {
            #[cfg(feature = "code-semantic")]
            {
                if cfg.code_semantic {
                    return code::chunk_semantic(s, "auto");
                }
            }
            code::chunk_character(s, cfg.chunk_size, cfg.chunk_overlap)
        }
        (ChunkFormat::Pdf, ChunkInput::PdfPages(pages)) => {
            if cfg.pdf_pages {
                pdf::chunk_per_page(pages)
            } else {
                pdf::chunk_concat(pages, cfg.chunk_size, cfg.chunk_overlap)
            }
        }
        // PDF-config applied to text input (no lopdf feature): fall back to text.
        (ChunkFormat::Pdf, ChunkInput::Text(s)) => {
            text::chunk_text(s, cfg.chunk_size, cfg.chunk_overlap, 0)
        }
        // PDF-page input but format override to text/code is odd — flatten and chunk.
        (ChunkFormat::Text, ChunkInput::PdfPages(pages))
        | (ChunkFormat::Code, ChunkInput::PdfPages(pages)) => {
            let joined = pages.join("\n");
            text::chunk_text(&joined, cfg.chunk_size, cfg.chunk_overlap, 0)
        }
        (ChunkFormat::Auto, inp) => {
            // Caller should have resolved Auto via `pick_format` first.
            // Fall back to safest path: treat as text if possible.
            match inp {
                ChunkInput::Text(s) => text::chunk_text(s, cfg.chunk_size, cfg.chunk_overlap, 0),
                ChunkInput::PdfPages(pages) => pdf::chunk_per_page(pages),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_pdf_by_extension() {
        assert_eq!(pick_format("docs/paper.pdf", ChunkFormat::Auto), ChunkFormat::Pdf);
        assert_eq!(pick_format("Report.PDF", ChunkFormat::Auto), ChunkFormat::Pdf);
    }

    #[test]
    fn pick_code_by_extension() {
        assert_eq!(pick_format("src/lib.rs", ChunkFormat::Auto), ChunkFormat::Code);
        assert_eq!(pick_format("foo/bar.py", ChunkFormat::Auto), ChunkFormat::Code);
    }

    #[test]
    fn pick_text_default() {
        assert_eq!(pick_format("notes.md", ChunkFormat::Auto), ChunkFormat::Text);
        assert_eq!(pick_format("README", ChunkFormat::Auto), ChunkFormat::Text);
    }

    #[test]
    fn hint_overrides_auto() {
        assert_eq!(pick_format("docs/paper.pdf", ChunkFormat::Text), ChunkFormat::Text);
    }

    #[test]
    fn dispatch_text() {
        let cfg = ChunkConfig::default();
        let out = chunk_entry(ChunkInput::Text("hello world"), ChunkFormat::Text, &cfg);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn dispatch_pdf_per_page() {
        let pages = vec!["a".to_string(), "b".to_string()];
        let cfg = ChunkConfig { pdf_pages: true, ..ChunkConfig::default() };
        let out = chunk_entry(ChunkInput::PdfPages(&pages), ChunkFormat::Pdf, &cfg);
        assert_eq!(out.len(), 2);
    }
}
