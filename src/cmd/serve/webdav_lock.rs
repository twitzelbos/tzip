//! WebDAV LOCK / UNLOCK — Phase 5c of #160. Advisory exclusive
//! write locks on individual archive entries, per RFC 4918 §9.10
//! and §9.11. Shared locks are NOT supported (v1 scope).
//!
//! Enforcement is advisory and scoped to WebDAV verbs: a
//! concurrently-stacked `s3-subset` or `tzip-mpu-v1` writer on
//! the same archive will NOT honor these locks. Documented in
//! the README.
//!
//! State lives in a `Mutex<HashMap<token, LockInfo>>` on
//! `ServeState`. Locks have a default 1 h timeout; a follow-up
//! can add LOCK refresh and operator-tunable timeouts.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use rand::RngCore;

use super::helpers::{header_value, xml_escape};
use super::{Reply, ServeProtocol, ServeState};

/// Default lock timeout — 1 h matches most WebDAV servers.
const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(3600);

/// One active WebDAV lock. Keyed by `token` in the registry.
#[derive(Debug, Clone)]
pub(super) struct LockInfo {
    /// Archive-relative entry path (what the URL resolves to).
    pub(super) path: String,
    /// Opaque `<D:owner>…</D:owner>` body supplied by the
    /// client; stored for a future `lockdiscovery` PROPFIND
    /// response. Not read elsewhere yet — hence the allow.
    #[allow(dead_code)]
    pub(super) owner_xml: String,
    pub(super) expires_at: SystemTime,
}

pub(super) type LockRegistry = Mutex<HashMap<String, LockInfo>>;

fn fresh_lock_token() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in &bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Extract the `opaquelocktoken:XXXX` token substring from a
/// request's `If` header. The WebDAV `If` grammar is more
/// expressive than this single-token case; v1 handles the
/// common `If: (<opaquelocktoken:XXXX>)` form clients emit.
pub(super) fn token_from_if_header(if_hdr: &str) -> Option<String> {
    let start = if_hdr.find("opaquelocktoken:")?;
    let after = &if_hdr[start + "opaquelocktoken:".len()..];
    let end = after.find(|c: char| c == '>' || c == ')' || c.is_whitespace())
        .unwrap_or(after.len());
    Some(after[..end].to_string())
}

impl ServeState {
    /// GC any expired locks. Cheap; called opportunistically
    /// on every LOCK / write check.
    fn gc_expired_locks(&self) {
        let now = SystemTime::now();
        let mut reg = self.webdav_locks.lock().unwrap_or_else(|e| e.into_inner());
        reg.retain(|_, l| l.expires_at > now);
    }

    /// True iff `path` is currently locked AND the request's
    /// `If` header doesn't match the active lock token.
    /// Callers (WebDAV PUT/DELETE/MKCOL) 423 the request.
    pub(super) fn webdav_locked_by_other(
        &self,
        path: &str,
        if_header: Option<&str>,
    ) -> bool {
        self.gc_expired_locks();
        let reg = self.webdav_locks.lock().unwrap_or_else(|e| e.into_inner());
        let active_token = reg
            .iter()
            .find_map(|(tok, info)| if info.path == path { Some(tok.clone()) } else { None });
        let Some(active) = active_token else {
            return false;
        };
        let presented = if_header.and_then(token_from_if_header);
        presented.as_deref() != Some(active.as_str())
    }

