//! Load `.tzip/graphrag/*.parquet` sidecars into an in-memory graph index.
//!
//! Upstream GraphRAG v3.3.x emits six tables (documents, text_units,
//! entities, relationships, communities, community_reports). We care
//! about four navigation paths for hybrid query:
//!
//! 1. `chunk_id → text_unit_id` via `text_units.source` column that
//!    `tzip graphrag ingest` writes into text_units during the rewrite
//!    pass (it's a `tzip://…#…` URI; we strip to the fragment's
//!    chunk_id for the join).
//! 2. `text_unit_id → entities` via `entities.text_unit_ids` (array
//!    of text-unit IDs). Each entity carries the chunks it was
//!    extracted from.
//! 3. `entity_id → entity_id` via `relationships.source`/`target`
//!    (plus `text_unit_ids` for provenance on the edge itself).
//! 4. `entity_id → community_report` via `community_reports.entities`
//!    (list of entity IDs the report summarises).
//!
//! All parquets are optional at load time. If a corpus is too small
//! for communities to form, those tables are absent and we just skip
//! the community-expansion path. Only `text_units` is structural
//! (needed for chunk↔text_unit joins).
//!
//! This loader is DEFENSIVELY TOLERANT of schema variation — real
//! GraphRAG parquets have ~30 columns per table; we only probe for
//! the specific columns we need, with clear errors when a required
//! column is absent on a present table.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use arrow_array::{Array, ListArray, RecordBatch, StringArray};
use bytes::Bytes;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use thiserror::Error;

/// Failure modes loading a graphrag sidecar bundle.
#[derive(Debug, Error)]
pub enum GraphLoadError {
    #[error("read graphrag sidecar `{name}`: {source}")]
    Io {
        name: String,
        #[source]
        source: std::io::Error,
    },
    #[error("parquet open `{name}`: {source}")]
    Parquet {
        name: String,
        #[source]
        source: parquet::errors::ParquetError,
    },
    #[error("arrow decode `{name}`: {source}")]
    Arrow {
        name: String,
        #[source]
        source: arrow_schema::ArrowError,
    },
    #[error("graphrag sidecar `{table}` missing required column `{column}`")]
    MissingColumn {
        table: &'static str,
        column: &'static str,
    },
    #[error("graphrag sidecar `{table}.{column}` has unexpected type")]
    WrongColumnType {
        table: &'static str,
        column: &'static str,
    },
}

/// Minimal entity record for traversal + human-readable output.
#[derive(Debug, Clone)]
pub struct EntityNode {
    /// Stable upstream ID.
    pub id: String,
    /// Human-readable name (often the extracted surface form).
    pub title: String,
    /// Short description (one sentence); `None` if the column was absent.
    pub description: Option<String>,
    /// Text-unit IDs this entity was extracted from. Drives the
    /// text_unit → entity join and entity → chunk reverse lookup.
    pub text_unit_ids: Vec<String>,
}

/// Minimal relationship edge — directed for simplicity (hybrid query
/// treats edges as undirected during ego-net traversal).
#[derive(Debug, Clone)]
pub struct Relationship {
    pub source: String,
    pub target: String,
    /// Short description of the relation; `None` when the column was
    /// missing (e.g. stub parquets).
    pub description: Option<String>,
    /// Text-unit IDs backing this edge. Lets the ranker trace a graph
    /// hit back to chunk citations.
    pub text_unit_ids: Vec<String>,
}

/// Short record from `community_reports` — just enough to render.
#[derive(Debug, Clone)]
pub struct CommunityReport {
    pub id: String,
    pub title: String,
    pub summary: String,
    /// Entity IDs the report summarises. Lets us pick a report for a
    /// given entity hit.
    pub entities: Vec<String>,
}

