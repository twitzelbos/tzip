//! Free helpers shared across tzip serve's protocol adapters.
//! Factored out so the top-level `mod.rs` stays under the
//! deslop `long-file` 2000-line cap as new protocols land.

use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;

use crate::zipreader::Archive;

use super::Snapshot;

/// XML-escape a string value we're interpolating into a response
/// body. Covers only the five predefined entities — enough for
/// ETags, UploadIds, basenames, and WebDAV hrefs/display names.
pub(super) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Lower-case hex of a digest.
pub(super) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Case-insensitive header lookup — tiny_http stores the original
/// casing, callers use the lower-case canonical name.
pub(super) fn header_value(req: &tiny_http::Request, name: &str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str().to_string())
}

/// Parse an `x-amz-copy-source-range` header: `bytes=START-END`
/// (inclusive, as in HTTP Range).
pub(super) fn parse_copy_source_range(raw: &str) -> Result<(u64, u64)> {
    let rest = raw
        .trim()
        .strip_prefix("bytes=")
        .ok_or_else(|| anyhow!("copy-source-range must start with bytes=, got {:?}", raw))?;
    let (s, e) = rest
        .split_once('-')
        .ok_or_else(|| anyhow!("copy-source-range missing '-': {:?}", raw))?;
    let start: u64 = s
        .parse()
        .with_context(|| format!("bad copy-source-range start {:?}", s))?;
    let end: u64 = e
        .parse()
        .with_context(|| format!("bad copy-source-range end {:?}", e))?;
    Ok((start, end))
}

/// One `<Part>` entry a client lists in a CompleteMultipartUpload
/// XML body (`<CompleteMultipartUpload><Part><PartNumber>N</PartNumber><ETag>"abc"</ETag></Part>…</CompleteMultipartUpload>`).
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RequestedPart {
    pub(super) number: u32,
    pub(super) etag: String,
}

/// Parse a CompleteMultipartUpload XML body into the ordered part
/// list. Rejects out-of-order partNumbers (S3 requires strictly
/// ascending) and duplicate partNumbers.
pub(super) fn parse_complete_mpu_body(xml: &str) -> Result<Vec<RequestedPart>> {
    use quick_xml::events::Event;
    use quick_xml::reader::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut parts = Vec::<RequestedPart>::new();
    let mut in_part = false;
    let mut in_part_number = false;
    let mut in_etag = false;
    let mut cur_number: Option<u32> = None;
    let mut cur_etag: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.name().as_ref() {
                b"Part" => {
                    in_part = true;
                    cur_number = None;
                    cur_etag = None;
                }
                b"PartNumber" if in_part => in_part_number = true,
                b"ETag" if in_part => in_etag = true,
                _ => {}
            },
            Ok(Event::End(e)) => match e.name().as_ref() {
                b"Part" => {
                    in_part = false;
                    let n = cur_number
                        .ok_or_else(|| anyhow!("<Part> missing <PartNumber>"))?;
                    let et = cur_etag
                        .take()
                        .ok_or_else(|| anyhow!("<Part> missing <ETag>"))?;
                    if let Some(prev) = parts.last() {
                        if n <= prev.number {
                            bail!(
                                "CompleteMultipartUpload parts must be strictly ascending (got {} after {})",
                                n,
                                prev.number,
                            );
                        }
                    }
                    parts.push(RequestedPart { number: n, etag: et });
                }
                b"PartNumber" => in_part_number = false,
                b"ETag" => in_etag = false,
                _ => {}
            },
            Ok(Event::Text(e)) => {
                let s = e.unescape().unwrap_or_default().into_owned();
                if in_part_number {
                    cur_number = Some(s.trim().parse().with_context(|| {
                        format!("CompleteMultipartUpload <PartNumber>{}</>", s)
                    })?);
                } else if in_etag {
                    cur_etag = Some(s);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("CompleteMultipartUpload XML parse: {}", e),
            _ => {}
        }
        buf.clear();
    }
    Ok(parts)
}

/// True if `name` is a safe entry name to place under a staging
/// dir — no absolute paths, no `..` components, no empty segments.
/// Guards against a malicious client escaping the per-request
/// tempdir via the URL.
pub(super) fn is_safe_entry_name(name: &str) -> bool {
    if name.starts_with('/') {
        return false;
    }
    for seg in name.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
    }
    true
}