    /// `LOCK /<archive>/<entry>` — grant an exclusive write
    /// lock. Returns 200 with a `Lock-Token` header + the
    /// standard `<lockdiscovery>` XML body.
    pub(super) fn webdav_lock(
        &self,
        req: &mut tiny_http::Request,
        name: &str,
    ) -> Result<Reply> {
        if !self.writes_enabled(ServeProtocol::WebDavV1) {
            return Ok(Reply::text(405, "tzip serve: webdav-v1 is read-only\n"));
        }
        self.gc_expired_locks();

        // Refuse to issue two exclusive locks on the same path.
        {
            let reg = self.webdav_locks.lock().unwrap_or_else(|e| e.into_inner());
            if reg.values().any(|l| l.path == name) {
                return Ok(Reply::text(423, &format!("LOCK: {} is already locked\n", name)));
            }
        }

        // Pull owner XML out of the body. Keep it opaque so we
        // can echo it back verbatim in lockdiscovery responses.
        let mut body = String::new();
        let _ = req.as_reader().read_to_string(&mut body);
        let owner_xml = extract_owner_fragment(&body).unwrap_or_default();

        let token = fresh_lock_token();
        let expires_at = SystemTime::now() + DEFAULT_LOCK_TIMEOUT;

        {
            let mut reg = self.webdav_locks.lock().unwrap_or_else(|e| e.into_inner());
            reg.insert(
                token.clone(),
                LockInfo {
                    path: name.to_string(),
                    owner_xml: owner_xml.clone(),
                    expires_at,
                },
            );
        }

        let href = format!("/{}/{}", self.basename, name);
        let token_uri = format!("opaquelocktoken:{}", token);
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <D:prop xmlns:D=\"DAV:\">\
             <D:lockdiscovery><D:activelock>\
             <D:locktype><D:write/></D:locktype>\
             <D:lockscope><D:exclusive/></D:lockscope>\
             <D:depth>0</D:depth>\
             <D:owner>{}</D:owner>\
             <D:timeout>Second-{}</D:timeout>\
             <D:locktoken><D:href>{}</D:href></D:locktoken>\
             <D:lockroot><D:href>{}</D:href></D:lockroot>\
             </D:activelock></D:lockdiscovery>\
             </D:prop>",
            owner_xml,
            DEFAULT_LOCK_TIMEOUT.as_secs(),
            xml_escape(&token_uri),
            xml_escape(&href),
        );
        Ok(Reply::bytes(200, xml.into_bytes())
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Lock-Token", &format!("<{}>", token_uri)))
    }

    /// `UNLOCK /<archive>/<entry>` — release the lock identified
    /// by the `Lock-Token` header. 204 on success; 409 Conflict
    /// if the token doesn't match a live lock on this path.
    pub(super) fn webdav_unlock(
        &self,
        req: &mut tiny_http::Request,
        name: &str,
    ) -> Result<Reply> {
        if !self.writes_enabled(ServeProtocol::WebDavV1) {
            return Ok(Reply::text(405, "tzip serve: webdav-v1 is read-only\n"));
        }
        let token = header_value(req, "lock-token")
            .and_then(|v| token_from_if_header(&v))
            .ok_or_else(|| anyhow::anyhow!("UNLOCK: missing or malformed Lock-Token header"))
            .context("UNLOCK parse")?;

        let mut reg = self.webdav_locks.lock().unwrap_or_else(|e| e.into_inner());
        match reg.get(&token) {
            Some(l) if l.path == name => {
                reg.remove(&token);
                Ok(Reply::empty(204))
            }
            _ => Ok(Reply::text(409, "UNLOCK: no matching lock on this resource\n")),
        }
    }
}

/// Slice the `<D:owner>…</D:owner>` inner XML out of a LOCK
/// request body, if present. XML-escape nothing — we echo it
/// back as a child node of our response's `<D:owner>`, so the
/// original markup survives round-trips (client-stored names,
/// mailto hrefs, etc.). Namespace prefix may be `D:` or any
/// other (clients use their own). Returns empty string when no
/// owner is present.
fn extract_owner_fragment(body: &str) -> Option<String> {
    // Look for `<…:owner>` or `<owner>`. Short-circuit if absent.
    let open_start = body.find("owner>")?;
    // Walk back to the opening `<` of this element.
    let open_lt = body[..open_start].rfind('<')?;
    let open_end = open_start + "owner>".len();
    let rest = &body[open_end..];
    // Match the closing tag. We accept either `</…:owner>` or
    // `</owner>` — WebDAV clients routinely use both.
    let close_start = rest.find("owner>")?;
    let close_lt = rest[..close_start].rfind("</")?;
    let _ = open_lt;
    Some(rest[..close_lt].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::{extract_owner_fragment, token_from_if_header};

    #[test]
    fn token_from_if_header_handles_common_forms() {
        assert_eq!(
            token_from_if_header("(<opaquelocktoken:abc123>)").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            token_from_if_header("<opaquelocktoken:xyz-456>").as_deref(),
            Some("xyz-456")
        );
        assert_eq!(token_from_if_header("(<urn:other:nope>)"), None);
    }

    #[test]
    fn extract_owner_fragment_pulls_inner_xml() {
        let body = r#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner><D:href>mailto:a@b</D:href></D:owner></D:lockinfo>"#;
        assert_eq!(
            extract_owner_fragment(body).as_deref(),
            Some("<D:href>mailto:a@b</D:href>")
        );
    }
}
