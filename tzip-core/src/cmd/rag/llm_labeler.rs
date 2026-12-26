//! Tiny OpenAI-compatible chat-completions client used by
//! `tzip cluster --label-via llm` to auto-title each cluster.
//!
//! Blocking `ureq` with rustls, no tokio. Prompts the model to emit a
//! strict JSON object `{"title": "...", "summary": "..."}` so we can
//! parse without handling freeform prose.

#![cfg(feature = "rag")]

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::time::Duration;

/// Thin wrapper around a POST `/chat/completions` call.
pub struct LlmLabeler {
    url: String,
    model: String,
    bearer: Option<String>,
    timeout: Duration,
}

impl LlmLabeler {
    pub fn new(url: &str, model: &str, bearer: Option<String>, timeout_secs: u64) -> Self {
        let base = url.trim_end_matches('/');
        let full_url = if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        };
        Self {
            url: full_url,
            model: model.to_string(),
            bearer,
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    /// Label a cluster. `exemplars` are the top-N closest chunk texts
    /// to the cluster's centroid; caller decides N. Returns
    /// `(title, summary)`.
    pub fn label(&self, exemplars: &[&str]) -> Result<(String, String)> {
        if exemplars.is_empty() {
            bail!("llm labeler: no exemplars provided");
        }

        // Truncate each exemplar to keep the prompt bounded — a
        // kilochunk run would otherwise blow through context.
        let exemplar_text: Vec<String> = exemplars
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let trimmed = truncate(t, 800);
                format!("Exemplar {}:\n{trimmed}\n", i + 1)
            })
            .collect();
        let joined = exemplar_text.join("\n---\n");

        let system = "You are labeling clusters of document chunks for a research \
                      indexing tool. Reply ONLY with a JSON object of the form \
                      {\"title\": \"...\", \"summary\": \"...\"}. The title is a \
                      short noun phrase (<= 8 words). The summary is one sentence \
                      (<= 40 words) describing what the cluster is about.";
        let user = format!(
            "Here are {} exemplar chunks from the cluster. \
             Produce the JSON label.\n\n{joined}",
            exemplars.len()
        );

        let body = ureq::json!({
            "model": self.model,
            "temperature": 0.1,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
            "response_format": {"type": "json_object"},
        });

        let agent = ureq::AgentBuilder::new().timeout(self.timeout).build();
        let mut req = agent.post(&self.url).set("content-type", "application/json");
        if let Some(bearer) = &self.bearer {
            req = req.set("authorization", &format!("Bearer {bearer}"));
        }
        let resp = req
            .send_json(body)
            .map_err(|e| anyhow::anyhow!("LLM POST failed: {e}"))?;
        let parsed: ChatResponse = resp
            .into_json()
            .context("parse LLM response as chat-completion JSON")?;

        let content = parsed
            .choices
            .first()
            .map(|c| c.message.content.as_str())
            .unwrap_or_default();
        if content.is_empty() {
            bail!("LLM returned empty content");
        }

        let label: LabelObject = serde_json::from_str(content).with_context(|| {
            format!("parse LLM content as {{title, summary}} object: {content}")
        })?;
        Ok((label.title, label.summary))
    }
}

fn truncate(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    // Cut at a char boundary to avoid breaking UTF-8.
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ChatMessage,
}

#[derive(Deserialize)]
struct ChatMessage {
    content: String,
}

#[derive(Deserialize)]
struct LabelObject {
    title: String,
    summary: String,
}
