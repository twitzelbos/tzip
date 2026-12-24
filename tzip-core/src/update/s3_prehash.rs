//! #287: Parallel SHA-256 pre-hash pass for
//! `tzip u <s3-or-http>://... --content-addressed`.
//!
//! Factored out of `update/s3.rs` so the pre-hash loop stays
//! cycle-free (s3.rs owns `RemoteBackend`; this module takes
//! pre-opened `ReadSeek` handles and never looks back at
//! `update_s3`). Each worker owns its own source → independent
//! HTTP connection → Range GETs pipeline instead of serializing
//! on round-trip latency.
//!
//! On a 10 GB / 3500-entry PDF corpus the serial version
//! (PR #285) took ~45 min; 16-worker parallel drops that to the
//! single-digit-minute range because RTT no longer bounds progress.

use anyhow::{Context, Result};
use crossbeam_channel::{bounded, unbounded};
use sha2::{Digest as _, Sha256};
use std::io::{SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use crate::sources::ReadSeek;
use crate::zipformat::{ReadEntry, SIG_LFH};

/// Fan out SHA-256 hashing across `worker_sources.len()` worker
/// threads. Each worker owns one source handle; the pool of
/// handles doubles as the degree-of-parallelism knob. Caller opens
/// those handles (one `backend.open_source_with_len(len)` per
/// worker) — this module never touches `RemoteBackend` so it can't
/// close an import cycle with the dispatch in s3.rs.
///
/// Semantics match the old serial pass:
/// - entries with `sha256_digest` already populated are skipped
/// - AE-2 encrypted entries with no password are skipped
///   (digest stays `None` → dedup keeps those bodies as-is)
/// - result written back into `existing[idx].sha256_digest`; a
///   freshly-probed `lfh_total_size` is also saved so the dedup
///   planner doesn't repeat the 30-byte LFH probe
///
/// Progress: `  hashed N/total` every 500 entries via a shared
/// atomic. Ordering isn't guaranteed (workers finish in whichever
/// order Range GETs return) but counter crossings still land at
/// exact multiples of 500.
pub(crate) fn parallel_prehash_sha256(
    existing: &mut [ReadEntry],
    worker_sources: Vec<Box<dyn ReadSeek>>,
    password: Option<&str>,
    quiet: bool,
    archive_url: &str,
) -> Result<()> {
    anyhow::ensure!(
        !worker_sources.is_empty(),
        "parallel_prehash_sha256 needs at least one worker source",
    );

    let mut jobs: Vec<(usize, ReadEntry)> = Vec::new();
    for (i, re) in existing.iter().enumerate() {
        if re.sha256_digest.is_some() {
            continue;
        }
        if re.encrypted && password.is_none() {
            continue;
        }
        jobs.push((i, re.clone()));
    }
    let missing_count = jobs.len();
    if missing_count == 0 {
        return Ok(());
    }
    let n_workers = worker_sources.len().min(missing_count);
    if !quiet {
        eprintln!(
            "tzip u --content-addressed: hashing {} entries from {} \
             (no --write-sha256 digest in CDR) with {} parallel readers …",
            missing_count, archive_url, n_workers,
        );
    }

    let (job_tx, job_rx) = bounded::<(usize, ReadEntry)>(n_workers * 2);
    let (result_tx, result_rx) =
        unbounded::<Result<(usize, [u8; 32], u32)>>();
    let hashed = Arc::new(AtomicUsize::new(0));
    let password_owned: Option<String> = password.map(|s| s.to_string());

    let mut handles = Vec::with_capacity(n_workers);
    for mut source in worker_sources.into_iter().take(n_workers) {
        let job_rx = job_rx.clone();
        let result_tx = result_tx.clone();
        let hashed = Arc::clone(&hashed);
        let password_w = password_owned.clone();
        handles.push(thread::spawn(move || {
            while let Ok((idx, mut re)) = job_rx.recv() {
                let name_for_err = re.name.clone();
                let out =
                    hash_one_entry(&mut *source, &mut re, password_w.as_deref())
                        .map(|digest| (idx, digest, re.lfh_total_size))
                        .map_err(|e| {
                            e.context(format!(
                                "stream-hash entry {:?}",
                                name_for_err
                            ))
                        });
                if result_tx.send(out).is_err() {
                    break;
                }
                let n = hashed.fetch_add(1, Ordering::Relaxed) + 1;
                if !quiet && n.is_multiple_of(500) {
                    eprintln!("  hashed {}/{}", n, missing_count);
                }
            }
        }));
    }
    drop(job_rx);
    drop(result_tx);

    let feeder = thread::spawn(move || {
        for job in jobs {
            if job_tx.send(job).is_err() {
                break;
            }
        }
    });

    // Drain results, writing hashes back into `existing`. Keep
    // draining past the first error so workers can unblock and
    // join cleanly — the error we surface is the first one seen.
    let mut collect_err: Option<anyhow::Error> = None;
    while let Ok(res) = result_rx.recv() {
        match res {
            Ok((idx, digest, lfh_total)) => {
                existing[idx].sha256_digest = Some(digest);
                if existing[idx].lfh_total_size == 0 {
                    existing[idx].lfh_total_size = lfh_total;
                }
            }
            Err(e) => {
                if collect_err.is_none() {
                    collect_err = Some(e);
                }
            }
        }
    }

    feeder.join().expect("prehash feeder panic");
    for h in handles {
        h.join().expect("prehash worker panic");
    }

    if let Some(e) = collect_err {
        return Err(e).context(format!(
            "parallel pre-hash pass failed for {}",
            archive_url
        ));
    }
    Ok(())
}

fn hash_one_entry(
    source: &mut dyn ReadSeek,
    re: &mut ReadEntry,
    password: Option<&str>,
) -> Result<[u8; 32]> {
    struct Sha256Sink(Sha256);
    impl Write for Sha256Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    if re.lfh_total_size == 0 {
        source.seek(SeekFrom::Start(re.lfh_offset))?;
        source.hint_bounded_read(30);
        let mut hdr = [0u8; 30];
        source.read_exact(&mut hdr).context("probe LFH header")?;
        let sig = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        if sig != SIG_LFH {
            anyhow::bail!(
                "bad LFH signature at offset {}: {:#x}",
                re.lfh_offset,
                sig,
            );
        }
        let name_len = u16::from_le_bytes([hdr[26], hdr[27]]) as u32;
        let extra_len = u16::from_le_bytes([hdr[28], hdr[29]]) as u32;
        re.lfh_total_size = 30 + name_len + extra_len;
    }
    let mut sink = Sha256Sink(Sha256::new());
    crate::zipreader::stream_entry_source_to(source, re, password, &mut sink)?;
    let digest = sink.0.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&digest);
    Ok(arr)
}
