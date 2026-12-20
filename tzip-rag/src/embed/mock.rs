//! BLAKE3-seeded deterministic mock embedder.
//!
//! Every chunk's text hashes with BLAKE3; the 32-byte digest seeds a
//! chacha-free linear congruential generator that fills a 384-dim f32
//! vector in [-1, 1], which gets L2-normalised. Same text in → same
//! vector out, forever, across platforms. Different text in → vectors
//! whose cosine similarity is uncorrelated with the texts' meaning —
//! this is a mock, it's not pretending to be smart.
//!
//! Zero network, zero model weights, zero per-chunk cost beyond the
//! hash. Every integration test rides on this; developers can also
//! use it as a stand-in when they're waiting on API quota or model
//! downloads.

use blake3::Hasher;

use super::{EmbedResult, Embedder, EMBEDDING_DIM};

/// Deterministic mock embedder. See module docs.
#[derive(Debug, Default, Clone, Copy)]
pub struct MockEmbedder;

impl MockEmbedder {
    pub const MODEL_NAME: &'static str = "mock-blake3-384";

    pub fn new() -> Self {
        Self
    }
}

impl Embedder for MockEmbedder {
    fn model(&self) -> &str {
        Self::MODEL_NAME
    }

    fn embed_batch(&self, texts: &[&str]) -> EmbedResult<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| embed_one_blake3(t)).collect())
    }
}

/// BLAKE3 → LCG → L2-normalised 384-dim f32.
///
/// The LCG constants come from Numerical Recipes; they're not
/// cryptographically strong, but this is a mock — we only need
/// the output to be deterministic across platforms and fill the
/// dimension space enough that unit tests can tell two embeddings
/// apart.
fn embed_one_blake3(text: &str) -> Vec<f32> {
    let mut hasher = Hasher::new();
    hasher.update(text.as_bytes());
    let seed_bytes = hasher.finalize();
    let seed = u64::from_le_bytes(seed_bytes.as_bytes()[..8].try_into().unwrap());

    let mut state: u64 = seed.wrapping_add(1);
    let mut v = Vec::with_capacity(EMBEDDING_DIM);
    let mut sum_sq: f32 = 0.0;
    for _ in 0..EMBEDDING_DIM {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        let u = (state >> 32) as u32;
        // Map to [-1, 1] via the top 24 bits so the sign bit comes
        // from a different byte of state than the magnitude.
        let f = ((u as f32) / (u32::MAX as f32)) * 2.0 - 1.0;
        sum_sq += f * f;
        v.push(f);
    }
    let norm = sum_sq.sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_same_text_same_vec() {
        let m = MockEmbedder::new();
        let a = m.embed_one("hello world").unwrap();
        let b = m.embed_one("hello world").unwrap();
        assert_eq!(a, b, "same text must yield same vector");
    }

    #[test]
    fn different_text_different_vec() {
        let m = MockEmbedder::new();
        let a = m.embed_one("hello world").unwrap();
        let b = m.embed_one("goodbye world").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn right_dimension() {
        let m = MockEmbedder::new();
        let v = m.embed_one("anything").unwrap();
        assert_eq!(v.len(), EMBEDDING_DIM);
    }

    #[test]
    fn l2_normalised() {
        let m = MockEmbedder::new();
        let v = m.embed_one("the quick brown fox").unwrap();
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        // Allow a tiny tolerance for f32 round-off.
        assert!((norm - 1.0).abs() < 1e-5, "expected L2 norm 1.0, got {norm}");
    }

    #[test]
    fn batch_matches_individual() {
        let m = MockEmbedder::new();
        let texts = ["a", "b", "c"];
        let batch = m.embed_batch(&texts).unwrap();
        for (i, t) in texts.iter().enumerate() {
            assert_eq!(batch[i], m.embed_one(t).unwrap());
        }
    }

    #[test]
    fn model_name_stable() {
        assert_eq!(MockEmbedder::new().model(), "mock-blake3-384");
    }
}
