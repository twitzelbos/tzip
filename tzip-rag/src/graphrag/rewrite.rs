//! Read emitted parquets + rewrite `text_units` to carry a `source`
//! tzip:// URI column.
//!
//! Join strategy: upstream GraphRAG produces a `documents` table
//! keyed by its own UUID; each `text_units` row has a `document_id`
//! referencing it. We staged one `.txt` per chunk under
//! `input/<chunk_id>.txt`, so upstream's `documents.title` column
//! carries the chunk_id (sans `.txt`). That gives us a two-hop join:
//! `text_units.document_id → documents.id → documents.title → our
//! chunks map[chunk_id] → chunk.source (the tzip:// URI).`
//!
//! The other five tables (documents, entities, relationships,
//! communities, community_reports) pass through byte-for-byte —
//! their provenance rides via `text_unit_ids` on entities /
//! relationships / community_reports, which still resolve through
//! the rewritten text_units table.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use super::GRAPHRAG_ARTIFACT_NAMES;

/// Chunk record sourced from `.tzip/chunks.v1.jsonl` — only the three
/// fields we care about for the join.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRef {
    #[serde(rename = "id")]
    pub chunk_id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub text: String,
}

/// Chunks sidecar header (first JSONL line).
#[derive(Debug, Clone, Deserialize)]
pub struct ChunksHeader {
    #[serde(default)]
    pub archive_ref: Option<String>,
    #[serde(default)]
    pub source_archive_sha256: Option<String>,
}

/// Load a chunks sidecar file: first line = header, remaining lines
/// = chunks. The caller can hand either one back without caring
/// which; we present both.
pub fn load_chunks_manifest(path: &Path) -> Result<(ChunksHeader, Vec<ChunkRef>)> {
    let f = fs::File::open(path)
        .with_context(|| format!("open chunks manifest {}", path.display()))?;
    let reader = std::io::BufReader::new(f);
    use std::io::BufRead;
    let mut lines = reader.lines();
    let header_line = lines
        .next()
        .ok_or_else(|| anyhow!("chunks manifest is empty"))?
        .context("read chunks manifest header")?;
    let header: ChunksHeader =
        serde_json::from_str(&header_line).context("parse chunks manifest header")?;
    let mut chunks = Vec::new();
    for l in lines {
        let l = l.context("read chunks manifest line")?;
        if l.trim().is_empty() {
            continue;
        }
        let c: ChunkRef = serde_json::from_str(&l).context("parse chunk record")?;
        chunks.push(c);
    }
    Ok((header, chunks))
}

/// One rewritten parquet ready to inject.
pub struct RewrittenArtifact {
    /// Table name (e.g. `text_units`) — becomes
    /// `.tzip/graphrag/<name>.v1.parquet` in the archive.
    pub name: String,
    /// Full parquet file contents.
    pub parquet_bytes: Vec<u8>,
}

/// Read every artifact we recognise from `<staging>/output/`, add a
/// `source` column to `text_units`, pass the rest through unchanged.
///
/// Returns the artifacts in `GRAPHRAG_ARTIFACT_NAMES` order. Missing
/// files on disk are tolerated with a warning — upstream sometimes
/// skips tables when a corpus is too small for communities to form —
/// but at minimum `documents` and `text_units` must exist.
pub fn rewrite_artifacts(
    output_dir: &Path,
    chunks: &[ChunkRef],
    _archive_ref: Option<&str>,
) -> Result<Vec<RewrittenArtifact>> {
    if !output_dir.exists() {
        bail!(
            "graphrag output dir {} does not exist — did the pipeline run?",
            output_dir.display()
        );
    }

    // Build `chunk_id -> source` lookup for the join.
    let mut chunkid_to_source: HashMap<String, String> = HashMap::with_capacity(chunks.len());
    for c in chunks {
        chunkid_to_source.insert(c.chunk_id.clone(), c.source.clone());
    }

    let mut out = Vec::with_capacity(GRAPHRAG_ARTIFACT_NAMES.len());

    for name in GRAPHRAG_ARTIFACT_NAMES {
        let path = output_dir.join(format!("{name}.parquet"));
        if !path.exists() {
            // Documents + text_units are structural — bail if absent.
            if *name == "documents" || *name == "text_units" {
                bail!(
                    "graphrag output missing required table {}; \
                     pipeline may have failed silently",
                    path.display()
                );
            }
            // Others are optional (tiny corpora may skip communities etc).
            continue;
        }
        let bytes = fs::read(&path)
            .with_context(|| format!("read graphrag output {}", path.display()))?;

        let rewritten = if *name == "text_units" {
            // text_units: build a document-id → chunk-id lookup from
            // documents.parquet (upstream puts the staging filename
            // minus extension in the `title` column), then
            // document_id → source for each text_unit row.
            let docs_path = output_dir.join("documents.parquet");
            let docs_bytes = fs::read(&docs_path)
                .with_context(|| format!("read documents for join {}", docs_path.display()))?;
            rewrite_text_units(&bytes, &docs_bytes, &chunkid_to_source).with_context(|| {
                format!(
                    "rewrite text_units with tzip:// provenance from {}",
                    path.display()
                )
            })?
        } else {
            bytes
        };

        out.push(RewrittenArtifact {
            name: (*name).to_string(),
            parquet_bytes: rewritten,
        });
    }

    Ok(out)
}