/// Open `archive_path`, parse CDR, return whether `entry_name`
/// exists. Used by tzip-mpu-v1 for `If-None-Match: *` and
/// pre-delete 404 checks.
pub(super) fn entry_exists(archive_path: &std::path::Path, entry_name: &str) -> Result<bool> {
    let f = File::open(archive_path)
        .with_context(|| format!("open {}", archive_path.display()))?;
    let arch = Archive::open_source(Box::new(f))
        .with_context(|| format!("parse {}", archive_path.display()))?;
    Ok(arch.lookup_entry_idx(entry_name).is_some())
}

// ── WebDAV PROPFIND XML builders ─────────────────────────────────────────

/// Build a WebDAV Multi-Status (207) response body listing the
/// target resource — always — and its immediate children when
/// `include_children` is set (Depth: 1). `path` is the archive-
/// relative path (`""` for root).
pub(super) fn build_propfind_xml(
    snap: &Snapshot,
    basename: &str,
    path: &str,
    archive_etag: &str,
    include_children: bool,
) -> Result<String> {
    let arch = snap.archive.lock().unwrap();
    let prefix: String = if path.is_empty() {
        String::new()
    } else if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{}/", path)
    };

    let mut files: Vec<(String, u64, u64)> = Vec::new();
    let mut dirs: std::collections::BTreeSet<String> = Default::default();
    if include_children {
        for i in 0..arch.len() {
            let e = arch.entry(i);
            let name = e.name.as_str();
            if !name.starts_with(prefix.as_str()) {
                continue;
            }
            let rel = &name[prefix.len()..];
            if rel.is_empty() {
                continue;
            }
            if let Some(sep) = rel.find('/') {
                dirs.insert(rel[..sep].to_string());
            } else if !name.ends_with('/') {
                files.push((rel.to_string(), e.uncomp_size, e.lfh_offset));
            }
        }
    }

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>");
    xml.push_str("<D:multistatus xmlns:D=\"DAV:\">");
    xml.push_str(&propfind_collection_response(basename, &prefix, archive_etag));
    for dir in &dirs {
        let child_path = format!("{}{}/", prefix, dir);
        xml.push_str(&propfind_collection_response(basename, &child_path, archive_etag));
    }
    for (name, size, offset) in &files {
        let href = format!("/{}/{}{}", basename, prefix, name);
        let etag = format!("\"{}-{:x}\"", archive_etag.trim_matches('"'), offset);
        xml.push_str(&propfind_file_response(&href, name, *size, &etag));
    }
    xml.push_str("</D:multistatus>");
    Ok(xml)
}

fn propfind_collection_response(basename: &str, rel_path: &str, archive_etag: &str) -> String {
    let href = if rel_path.is_empty() {
        format!("/{}/", basename)
    } else {
        format!("/{}/{}", basename, rel_path)
    };
    let display = rel_path.trim_end_matches('/').rsplit('/').next().unwrap_or(basename);
    format!(
        "<D:response>\
         <D:href>{}</D:href>\
         <D:propstat><D:prop>\
         <D:displayname>{}</D:displayname>\
         <D:resourcetype><D:collection/></D:resourcetype>\
         <D:getetag>{}</D:getetag>\
         </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
         </D:response>",
        xml_escape(&href),
        xml_escape(display),
        xml_escape(archive_etag),
    )
}

fn propfind_file_response(href: &str, display: &str, size: u64, etag: &str) -> String {
    format!(
        "<D:response>\
         <D:href>{}</D:href>\
         <D:propstat><D:prop>\
         <D:displayname>{}</D:displayname>\
         <D:resourcetype/>\
         <D:getcontentlength>{}</D:getcontentlength>\
         <D:getetag>{}</D:getetag>\
         </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
         </D:response>",
        xml_escape(href),
        xml_escape(display),
        size,
        xml_escape(etag),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_safe_entry_name_rejects_traversal() {
        assert!(is_safe_entry_name("file.txt"));
        assert!(is_safe_entry_name("sub/dir/file.txt"));
        assert!(is_safe_entry_name("..foo"));
        assert!(is_safe_entry_name("foo.."));
        assert!(!is_safe_entry_name(""));
        assert!(!is_safe_entry_name("/absolute"));
        assert!(!is_safe_entry_name("a/../b"));
        assert!(!is_safe_entry_name("a//b"));
        assert!(!is_safe_entry_name(".."));
        assert!(!is_safe_entry_name("./a"));
    }
}