/// Fully loaded graphrag index — read-only, built once per query session.
#[derive(Debug, Default)]
pub struct GraphIndex {
    /// Entity ID → node.
    pub entities: HashMap<String, EntityNode>,
    /// Lowercase title → entity IDs (fuzzy-match by surface form).
    pub title_index: HashMap<String, Vec<String>>,
    /// Adjacency: entity ID → neighboring entity IDs (undirected, deduped).
    pub adjacency: HashMap<String, Vec<String>>,
    /// Edge table for provenance lookups.
    pub relationships: Vec<Relationship>,
    /// Community reports indexed by ID.
    pub reports: HashMap<String, CommunityReport>,
    /// Entity ID → community reports mentioning that entity.
    pub reports_by_entity: HashMap<String, Vec<String>>,
    /// Text-unit ID → chunk_id (extracted from the `source` URI that
    /// `tzip graphrag ingest` writes into text_units during rewrite).
    pub text_unit_to_chunk: HashMap<String, String>,
    /// Text-unit ID → full `tzip://…` source URI (for returning citations).
    pub text_unit_to_source: HashMap<String, String>,
    /// Entity ID → text_unit_ids (reverse index into text_unit_to_chunk).
    pub entity_text_units: HashMap<String, Vec<String>>,
}

impl GraphIndex {
    /// Load every available sidecar from a directory of raw parquet
    /// bytes. The map key is the table name (e.g. `"entities"`); the
    /// value is the parquet file bytes.
    ///
    /// Missing tables are tolerated except `text_units`, which is
    /// structural (hybrid query needs it to go from chunks → graph).
    pub fn load_bytes_map(
        tables: &HashMap<String, Vec<u8>>,
    ) -> Result<Self, GraphLoadError> {
        let mut idx = GraphIndex::default();

        // text_units is the only hard requirement — without it, chunks
        // can't reach the graph at all. If callers want a pure-graph
        // query mode with no chunk↔graph linking they can still build
        // the entity/relationship maps and query via `entity_match`;
        // but we still need text_units for provenance URIs. So: when
        // text_units is absent, log nothing but leave the join maps
        // empty; everything else degrades to None-source results.
        if let Some(bytes) = tables.get("text_units") {
            idx.load_text_units(bytes.clone())?;
        }

        if let Some(bytes) = tables.get("entities") {
            idx.load_entities(bytes.clone())?;
        }

        if let Some(bytes) = tables.get("relationships") {
            idx.load_relationships(bytes.clone())?;
        }

        if let Some(bytes) = tables.get("community_reports") {
            idx.load_community_reports(bytes.clone())?;
        }

        // Post-processing: build title index + adjacency + reports_by_entity.
        for (id, e) in &idx.entities {
            let key = e.title.to_lowercase();
            idx.title_index.entry(key).or_default().push(id.clone());
            idx.entity_text_units
                .insert(id.clone(), e.text_unit_ids.clone());
        }
        for rel in &idx.relationships {
            idx.adjacency
                .entry(rel.source.clone())
                .or_default()
                .push(rel.target.clone());
            idx.adjacency
                .entry(rel.target.clone())
                .or_default()
                .push(rel.source.clone());
        }
        // Dedupe adjacency lists for deterministic traversal.
        for (_, v) in idx.adjacency.iter_mut() {
            v.sort();
            v.dedup();
        }
        for (rid, r) in &idx.reports {
            for eid in &r.entities {
                idx.reports_by_entity
                    .entry(eid.clone())
                    .or_default()
                    .push(rid.clone());
            }
        }
        for (_, v) in idx.reports_by_entity.iter_mut() {
            v.sort();
            v.dedup();
        }

        Ok(idx)
    }

    /// Convenience: load from a directory where sidecars sit side-by-side
    /// as `<name>.v1.parquet` or `<name>.parquet`.
    pub fn load_from_dir(dir: &Path) -> Result<Self, GraphLoadError> {
        let mut tables = HashMap::new();
        for name in ["documents", "text_units", "entities", "relationships", "communities", "community_reports"] {
            for suffix in [".v1.parquet", ".parquet"] {
                let path = dir.join(format!("{name}{suffix}"));
                if path.exists() {
                    let bytes = std::fs::read(&path).map_err(|e| GraphLoadError::Io {
                        name: format!("{}{}", name, suffix),
                        source: e,
                    })?;
                    tables.insert(name.to_string(), bytes);
                    break;
                }
            }
        }
        Self::load_bytes_map(&tables)
    }