/// Pass-through implementation for text_units rewrite. Reads the
/// documents parquet to join `text_units.document_id → documents.id
/// → documents.title (= chunk_id) → chunks[chunk_id].source`.
///
/// Appends a new `source` string column to the text_units parquet.
/// Returns the rewritten parquet bytes.
fn rewrite_text_units(
    text_units_bytes: &[u8],
    documents_bytes: &[u8],
    chunkid_to_source: &HashMap<String, String>,
) -> Result<Vec<u8>> {
    use arrow_array::{Array, ArrayRef, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use bytes::Bytes;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;
    use std::io::Cursor;
    use std::sync::Arc;

    // 1. Read documents.parquet → build `document_id (string) ->
    //    title (string)` map. Upstream GraphRAG's `documents` table
    //    column names match `DOCUMENTS_FINAL_COLUMNS` in
    //    graphrag/data_model/schemas.py: id, human_readable_id,
    //    title, text, text_unit_ids, creation_date, raw_data.
    let docs_reader =
        ParquetRecordBatchReaderBuilder::try_new(Bytes::copy_from_slice(documents_bytes))
            .context("open documents parquet")?
            .build()
            .context("build documents reader")?;
    let mut doc_id_to_title: HashMap<String, String> = HashMap::new();
    for batch in docs_reader {
        let batch = batch.context("read documents batch")?;
        let id_arr = column_as_string(&batch, "id", "documents")?;
        let title_arr = column_as_string(&batch, "title", "documents")?;
        for i in 0..batch.num_rows() {
            if id_arr.is_null(i) || title_arr.is_null(i) {
                continue;
            }
            // Upstream staged filename was `<chunk_id>.txt`; strip
            // the suffix defensively — some writers normalise, some
            // don't.
            let title = title_arr.value(i).trim_end_matches(".txt").to_string();
            doc_id_to_title.insert(id_arr.value(i).to_string(), title);
        }
    }

    // 2. Read text_units.parquet; for each row, join document_id →
    //    chunk_id → source URI; build a parallel StringArray.
    let tu_builder =
        ParquetRecordBatchReaderBuilder::try_new(Bytes::copy_from_slice(text_units_bytes))
            .context("open text_units parquet")?;
    let orig_schema = tu_builder.schema().clone();
    let reader = tu_builder.build().context("build text_units reader")?;

    let mut rewritten_batches: Vec<RecordBatch> = Vec::new();
    let mut new_schema: Option<Arc<Schema>> = None;

    for batch in reader {
        let batch = batch.context("read text_units batch")?;
        let doc_id_arr = column_as_string(&batch, "document_id", "text_units")?;
        let mut sources: Vec<Option<String>> = Vec::with_capacity(batch.num_rows());
        for i in 0..batch.num_rows() {
            if doc_id_arr.is_null(i) {
                sources.push(None);
                continue;
            }
            let did = doc_id_arr.value(i);
            let title = doc_id_to_title.get(did);
            let source = title.and_then(|t| chunkid_to_source.get(t)).cloned();
            sources.push(source);
        }
        let source_arr: ArrayRef = Arc::new(StringArray::from(sources));

        // Build the new schema once (nullable since not all rows may
        // resolve — e.g. if a document title doesn't match a chunk).
        let schema = new_schema.get_or_insert_with(|| {
            let mut fields: Vec<Field> =
                orig_schema.fields().iter().map(|f| f.as_ref().clone()).collect();
            fields.push(Field::new("source", DataType::Utf8, true));
            Arc::new(Schema::new(fields))
        });

        let mut cols: Vec<ArrayRef> = batch.columns().to_vec();
        cols.push(source_arr);
        let out = RecordBatch::try_new(Arc::clone(schema), cols)
            .context("build rewritten text_units batch")?;
        rewritten_batches.push(out);
    }

    // 3. Serialise back to parquet.
    let schema = new_schema
        .ok_or_else(|| anyhow!("text_units parquet had no batches"))?;
    let mut buf: Vec<u8> = Vec::with_capacity(text_units_bytes.len() + 4096);
    {
        let cursor = Cursor::new(&mut buf);
        let props = WriterProperties::builder().build();
        let mut writer = ArrowWriter::try_new(cursor, Arc::clone(&schema), Some(props))
            .context("new ArrowWriter for text_units")?;
        for b in rewritten_batches {
            writer.write(&b).context("write rewritten batch")?;
        }
        writer.close().context("close ArrowWriter")?;
    }
    Ok(buf)
}

fn column_as_string<'a>(
    batch: &'a arrow_array::RecordBatch,
    name: &str,
    table: &str,
) -> Result<&'a arrow_array::StringArray> {
    let idx = batch
        .schema()
        .index_of(name)
        .map_err(|_| anyhow!("{table} parquet missing column `{name}`"))?;
    batch
        .column(idx)
        .as_any()
        .downcast_ref::<arrow_array::StringArray>()
        .ok_or_else(|| anyhow!("{table}.{name} is not a utf8 string column"))
}

