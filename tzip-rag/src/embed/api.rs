//! OpenAI-compatible HTTP embedder.
//!
//! Speaks the `/v1/embeddings` POST shape:
//!
//! ```json
//! { "model": "...", "input": ["chunk-1", "chunk-2"] }
//! ```
//!
//! and expects:
//!
//! ```json
//! { "data": [ { "embedding": [0.1, 0.2, ...] }, ... ] }
//! ```
//!
//! Works against OpenAI, Together, DeepInfra, Ollama (`/api/embed`
//! has a different shape — we don't speak Ollama-native, only its
//! `/v1/embeddings` compat endpoint), LM Studio, vLLM, or anything
//! else fluent in the shape. Blocking (`ureq`), rustls TLS.
//!
//! The embedder is constructed once with endpoint + model + optional
//! bearer token; `embed_batch` POSTs one batch per call. Batching is
//! the operator's choice via `--batch-size` on `tzip embed`.
//!
//! Model-produced dim is validated against [`EMBEDDING_DIM`] on the
//! first batch. If the API returns a different dim the error names
//! the actual dim so the operator can switch models.

use serde::{Deserialize, Serialize};

use super::{EmbedError, EmbedResult, Embedder, EMBEDDING_DIM};

/// OpenAI-compatible blocking embedder.
#[derive(Debug, Clone)]
pub struct ApiEmbedder {
    endpoint: String,
    model: String,
    bearer: Option<String>,
    timeout_secs: u64,
}

impl ApiEmbedder {
    /// Default per-request timeout. Tune via [`Self::with_timeout`].
    pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

    /// Construct a new embedder.
    ///
    /// `endpoint` is the full URL to POST to — typically something
    /// ending in `/v1/embeddings`. We do NOT append `/embeddings`
    /// ourselves so operators can point at non-standard paths.
    ///
    /// `model` is the API-side model identifier (e.g.
    /// `text-embedding-3-small`). Carried through to every request
    /// and stored on every returned [`super::Embedding`].
    pub fn new(
        endpoint: impl Into<String>,
        model: impl Into<String>,
        bearer: Option<String>,
    ) -> EmbedResult<Self> {
        let endpoint = endpoint.into();
        let model = model.into();
        if endpoint.is_empty() {
            return Err(EmbedError::Config("empty endpoint URL".into()));
        }
        if model.is_empty() {
            return Err(EmbedError::Config("empty model name".into()));
        }
        Ok(Self {
            endpoint,
            model,
            bearer,
            timeout_secs: Self::DEFAULT_TIMEOUT_SECS,
        })
    }

    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = secs;
        self
    }
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedResponseItem>,
}

#[derive(Deserialize)]
struct EmbedResponseItem {
    embedding: Vec<f32>,
}

impl Embedder for ApiEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    fn embed_batch(&self, texts: &[&str]) -> EmbedResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(self.timeout_secs))
            .build();

        let body = EmbedRequest {
            model: &self.model,
            input: texts,
        };

        let mut req = agent.post(&self.endpoint);
        if let Some(bearer) = &self.bearer {
            req = req.set("Authorization", &format!("Bearer {bearer}"));
        }
        req = req.set("Content-Type", "application/json");

        let resp = req
            .send_json(ureq::json!(body))
            .map_err(|e| EmbedError::Transport(format!("POST {}: {e}", self.endpoint)))?;

        let parsed: EmbedResponse = resp
            .into_json()
            .map_err(|e| EmbedError::Transport(format!("parse response: {e}")))?;

        if parsed.data.len() != texts.len() {
            return Err(EmbedError::BatchMismatch {
                got: parsed.data.len(),
                expected: texts.len(),
            });
        }

        let mut out = Vec::with_capacity(parsed.data.len());
        for item in parsed.data {
            if item.embedding.len() != EMBEDDING_DIM {
                return Err(EmbedError::WrongDim {
                    got: item.embedding.len(),
                });
            }
            out.push(item.embedding);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_endpoint_rejected() {
        let e = ApiEmbedder::new("", "any-model", None);
        assert!(matches!(e, Err(EmbedError::Config(_))));
    }

    #[test]
    fn empty_model_rejected() {
        let e = ApiEmbedder::new("https://example.com/v1/embeddings", "", None);
        assert!(matches!(e, Err(EmbedError::Config(_))));
    }

    #[test]
    fn empty_batch_short_circuits() {
        // Doesn't need a mock server because empty input returns early.
        let e = ApiEmbedder::new("http://127.0.0.1:1/v1/embeddings", "m", None).unwrap();
        let out = e.embed_batch(&[]).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn model_name_round_trips() {
        let e = ApiEmbedder::new("http://x/v1/embeddings", "my-model-name", None).unwrap();
        assert_eq!(e.model(), "my-model-name");
    }
}