    fn load_text_units(&mut self, bytes: Vec<u8>) -> Result<(), GraphLoadError> {
        let batches = read_batches("text_units", bytes)?;
        for batch in batches {
            let id = col_str(&batch, "text_units", "id")?;
            // `source` is written by `tzip graphrag ingest` rewrite pass;
            // absent on raw upstream text_units (which case hybrid still
            // works, just without chunk↔text_unit joins).
            let source = col_str_opt(&batch, "source");
            for i in 0..batch.num_rows() {
                if id.is_null(i) {
                    continue;
                }
                let tu_id = id.value(i).to_string();
                if let Some(src_col) = &source {
                    if !src_col.is_null(i) {
                        let uri = src_col.value(i).to_string();
                        if let Some(chunk_id) = extract_chunk_id_from_uri(&uri) {
                            self.text_unit_to_chunk.insert(tu_id.clone(), chunk_id);
                        }
                        self.text_unit_to_source.insert(tu_id, uri);
                    }
                }
            }
        }
        Ok(())
    }

    fn load_entities(&mut self, bytes: Vec<u8>) -> Result<(), GraphLoadError> {
        let batches = read_batches("entities", bytes)?;
        for batch in batches {
            let id = col_str(&batch, "entities", "id")?;
            // Real GraphRAG uses `title` for the name; some stubs ship
            // only `id`. Fall back to id as title when missing.
            let title = col_str_opt(&batch, "title");
            let description = col_str_opt(&batch, "description");
            let text_unit_ids = col_list_str_opt(&batch, "text_unit_ids");
            for i in 0..batch.num_rows() {
                if id.is_null(i) {
                    continue;
                }
                let eid = id.value(i).to_string();
                let title_str = match &title {
                    Some(t) if !t.is_null(i) => t.value(i).to_string(),
                    _ => eid.clone(),
                };
                let desc = description
                    .as_ref()
                    .and_then(|d| if d.is_null(i) { None } else { Some(d.value(i).to_string()) });
                let tus = text_unit_ids
                    .as_ref()
                    .map(|l| list_strings_at(l, i))
                    .unwrap_or_default();
                self.entities.insert(
                    eid.clone(),
                    EntityNode {
                        id: eid,
                        title: title_str,
                        description: desc,
                        text_unit_ids: tus,
                    },
                );
            }
        }
        Ok(())
    }

    fn load_relationships(&mut self, bytes: Vec<u8>) -> Result<(), GraphLoadError> {
        let batches = read_batches("relationships", bytes)?;
        for batch in batches {
            let source = col_str_opt(&batch, "source");
            let target = col_str_opt(&batch, "target");
            let description = col_str_opt(&batch, "description");
            let tuids = col_list_str_opt(&batch, "text_unit_ids");
            // Without source+target this table carries nothing we need
            // (stub parquets fall into this bucket). Skip batches that
            // lack both.
            if source.is_none() || target.is_none() {
                continue;
            }
            let src = source.unwrap();
            let tgt = target.unwrap();
            for i in 0..batch.num_rows() {
                if src.is_null(i) || tgt.is_null(i) {
                    continue;
                }
                let desc = description
                    .as_ref()
                    .and_then(|d| if d.is_null(i) { None } else { Some(d.value(i).to_string()) });
                let tus = tuids
                    .as_ref()
                    .map(|l| list_strings_at(l, i))
                    .unwrap_or_default();
                self.relationships.push(Relationship {
                    source: src.value(i).to_string(),
                    target: tgt.value(i).to_string(),
                    description: desc,
                    text_unit_ids: tus,
                });
            }
        }
        Ok(())
    }

