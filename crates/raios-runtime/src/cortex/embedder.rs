//! Cortex — Embedding Engine
//!
//! Two modes:
//!   - `cortex` feature ON  → real local embeddings via fastembed (all-MiniLM-L6-v2)
//!   - `cortex` feature OFF → lightweight TF-IDF bag-of-words embedding (fallback)
//!
//! The fallback produces lower-quality but functional vectors that allow the
//! vector store and RRF fusion to work without any native model dependencies.
//! Switch to real embeddings by compiling with `--features cortex`.

/// Dimensionality common to both modes.
/// all-MiniLM-L6-v2 uses 384; our TF-IDF fallback also maps to 384 buckets.
pub const EMBEDDING_DIM: usize = 384;

pub type Embedding = [f32; EMBEDDING_DIM];

// ─── Real embedder (fastembed) ────────────────────────────────────────────────

#[cfg(feature = "cortex")]
mod real {
    use super::{Embedding, EMBEDDING_DIM};
    use anyhow::{Context, Result};
    use fastembed::{EmbeddingModel, InitOptions, TextEmbedding};

    pub struct Embedder {
        model: TextEmbedding,
    }

    impl Embedder {
        pub fn init() -> Result<Self> {
            // fastembed 3.x otherwise creates an all-core, spinning session pool.
            // A shared ORT pool overrides its per-session thread configuration.
            static RUNTIME: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
            RUNTIME
                .get_or_init(|| {
                    ort::init()
                        .with_global_thread_pool(ort::EnvironmentGlobalThreadPoolOptions {
                            intra_op_parallelism: Some(2),
                            inter_op_parallelism: Some(1),
                            spin_control: Some(false),
                            ..Default::default()
                        })
                        .commit()
                        .map_err(|e| e.to_string())
                })
                .as_ref()
                .map_err(|e| anyhow::anyhow!("ONNX thread pool init failed: {e}"))?;
            let opts = InitOptions {
                model_name: EmbeddingModel::AllMiniLML6V2,
                show_download_progress: true,
                ..Default::default()
            };
            // fastembed 3.x panics (not Err) when the model download fails, e.g. offline. Turn that
            // into an error so callers can fall back instead of crashing.
            let model = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                TextEmbedding::try_new(opts)
            }))
            .map_err(|_| anyhow::anyhow!("fastembed init panicked (model download failed?)"))?
            .context("fastembed init failed")?;
            Ok(Self { model })
        }

        pub fn embed_batch(&self, texts: Vec<String>) -> Result<Vec<Embedding>> {
            let cores = std::thread::available_parallelism()
                .map(|p| p.get())
                .unwrap_or(4);

            let load_1m = std::fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|s| {
                    s.split_whitespace()
                        .next()
                        .and_then(|val| val.parse::<f32>().ok())
                })
                .unwrap_or(0.0);

            // Determine chunk size and sleep interval dynamically
            let (chunk_size, sleep_ms) = if load_1m > (cores as f32) * 0.8 {
                (2, 80) // Heavy load: very small chunks, long sleep
            } else if load_1m > (cores as f32) * 0.4 {
                (8, 30) // Moderate load: small chunks, short sleep
            } else {
                (32, 0) // Low load: normal chunks, no sleep
            };

            let mut results = Vec::with_capacity(texts.len());
            for chunk in texts.chunks(chunk_size) {
                let chunk_vec = chunk.to_vec();
                let raw: Vec<Vec<f32>> = self
                    .model
                    .embed(chunk_vec, Some(chunk_size))
                    .context("embedding inference failed")?;

                for v in raw {
                    results.push(norm(v));
                }

                if sleep_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                }
            }

            Ok(results)
        }

        pub fn embed_one(&self, text: &str) -> Result<Embedding> {
            let mut b = self.embed_batch(vec![text.to_string()])?;
            b.pop().ok_or_else(|| anyhow::anyhow!("empty batch"))
        }
    }

    fn norm(v: Vec<f32>) -> Embedding {
        let mut arr = [0.0f32; EMBEDDING_DIM];
        let len = v.len().min(EMBEDDING_DIM);
        arr[..len].copy_from_slice(&v[..len]);
        let n: f32 = arr.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 1e-9 {
            arr.iter_mut().for_each(|x| *x /= n);
        }
        arr
    }
}

// ─── Fallback embedder (TF-IDF bag-of-words, no native deps) ─────────────────

#[cfg(not(feature = "cortex"))]
mod fallback {
    use super::{Embedding, EMBEDDING_DIM};
    use anyhow::Result;
    use std::collections::HashMap;

    pub struct Embedder;

    impl Embedder {
        pub fn init() -> Result<Self> {
            Ok(Self)
        }

        pub fn embed_batch(&self, texts: Vec<String>) -> Result<Vec<Embedding>> {
            Ok(texts.into_iter().map(|t| bow_embed(&t)).collect())
        }

        pub fn embed_one(&self, text: &str) -> Result<Embedding> {
            Ok(bow_embed(text))
        }
    }

    /// Very fast bag-of-words embedding into EMBEDDING_DIM buckets (FNV hash).
    /// Quality is much lower than real embeddings but non-zero and deterministic.
    fn bow_embed(text: &str) -> Embedding {
        let mut arr = [0.0f32; EMBEDDING_DIM];
        let mut tf: HashMap<u64, u32> = HashMap::new();

        for token in tokenise(text) {
            *tf.entry(fnv1a(&token)).or_insert(0) += 1;
        }

        for (hash, count) in tf {
            let idx = (hash as usize) % EMBEDDING_DIM;
            arr[idx] += (count as f32).ln_1p();
        }

        // L2 normalise
        let n: f32 = arr.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 1e-9 {
            arr.iter_mut().for_each(|x| *x /= n);
        }
        arr
    }

    fn tokenise(text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|s| s.len() >= 3)
            .map(|s| s.to_lowercase())
            .collect()
    }

    fn fnv1a(s: &str) -> u64 {
        let mut h: u64 = 14_695_981_039_346_656_037;
        for b in s.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(1_099_511_628_211);
        }
        h
    }
}

// ─── Public re-export ─────────────────────────────────────────────────────────

#[cfg(feature = "cortex")]
pub use real::Embedder;

#[cfg(not(feature = "cortex"))]
pub use fallback::Embedder;
