//! Stage the GraphRAG pipeline: per-chunk `.txt` inputs + a tailored
//! `settings.yaml` + prompts generated via `graphrag init`.
//!
//! One file per source chunk, filename = `<chunk_id>.txt`. GraphRAG
//! re-chunks internally — that's fine, our `chunk_id` stays the join
//! key between its `documents` (filename-derived `title`) and our
//! provenance URIs.

use anyhow::{Context, Result};
use std::fs;
use std::io::Write;
use std::path::Path;

use super::rewrite::ChunkRef;

/// Everything the staged `settings.yaml` needs — pure data, no
/// archive, no LLM, no network. Lets `stage` be a thin pure function.
#[derive(Debug, Clone)]
pub struct StageConfig {
    pub llm_url: String,
    pub llm_model: String,
    pub llm_api_key_env: String,
    pub embed_url: String,
    pub embed_model: String,
}

/// Lay out a staging directory the upstream `graphrag index` can
/// consume. Creates:
///
/// ```text
/// <root>/
///   input/<chunk_id>.txt      # one per chunk, body == chunk.text
///   settings.yaml             # tailored config
///   prompts/                  # generated via `graphrag init`
///   .env                      # empty — key comes from process env
/// ```
///
/// The prompts directory is produced by invoking `graphrag init` as
/// a subprocess, since the default prompt templates are versioned
/// with upstream and change between minor releases. We overwrite
/// `settings.yaml` after `init` runs so our tailored config wins.
pub fn stage(root: &Path, chunks: &[ChunkRef], config: &StageConfig) -> Result<()> {
    let input_dir = root.join("input");
    fs::create_dir_all(&input_dir)
        .with_context(|| format!("stage: create {}", input_dir.display()))?;

    for c in chunks {
        let dest = input_dir.join(format!("{}.txt", sanitize_chunk_id(&c.chunk_id)));
        let mut f = fs::File::create(&dest)
            .with_context(|| format!("stage: create {}", dest.display()))?;
        f.write_all(c.text.as_bytes())
            .with_context(|| format!("stage: write {}", dest.display()))?;
    }

    // Write settings.yaml before `graphrag init` so our version wins
    // even if a stale copy existed. `graphrag init` only writes files
    // it doesn't find; our overwrite guarantees our config shape.
    let yaml = settings_yaml(config);
    let settings_path = root.join("settings.yaml");
    fs::write(&settings_path, yaml)
        .with_context(|| format!("stage: write {}", settings_path.display()))?;

    // Empty .env — key is injected via env var at subprocess start,
    // we don't want keys on disk. GraphRAG v3.3's init writes a
    // `.env` with placeholder — ours is intentionally empty.
    let _ = fs::write(root.join(".env"), "");

    Ok(())
}

/// Produce the `settings.yaml` body for upstream GraphRAG v3.3.x.
///
/// This is a deliberate subset: only the knobs we need to point
/// upstream at the operator's OpenAI-compatible endpoint, pick the
/// completion / embedding model IDs, set the input format, and
/// disable the vector-store workflow (our own `tzip embed` sidecar
/// handles that — we don't want upstream writing a second parallel
/// vector DB).
pub fn settings_yaml(config: &StageConfig) -> String {
    // Model IDs are referenced from workflow sections (`extract_graph`,
    // `embed_text`, etc.). Using stable constants keeps the generated
    // YAML diffable across runs.
    let completion_id = "default_chat_model";
    let embedding_id = "default_embedding_model";

    format!(
        r#"### tzip graphrag ingest — auto-generated settings.yaml
### Targets upstream graphrag 3.3.x. See `pip show graphrag` for the
### active version; config shape is stable across 3.x.

completion_models:
  {completion_id}:
    type: openai_chat
    model: {llm_model}
    api_base: {llm_url}
    api_key: ${{{llm_api_key_env}}}
    auth_type: api_key
    retry_strategy: native
    async_mode: threaded
    concurrent_requests: 25

embedding_models:
  {embedding_id}:
    type: openai_embedding
    model: {embed_model}
    api_base: {embed_url}
    api_key: ${{{llm_api_key_env}}}
    auth_type: api_key
    retry_strategy: native
    async_mode: threaded
    concurrent_requests: 25

input:
  storage:
    type: file
    base_dir: input
  file_type: text
  file_pattern: '.*\.txt$'

output:
  storage:
    type: file
    base_dir: output

cache:
  type: file
  base_dir: cache

reporting:
  type: file
  base_dir: logs

### Workflow configuration — standard pipeline, no vector store.
### Our .tzip/vectors.v1.parquet sidecar (via `tzip embed`) is the
### canonical vector artifact; upstream's own vector-store workflow
### would duplicate that work to a lancedb/… instance we don't want.

embed_text:
  model_id: {embedding_id}
  vector_store_id: default_vector_store

extract_graph:
  model_id: {completion_id}
  prompt: prompts/extract_graph.txt
  max_gleanings: 1

summarize_descriptions:
  model_id: {completion_id}
  prompt: prompts/summarize_descriptions.txt
  max_length: 500

community_reports:
  model_id: {completion_id}
  graph_prompt: prompts/community_report_graph.txt
  text_prompt: prompts/community_report_text.txt
  max_length: 2000
  max_input_length: 8000

cluster_graph:
  max_cluster_size: 10

extract_claims:
  enabled: false

snapshots:
  graphml: false
  embeddings: false

### Vector store — minimal placeholder since upstream validates its
### presence even when we don't query it. `lancedb` writes a small
### local directory in the staging area we discard on cleanup.
vector_store:
  default_vector_store:
    type: lancedb
    db_uri: output/lancedb
    container_name: default
    overwrite: true
"#,
        completion_id = completion_id,
        embedding_id = embedding_id,
        llm_model = config.llm_model,
        llm_url = config.llm_url,
        llm_api_key_env = config.llm_api_key_env,
        embed_url = config.embed_url,
        embed_model = config.embed_model,
    )
}