    fn load_community_reports(&mut self, bytes: Vec<u8>) -> Result<(), GraphLoadError> {
        let batches = read_batches("community_reports", bytes)?;
        for batch in batches {
            let id = col_str(&batch, "community_reports", "id")?;
            let title = col_str_opt(&batch, "title");
            let summary = col_str_opt(&batch, "summary");
            let entities = col_list_str_opt(&batch, "entities");
            for i in 0..batch.num_rows() {
                if id.is_null(i) {
                    continue;
                }
                let rid = id.value(i).to_string();
                let title_str = match &title {
                    Some(t) if !t.is_null(i) => t.value(i).to_string(),
                    _ => rid.clone(),
                };
                let summary_str = match &summary {
                    Some(s) if !s.is_null(i) => s.value(i).to_string(),
                    _ => String::new(),
                };
                let ents = entities
                    .as_ref()
                    .map(|l| list_strings_at(l, i))
                    .unwrap_or_default();
                self.reports.insert(
                    rid.clone(),
                    CommunityReport {
                        id: rid,
                        title: title_str,
                        summary: summary_str,
                        entities: ents,
                    },
                );
            }
        }
        Ok(())
    }

    /// Match query text against entity titles (substring, lowercase).
    /// Returns entity IDs in deterministic order (lexical on id).
    pub fn entities_matching(&self, query: &str) -> Vec<String> {
        let q = query.to_lowercase();
        let mut hits: HashSet<String> = HashSet::new();
        for (title_lc, ids) in &self.title_index {
            if title_lc.contains(&q) {
                for id in ids {
                    hits.insert(id.clone());
                }
            }
        }
        let mut v: Vec<String> = hits.into_iter().collect();
        v.sort();
        v
    }

