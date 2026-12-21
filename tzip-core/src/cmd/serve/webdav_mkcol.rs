//! `MKCOL` with real ZIP directory-marker entries. Follow-up to
//! #170's no-op implementation.
//!
//! The WebDAV convention is that MKCOL creates a collection that
//! persists even when empty — Finder / davfs2 expect the folder
//! to show up in a subsequent PROPFIND with no file inside it.
//! ZIP represents an empty directory by a zero-body entry whose
//! name ends with `/` and whose external_attr flags it as a
//! directory. This module writes exactly that.
//!
//! Implementation: direct archive rewrite via
//! [`ZipWriter::carry_existing_entry`] for every existing entry,
//! plus one [`ZipWriter::write_entry`] for the new marker.
//! Atomic rename seals it.
//!
//! For small-to-medium archives the cost is comparable to a full
//! `tzip u`; big-archive callers will want Phase 5c's resumable
//! marker injection (out of scope here).

use anyhow::{anyhow, Context, Result};
use std::fs::File;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::dos_time::unix_to_dos;
use crate::zipreader::Archive;
use crate::zipwriter::{EncodedEntry, ZipWriter};

use super::helpers::entry_exists;
use super::{Reply, ServeState};

impl ServeState {
    /// Inject a zero-body ZIP directory marker entry named
    /// `<dir>/` into the current archive and atomic-rename.
    /// Called by `webdav_mkcol` to persist empty directories.
    ///
    /// Returns:
    /// - 201 Created + new archive ETag on success.
    /// - 405 if the directory already exists (WebDAV's
    ///   "collection already exists" response).
    /// - 500 on rewrite failure (archive untouched; staging
    ///   tempfile auto-cleaned by `NamedTempFile`).
    pub(super) fn webdav_mkcol_write_marker(&self, name: &str) -> Result<Reply> {
        let marker_name = if name.ends_with('/') {
            name.to_string()
        } else {
            format!("{}/", name)
        };

        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());

        if entry_exists(&self.path, &marker_name)? {
            return Ok(Reply::text(
                405,
                &format!("MKCOL: {:?} already exists\n", marker_name),
            )
            .header("Allow", "OPTIONS, GET, HEAD, PROPFIND, DELETE"));
        }

        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("archive has no parent dir"))?;
        let mut staging = tempfile::NamedTempFile::new_in(parent).with_context(|| {
            format!("stage mkcol marker rewrite in {}", parent.display())
        })?;

        // Open the current archive fresh — we need a plain fd we
        // own for carry_existing_entry's seeks. Can't reuse the
        // snapshot's archive because that's behind a Mutex and
        // would deadlock-adjacent.
        let mut src_file = File::open(&self.path)
            .with_context(|| format!("open {}", self.path.display()))?;
        let parse_src = File::open(&self.path)
            .with_context(|| format!("re-open {} for CDR parse", self.path.display()))?;
        let mut arch = Archive::open_source(Box::new(parse_src))
            .with_context(|| format!("parse CDR of {}", self.path.display()))?;

        {
            let mut writer = ZipWriter::new(staging.as_file_mut());
            for i in 0..arch.len() {
                arch.lfh_total_size_of(i)?;
                let re = arch.entry(i).clone();
                writer.carry_existing_entry(&mut src_file, &re).with_context(|| {
                    format!("carry existing entry {:?}", re.name)
                })?;
            }

            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let mtime = unix_to_dos(now_unix);
            // High 16 bits of external_attr carry the Unix mode; low
            // 16 carry DOS attrs. 0x10 is the DOS "directory" bit.
            let external_attr = ((0o040755u32) << 16) | 0x10;

            writer.write_entry(EncodedEntry {
                index: 0,
                name: marker_name.clone(),
                body: Vec::new(),
                uncompressed_size: 0,
                crc32: 0,
                method_on_wire: 0,
                inner_method: 0,
                encrypted: false,
                gp_bit1: false,
                version_needed: 20,
                mtime,
                external_attr,
                md5_digest: None,
                sha256_digest: None,
                index_terms: None,
                facet_body: None,
                pdf_pages: None,
                pq_wrap: None,
            }).with_context(|| format!("write dir marker {:?}", marker_name))?;

            writer.finish().context("finish mkcol rewrite")?;
        }

        // Archive's reader keeps `parse_src` alive; drop before
        // the rename so Windows-ish POSIX-emulating filesystems
        // don't balk.
        drop(arch);

        staging
            .as_file_mut()
            .sync_all()
            .context("fsync mkcol rewrite")?;
        staging
            .persist(&self.path)
            .map_err(|e| e.error)
            .with_context(|| format!("atomic rename over {}", self.path.display()))?;

        *self.snapshot.lock().unwrap() = None;
        let (_, new_id) = self.open_current()?;
        let new_etag = new_id.etag();
        Ok(Reply::text(201, &format!("created {:?}\n", marker_name))
            .header("ETag", &new_etag))
    }
}