/// Read the chunk_ids that fed a prior `graphrag ingest` run out of
/// its documents parquet. Used by `--incremental` to detect whether
/// the archive's current chunks set has drifted from the one a prior
/// graphrag run covered. The documents parquet's `title` column is
/// the staged filename (`<chunk_id>.txt`); we strip the suffix.
pub fn read_chunk_ids_from_documents_bytes(bytes: &[u8]) -> Result<std::collections::HashSet<String>> {
    use arrow_array::Array;
    use bytes::Bytes;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let reader = ParquetRecordBatchReaderBuilder::try_new(Bytes::copy_from_slice(bytes))
        .context("open documents parquet")?
        .build()
        .context("build documents reader")?;

    let mut out: std::collections::HashSet<String> = std::collections::HashSet::new();
    for batch in reader {
        let batch = batch.context("read documents batch")?;
        let title_arr = column_as_string(&batch, "title", "documents")?;
        for i in 0..batch.num_rows() {
            if title_arr.is_null(i) {
                continue;
            }
            out.insert(title_arr.value(i).trim_end_matches(".txt").to_string());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_chunks_jsonl() -> &'static str {
        "{\"schema\":\"tzip-chunks\",\"version\":\"v1\",\"produced_at\":\"2026-12-20T00:00:00Z\",\
          \"archive_ref\":\"ca:deadbeef\",\
          \"source_archive_sha256\":\"deadbeef\",\
          \"args\":{},\"tzip_version\":\"0.1\"}\n\
         {\"id\":\"aaa\",\"source\":\"tzip://ca:deadbeef#entry=a.txt\",\
          \"entry\":\"a.txt\",\"text\":\"body a\",\"meta\":{\"format\":\"text\"}}\n\
         {\"id\":\"bbb\",\"source\":\"tzip://ca:deadbeef#entry=b.txt\",\
          \"entry\":\"b.txt\",\"text\":\"body b\",\"meta\":{\"format\":\"text\"}}\n"
    }

    #[test]
    fn load_chunks_manifest_parses_header_and_rows() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), sample_chunks_jsonl()).unwrap();
        let (hdr, chunks) = load_chunks_manifest(tmp.path()).unwrap();
        assert_eq!(hdr.archive_ref.as_deref(), Some("ca:deadbeef"));
        assert_eq!(hdr.source_archive_sha256.as_deref(), Some("deadbeef"));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].chunk_id, "aaa");
        assert_eq!(chunks[1].source, "tzip://ca:deadbeef#entry=b.txt");
    }

    #[test]
    fn load_chunks_manifest_rejects_empty() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), "").unwrap();
        let err = load_chunks_manifest(tmp.path()).unwrap_err();
        assert!(format!("{err}").contains("empty"));
    }

    // Round-trip test for text_units rewrite: build documents +
    // text_units parquet by hand, rewrite, read back, assert `source`
    // column is present and correctly joined.
    #[test]
    fn rewrite_text_units_adds_source_via_document_title_join() {
        use arrow_array::{Array, Int32Array, StringArray};
        use arrow_schema::{DataType, Field, Schema};
        use parquet::arrow::ArrowWriter;
        use parquet::file::properties::WriterProperties;
        use std::io::Cursor;
        use std::sync::Arc;

        // documents(id, title)
        let docs_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("title", DataType::Utf8, false),
        ]));
        let docs_batch = arrow_array::RecordBatch::try_new(
            Arc::clone(&docs_schema),
            vec![
                Arc::new(StringArray::from(vec!["doc1", "doc2"])),
                Arc::new(StringArray::from(vec!["aaa", "bbb.txt"])),
            ],
        )
        .unwrap();
        let mut docs_buf = Vec::new();
        {
            let cur = Cursor::new(&mut docs_buf);
            let props = WriterProperties::builder().build();
            let mut w = ArrowWriter::try_new(cur, Arc::clone(&docs_schema), Some(props)).unwrap();
            w.write(&docs_batch).unwrap();
            w.close().unwrap();
        }

        // text_units(id, document_id, n_tokens)
        let tu_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("document_id", DataType::Utf8, false),
            Field::new("n_tokens", DataType::Int32, false),
        ]));
        let tu_batch = arrow_array::RecordBatch::try_new(
            Arc::clone(&tu_schema),
            vec![
                Arc::new(StringArray::from(vec!["tu1", "tu2", "tu3"])),
                Arc::new(StringArray::from(vec!["doc1", "doc2", "doc1"])),
                Arc::new(Int32Array::from(vec![10, 20, 15])),
            ],
        )
        .unwrap();
        let mut tu_buf = Vec::new();
        {
            let cur = Cursor::new(&mut tu_buf);
            let props = WriterProperties::builder().build();
            let mut w = ArrowWriter::try_new(cur, Arc::clone(&tu_schema), Some(props)).unwrap();
            w.write(&tu_batch).unwrap();
            w.close().unwrap();
        }

        let chunks: HashMap<String, String> = [
            (
                "aaa".to_string(),
                "tzip://ca:deadbeef#entry=a.txt".to_string(),
            ),
            (
                "bbb".to_string(),
                "tzip://ca:deadbeef#entry=b.txt".to_string(),
            ),
        ]
        .into_iter()
        .collect();

        let rewritten = rewrite_text_units(&tu_buf, &docs_buf, &chunks).unwrap();

        // Read it back.
        use bytes::Bytes;
        use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
        let rd =
            ParquetRecordBatchReaderBuilder::try_new(Bytes::copy_from_slice(&rewritten))
                .unwrap()
                .build()
                .unwrap();
        let mut rows: Vec<(String, String, i32, Option<String>)> = Vec::new();
        for b in rd {
            let b = b.unwrap();
            let id = b
                .column_by_name("id")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let did = b
                .column_by_name("document_id")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            let nt = b
                .column_by_name("n_tokens")
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap();
            let src = b
                .column_by_name("source")
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            for i in 0..b.num_rows() {
                rows.push((
                    id.value(i).to_string(),
                    did.value(i).to_string(),
                    nt.value(i),
                    if src.is_null(i) {
                        None
                    } else {
                        Some(src.value(i).to_string())
                    },
                ));
            }
        }

        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0].3.as_deref(),
            Some("tzip://ca:deadbeef#entry=a.txt"),
            "tu1 -> doc1 -> title aaa -> source"
        );
        assert_eq!(
            rows[1].3.as_deref(),
            Some("tzip://ca:deadbeef#entry=b.txt"),
            "tu2 -> doc2 -> title bbb.txt strips .txt -> bbb -> source"
        );
        // Original columns preserved.
        assert_eq!(rows[0].0, "tu1");
        assert_eq!(rows[0].2, 10);
    }
}