    /// Depth-1 ego-net around `seed_entities`: the seeds themselves +
    /// all direct neighbors. Returns deduped lexical-sorted IDs.
    pub fn ego_net(&self, seed_entities: &[String], depth: u32) -> Vec<String> {
        let mut frontier: HashSet<String> = seed_entities.iter().cloned().collect();
        let mut visited = frontier.clone();
        for _ in 0..depth {
            let mut next: HashSet<String> = HashSet::new();
            for e in &frontier {
                if let Some(neighbors) = self.adjacency.get(e) {
                    for n in neighbors {
                        if !visited.contains(n) {
                            next.insert(n.clone());
                        }
                    }
                }
            }
            for n in &next {
                visited.insert(n.clone());
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        let mut v: Vec<String> = visited.into_iter().collect();
        v.sort();
        v
    }

    /// Chunk IDs backing a set of entities (via entity → text_units → chunk).
    /// Returns lexical-sorted deduped.
    pub fn chunks_for_entities(&self, entity_ids: &[String]) -> Vec<String> {
        let mut out: HashSet<String> = HashSet::new();
        for eid in entity_ids {
            if let Some(tus) = self.entity_text_units.get(eid) {
                for tu in tus {
                    if let Some(chunk) = self.text_unit_to_chunk.get(tu) {
                        out.insert(chunk.clone());
                    }
                }
            }
        }
        let mut v: Vec<String> = out.into_iter().collect();
        v.sort();
        v
    }

    /// Community reports touching any of the given entities.
    pub fn reports_for_entities(&self, entity_ids: &[String]) -> Vec<CommunityReport> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for eid in entity_ids {
            if let Some(rids) = self.reports_by_entity.get(eid) {
                for rid in rids {
                    if seen.insert(rid.clone()) {
                        if let Some(r) = self.reports.get(rid) {
                            out.push(r.clone());
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Text-unit IDs backing a given entity (empty when the entity ID
    /// is unknown). Accessor used by the hybrid ranker to go from a
    /// seed entity through text units to candidate chunks without
    /// touching the underlying `entity_text_units` map directly.
    pub fn text_units_for_entity(&self, entity_id: &str) -> &[String] {
        self.entity_text_units
            .get(entity_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Human-readable title for an entity. Used by hybrid ranking to
    /// attach entity names to each graph-matched hit without exposing
    /// the full `entities` map.
    pub fn entity_title(&self, entity_id: &str) -> Option<&str> {
        self.entities.get(entity_id).map(|e| e.title.as_str())
    }

    /// Resolve a text-unit ID to its source URI (`tzip://…`). Returns
    /// `None` when the text-unit isn't in the graph's join map (common
    /// when the upstream GraphRAG text_units didn't carry a `source`
    /// column — e.g. stub parquets).
    pub fn uri_for_text_unit(&self, text_unit_id: &str) -> Option<&str> {
        self.text_unit_to_chunk.get(text_unit_id).map(|s| s.as_str())
    }

    /// Reverse map: chunk_id → text_unit_ids (built from text_unit_to_chunk).
    pub fn chunk_to_text_units(&self) -> HashMap<&str, Vec<&str>> {
        let mut m: HashMap<&str, Vec<&str>> = HashMap::new();
        for (tu, chunk) in &self.text_unit_to_chunk {
            m.entry(chunk.as_str()).or_default().push(tu.as_str());
        }
        for v in m.values_mut() {
            v.sort();
        }
        m
    }
}

/// Load from a single tempdir of unpacked sidecars. Kept as a
/// convenience for CI tests that have already materialised everything.
pub fn load_from_reader<R: Read>(_reader: R) -> Result<GraphIndex, GraphLoadError> {
    // Reserved for a future "sidecars bundled into one archive-within-archive"
    // layout. Today the caller unpacks each sidecar entry and hands bytes
    // to `GraphIndex::load_bytes_map`.
    Ok(GraphIndex::default())
}

// ── helpers ────────────────────────────────────────────────────────────

fn read_batches(name: &'static str, bytes: Vec<u8>) -> Result<Vec<RecordBatch>, GraphLoadError> {
    let builder =
        ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes)).map_err(|e| {
            GraphLoadError::Parquet {
                name: name.to_string(),
                source: e,
            }
        })?;
    let reader = builder.build().map_err(|e| GraphLoadError::Parquet {
        name: name.to_string(),
        source: e,
    })?;
    let mut out = Vec::new();
    for b in reader {
        out.push(b.map_err(|e| GraphLoadError::Arrow {
            name: name.to_string(),
            source: e,
        })?);
    }
    Ok(out)
}

fn col_str<'a>(
    batch: &'a RecordBatch,
    table: &'static str,
    col: &'static str,
) -> Result<&'a StringArray, GraphLoadError> {
    let arr = batch
        .column_by_name(col)
        .ok_or(GraphLoadError::MissingColumn { table, column: col })?;
    arr.as_any()
        .downcast_ref::<StringArray>()
        .ok_or(GraphLoadError::WrongColumnType { table, column: col })
}

fn col_str_opt<'a>(batch: &'a RecordBatch, col: &str) -> Option<&'a StringArray> {
    batch
        .column_by_name(col)
        .and_then(|a| a.as_any().downcast_ref::<StringArray>())
}

fn col_list_str_opt<'a>(batch: &'a RecordBatch, col: &str) -> Option<&'a ListArray> {
    batch
        .column_by_name(col)
        .and_then(|a| a.as_any().downcast_ref::<ListArray>())
}

/// Pull all non-null UTF-8 strings out of a `List<Utf8>` at row `i`.
fn list_strings_at(list: &ListArray, i: usize) -> Vec<String> {
    if list.is_null(i) {
        return Vec::new();
    }
    let vals = list.value(i);
    let Some(s) = vals.as_any().downcast_ref::<StringArray>() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(s.len());
    for j in 0..s.len() {
        if !s.is_null(j) {
            out.push(s.value(j).to_string());
        }
    }
    out
}

/// Extract the `#entry=…&…` chunk_id from a `tzip://…` URI. The
/// chunker's URI carries `bytes=`/`chunk=` ranges; our chunk_id is the
/// SHA-256 of the chunk text, stored in the chunks.jsonl `id` field,
/// NOT in the URI. So this function is not useful — we actually want
/// to match on the full URI.
///
/// Returns the URI verbatim as the "chunk key" for now; the real join
/// in `text_unit_to_chunk` is URI → chunks.jsonl `source` → chunk.id.
/// The rewrite pass in `tzip graphrag ingest` writes the full URI into
/// text_units.source, so our map goes text_unit_id → URI → (resolved
/// to chunk_id later via the chunks.jsonl index).
///
/// Historical note: we previously tried URI → chunk_id directly but
/// the URI doesn't carry chunk_id — it carries byte/line ranges. The
/// join must go through chunks.jsonl.
fn extract_chunk_id_from_uri(uri: &str) -> Option<String> {
    // Return the URI itself; the ranker will resolve URI → chunk_id by
    // consulting the loaded chunks map.
    Some(uri.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::builder::{ListBuilder, StringBuilder};
    use arrow_array::RecordBatch;
    use arrow_schema::{DataType, Field, Schema};
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::WriterProperties;
    use std::io::Cursor;
    use std::sync::Arc;

    fn build_text_units_parquet(rows: &[(&str, &str)]) -> Vec<u8> {
        // Schema: id, source
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("source", DataType::Utf8, true),
        ]));
        let ids = StringArray::from(
            rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        );
        let sources = StringArray::from(
            rows.iter()
                .map(|(_, s)| Some(*s))
                .collect::<Vec<_>>(),
        );
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(ids), Arc::new(sources)],
        )
        .unwrap();
        let mut buf = Vec::new();
        {
            let cur = Cursor::new(&mut buf);
            let mut w = ArrowWriter::try_new(cur, schema, Some(WriterProperties::builder().build()))
                .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
        }
        buf
    }

    fn build_entities_parquet(rows: &[(&str, &str, Vec<&str>)]) -> Vec<u8> {
        // id, title, text_unit_ids (list<utf8>)
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("title", DataType::Utf8, false),
            Field::new(
                "text_unit_ids",
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
                true,
            ),
        ]));
        let ids = StringArray::from(
            rows.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(),
        );
        let titles = StringArray::from(
            rows.iter().map(|(_, t, _)| *t).collect::<Vec<_>>(),
        );
        let mut lb = ListBuilder::new(StringBuilder::new());
        for (_, _, tus) in rows {
            for tu in tus {
                lb.values().append_value(tu);
            }
            lb.append(true);
        }
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(ids), Arc::new(titles), Arc::new(lb.finish())],
        )
        .unwrap();
        let mut buf = Vec::new();
        {
            let cur = Cursor::new(&mut buf);
            let mut w = ArrowWriter::try_new(cur, schema, Some(WriterProperties::builder().build()))
                .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
        }
        buf
    }

    fn build_relationships_parquet(rows: &[(&str, &str)]) -> Vec<u8> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("source", DataType::Utf8, false),
            Field::new("target", DataType::Utf8, false),
        ]));
        let srcs = StringArray::from(
            rows.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        );
        let tgts = StringArray::from(
            rows.iter().map(|(_, t)| *t).collect::<Vec<_>>(),
        );
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(srcs), Arc::new(tgts)],
        )
        .unwrap();
        let mut buf = Vec::new();
        {
            let cur = Cursor::new(&mut buf);
            let mut w = ArrowWriter::try_new(cur, schema, Some(WriterProperties::builder().build()))
                .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
        }
        buf
    }

    fn build_community_reports_parquet(rows: &[(&str, &str, &str, Vec<&str>)]) -> Vec<u8> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("title", DataType::Utf8, false),
            Field::new("summary", DataType::Utf8, false),
            Field::new(
                "entities",
                DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
                true,
            ),
        ]));
        let ids = StringArray::from(
            rows.iter().map(|(id, _, _, _)| *id).collect::<Vec<_>>(),
        );
        let titles = StringArray::from(
            rows.iter().map(|(_, t, _, _)| *t).collect::<Vec<_>>(),
        );
        let summaries = StringArray::from(
            rows.iter().map(|(_, _, s, _)| *s).collect::<Vec<_>>(),
        );
        let mut lb = ListBuilder::new(StringBuilder::new());
        for (_, _, _, ents) in rows {
            for e in ents {
                lb.values().append_value(e);
            }
            lb.append(true);
        }
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(ids),
                Arc::new(titles),
                Arc::new(summaries),
                Arc::new(lb.finish()),
            ],
        )
        .unwrap();
        let mut buf = Vec::new();
        {
            let cur = Cursor::new(&mut buf);
            let mut w = ArrowWriter::try_new(cur, schema, Some(WriterProperties::builder().build()))
                .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
        }
        buf
    }

    #[test]
    fn load_empty_map_yields_empty_index() {
        let tables = HashMap::new();
        let idx = GraphIndex::load_bytes_map(&tables).unwrap();
        assert!(idx.entities.is_empty());
        assert!(idx.relationships.is_empty());
    }

    #[test]
    fn load_full_bundle_builds_adjacency_and_reports() {
        let text_units = build_text_units_parquet(&[
            ("tu1", "tzip://ca:deadbeef#entry=a.txt&chunk=0"),
            ("tu2", "tzip://ca:deadbeef#entry=b.txt&chunk=0"),
        ]);
        let entities = build_entities_parquet(&[
            ("e1", "Alice", vec!["tu1"]),
            ("e2", "Bob", vec!["tu1", "tu2"]),
            ("e3", "Library", vec!["tu1"]),
        ]);
        let relationships = build_relationships_parquet(&[
            ("e1", "e2"), // Alice - Bob
            ("e2", "e3"), // Bob - Library
        ]);
        let reports = build_community_reports_parquet(&[(
            "r1",
            "Social gathering",
            "A quick note on Alice, Bob, and the library.",
            vec!["e1", "e2", "e3"],
        )]);

        let mut tables = HashMap::new();
        tables.insert("text_units".to_string(), text_units);
        tables.insert("entities".to_string(), entities);
        tables.insert("relationships".to_string(), relationships);
        tables.insert("community_reports".to_string(), reports);

        let idx = GraphIndex::load_bytes_map(&tables).unwrap();
        assert_eq!(idx.entities.len(), 3);
        assert_eq!(idx.relationships.len(), 2);
        assert_eq!(idx.reports.len(), 1);
        // Alice ego-net depth 1: Alice + Bob.
        let ego = idx.ego_net(&["e1".to_string()], 1);
        assert!(ego.contains(&"e1".to_string()));
        assert!(ego.contains(&"e2".to_string()));
        assert!(!ego.contains(&"e3".to_string()), "depth-1 shouldn't reach library");
        // Alice ego-net depth 2: Alice + Bob + Library.
        let ego2 = idx.ego_net(&["e1".to_string()], 2);
        assert!(ego2.contains(&"e3".to_string()));
        // Title match.
        let hits = idx.entities_matching("alice");
        assert_eq!(hits, vec!["e1".to_string()]);
        // Chunks for entities — via tu1.
        let chunks = idx.chunks_for_entities(&["e1".to_string()]);
        assert_eq!(
            chunks,
            vec!["tzip://ca:deadbeef#entry=a.txt&chunk=0".to_string()]
        );
        // Report lookup.
        let rs = idx.reports_for_entities(&["e2".to_string()]);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].id, "r1");
    }

    #[test]
    fn entity_match_deterministic_order() {
        let entities = build_entities_parquet(&[
            ("z-id", "alpha", vec![]),
            ("a-id", "alpha", vec![]),
            ("m-id", "alpha", vec![]),
        ]);
        let mut tables = HashMap::new();
        tables.insert("entities".to_string(), entities);
        let idx = GraphIndex::load_bytes_map(&tables).unwrap();
        let hits = idx.entities_matching("alpha");
        assert_eq!(hits, vec!["a-id".to_string(), "m-id".to_string(), "z-id".to_string()]);
    }
}