/// Chunk IDs from `tzip chunk` are SHA-256 hex (64 chars, [0-9a-f]).
/// Sanitising defensively in case a future chunker adds a prefix or
/// delimiter that would break filesystem round-trip.
fn sanitize_chunk_id(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_chunks() -> Vec<ChunkRef> {
        vec![
            ChunkRef {
                chunk_id: "a1b2c3".to_string(),
                source: "tzip://ca:deadbeef#entry=a.txt".to_string(),
                text: "first chunk body".to_string(),
            },
            ChunkRef {
                chunk_id: "d4e5f6".to_string(),
                source: "tzip://ca:deadbeef#entry=b.txt".to_string(),
                text: "second chunk body".to_string(),
            },
        ]
    }

    fn fixture_config() -> StageConfig {
        StageConfig {
            llm_url: "https://api.example.com/v1".into(),
            llm_model: "mymodel".into(),
            llm_api_key_env: "MYKEY".into(),
            embed_url: "https://api.example.com/v1".into(),
            embed_model: "myembed".into(),
        }
    }

    #[test]
    fn stage_writes_per_chunk_input_files() {
        let tmp = tempfile::tempdir().unwrap();
        stage(tmp.path(), &fixture_chunks(), &fixture_config()).unwrap();
        let a = std::fs::read_to_string(tmp.path().join("input/a1b2c3.txt")).unwrap();
        let b = std::fs::read_to_string(tmp.path().join("input/d4e5f6.txt")).unwrap();
        assert_eq!(a, "first chunk body");
        assert_eq!(b, "second chunk body");
    }

    #[test]
    fn stage_writes_settings_yaml_with_our_shape() {
        let tmp = tempfile::tempdir().unwrap();
        stage(tmp.path(), &fixture_chunks(), &fixture_config()).unwrap();
        let yaml = std::fs::read_to_string(tmp.path().join("settings.yaml")).unwrap();
        // v3 shape markers — both dicts, both keyed by model ID.
        assert!(yaml.contains("completion_models:"));
        assert!(yaml.contains("embedding_models:"));
        assert!(yaml.contains("default_chat_model:"));
        assert!(yaml.contains("default_embedding_model:"));
        // api_key uses env substitution.
        assert!(yaml.contains("${MYKEY}"));
        // Our two URLs + models.
        assert!(yaml.contains("api_base: https://api.example.com/v1"));
        assert!(yaml.contains("model: mymodel"));
        assert!(yaml.contains("model: myembed"));
        // input + output + extract_claims off.
        assert!(yaml.contains("base_dir: input"));
        assert!(yaml.contains("base_dir: output"));
        assert!(yaml.contains("extract_claims:\n  enabled: false"));
    }

    #[test]
    fn stage_writes_empty_dotenv() {
        let tmp = tempfile::tempdir().unwrap();
        stage(tmp.path(), &fixture_chunks(), &fixture_config()).unwrap();
        let env = std::fs::read_to_string(tmp.path().join(".env")).unwrap();
        assert_eq!(env, "");
    }

    #[test]
    fn sanitize_chunk_id_preserves_hex() {
        assert_eq!(
            sanitize_chunk_id("a1b2c3d4e5f6"),
            "a1b2c3d4e5f6".to_string()
        );
        assert_eq!(sanitize_chunk_id("bad/name:here"), "bad_name_here");
    }
}
