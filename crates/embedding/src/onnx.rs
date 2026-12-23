use async_trait::async_trait;
use ort::session::{Session, builder::GraphOptimizationLevel};
use ort::value::{Tensor, ValueType};
use std::sync::{Arc, Mutex};
use tokenizers::Tokenizer;
use tracing::info;

use crate::{
    config::{OnnxEmbeddingConfig, OnnxPooling},
    download::{ModelUrls, ensure_model_exists, ensure_tokenizer_exists},
    engine::EmbeddingEngine,
    error::{EmbeddingError, EmbeddingResult},
    utils::{cls_pool, l2_normalize, mean_pool},
};
/// Type alias for tokenization batch results
type TokenizationBatch = (Vec<Vec<i64>>, Vec<Vec<i64>>);
/// ONNX-based embedding engine for local inference
///
/// Wraps ONNX Runtime session and HuggingFace tokenizer.
/// Based on examples/embeddings.rs with proper tokenization for Python parity.
pub struct OnnxEmbeddingEngine {
    session: Arc<Mutex<Session>>,
    tokenizer: Arc<Mutex<Tokenizer>>,
    config: OnnxEmbeddingConfig,
    /// The sequence length the model was exported with, when it accepts no
    /// other; `None` for the usual dynamic axis.
    fixed_seq_len: Option<usize>,
}

/// A limit of 0 would truncate every text to nothing and give all of them the
/// same vector, without any error.
fn check_max_sequence_length(config: &OnnxEmbeddingConfig) -> EmbeddingResult<()> {
    if config.max_sequence_length == 0 {
        return Err(EmbeddingError::ConfigError(
            "the embedding max_sequence_length (EMBEDDING_MAX_SEQUENCE_LENGTH) must be at least 1"
                .to_string(),
        ));
    }
    Ok(())
}

/// The fixed length of the `input_ids` sequence axis, if the model has one.
fn fixed_sequence_length(session: &Session) -> Option<usize> {
    let input = session.inputs().iter().find(|i| i.name() == "input_ids")?;
    let ValueType::Tensor { shape, .. } = input.dtype() else {
        return None;
    };
    // [batch, sequence]; a dynamic dimension is -1.
    shape
        .get(1)
        .and_then(|&d| usize::try_from(d).ok())
        .filter(|&d| d > 0)
}

impl OnnxEmbeddingEngine {
    /// Create a new ONNX embedding engine
    ///
    /// Initializes ONNX Runtime, loads the model, and downloads/caches the tokenizer.
    ///
    /// # Arguments
    /// * `config` - Engine configuration with model path and tokenizer model ID
    ///
    /// # Returns
    /// * Initialized engine or error
    ///
    /// # Errors
    /// * Returns error if `max_sequence_length` is 0, model file not found, ONNX Runtime init fails, or tokenizer download fails
    ///
    /// # Example
    /// ```ignore
    /// let config = OnnxEmbeddingConfig::bge_small("./target/models");
    /// let engine = OnnxEmbeddingEngine::new(config)?;
    /// ```
    pub fn new(config: OnnxEmbeddingConfig) -> EmbeddingResult<Self> {
        check_max_sequence_length(&config)?;

        // The one environment `ort` allows per process, shared with any other
        // `ort` consumer in the binary (see `cognee-ort-env`).
        let environment = cognee_ort_env::ort_environment().map_err(|e| {
            EmbeddingError::ModelLoadError(format!(
                "Failed to create the ONNX Runtime environment: {e}"
            ))
        })?;

        if !config.model_path.exists() {
            return Err(EmbeddingError::ModelLoadError(format!(
                "Model file not found: {:?}",
                config.model_path
            )));
        }

        info!("Loading tokenizer: {:?}", config.tokenizer_path);
        let mut tokenizer = Tokenizer::from_file(&config.tokenizer_path).map_err(|e| {
            EmbeddingError::TokenizerError(format!(
                "Failed to load tokenizer from {:?}: {}. Please ensure tokenizer.json file exists.",
                config.tokenizer_path, e
            ))
        })?;

        // tokenizer.json may carry its own padding (all-MiniLM-L6-v2 pads every
        // text to 128). `tokenize_batch` pads, to the length the batch needs.
        tokenizer.with_padding(None);

        info!("Loading ONNX model: {:?}", config.model_path);
        let session = Session::builder(&environment)
            .map_err(|e| EmbeddingError::ModelLoadError(e.to_string()))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| EmbeddingError::ModelLoadError(e.to_string()))?
            // The memory pattern plans one block for a whole run from an earlier
            // run's shapes, allocates it on top of the arena that served that
            // run, and keeps both. On x86-64 that doubles the memory of a batch
            // of full chunks and makes a short query ~8% faster, so only
            // Android, which kills an app for its memory, goes without it.
            .with_memory_pattern(!cfg!(target_os = "android"))
            .map_err(|e| EmbeddingError::ModelLoadError(e.to_string()))?
            .commit_from_file(&config.model_path)
            .map_err(|e| EmbeddingError::ModelLoadError(e.to_string()))?;
        let fixed_seq_len = fixed_sequence_length(&session);

        // The pooling is in this line on purpose: it is the one setting that
        // silently invalidates an index built with the other value, so a log
        // that says which one produced these vectors is worth its width.
        info!(
            "✓ Loaded {} (dims: {}, max_seq_len: {}, pooling: {:?}, query instruction: {})",
            config.model_name,
            config.dimensions,
            config.max_sequence_length,
            config.pooling,
            if config.query_instruction.is_some() {
                "yes"
            } else {
                "no"
            }
        );

        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            tokenizer: Arc::new(Mutex::new(tokenizer)),
            config,
            fixed_seq_len,
        })
    }

    /// Create a new ONNX embedding engine with automatic model downloading
    ///
    /// Downloads model and tokenizer from HuggingFace Hub if not found locally.
    /// This is the recommended constructor for most use cases.
    ///
    /// # Arguments
    /// * `config` - Engine configuration with model path and tokenizer model ID
    ///
    /// # Returns
    /// * Initialized engine or error
    ///
    /// # Errors
    /// * Returns error if download fails, ONNX Runtime init fails, or tokenizer load fails
    ///
    /// # Example
    /// ```ignore
    /// let config = OnnxEmbeddingConfig::bge_small("./target/models");
    /// let engine = OnnxEmbeddingEngine::with_auto_download(config).await?;
    /// ```
    pub async fn with_auto_download(config: OnnxEmbeddingConfig) -> EmbeddingResult<Self> {
        // Before downloading anything for a config `new` will refuse.
        check_max_sequence_length(&config)?;

        let (model_url, tokenizer_url) = match config.model_name.to_lowercase().as_str() {
            "bge-small-en-v1.5" | "bge-small-v1.5" => (
                ModelUrls::BGE_SMALL.model_url,
                ModelUrls::BGE_SMALL.tokenizer_url,
            ),
            "all-minilm-l6-v2" => (
                ModelUrls::MINILM_L6.model_url,
                ModelUrls::MINILM_L6.tokenizer_url,
            ),
            _ => {
                return Err(EmbeddingError::ModelLoadError(format!(
                    "Unknown model name '{}'. Supported: 'bge-small-en-v1.5', 'all-MiniLM-L6-v2'",
                    config.model_name
                )));
            }
        };

        let model_downloaded = ensure_model_exists(&config.model_path, model_url).await?;
        if model_downloaded {
            info!("✓ Downloaded model to {:?}", config.model_path);
        }

        let tokenizer_downloaded =
            ensure_tokenizer_exists(&config.tokenizer_path, tokenizer_url).await?;
        if tokenizer_downloaded {
            info!("✓ Downloaded tokenizer to {:?}", config.tokenizer_path);
        }

        Self::new(config)
    }

    /// Tokenize a batch of texts using HuggingFace tokenizer
    ///
    /// Uses proper BPE/WordPiece tokenization matching Python fastembed.
    ///
    /// # Arguments
    /// * `texts` - Texts to tokenize
    ///
    /// # Returns
    /// * Tuple of (input_ids, attention_mask) tensors, both with shape
    ///   [batch_size, longest text in the batch (capped at max_seq_len)], or
    ///   [batch_size, the model's length] for a model with a fixed one
    fn tokenize_batch(&self, texts: &[&str]) -> EmbeddingResult<TokenizationBatch> {
        #[allow(clippy::unwrap_used, reason = "lock poison is unrecoverable")]
        let tokenizer = self.tokenizer.lock().unwrap(); // lock poison is unrecoverable
        let limit = self.config.max_sequence_length;
        let max_len = self.fixed_seq_len.map_or(limit, |fixed| fixed.min(limit));

        let mut input_ids_batch = Vec::new();
        let mut attention_mask_batch = Vec::new();

        for text in texts {
            let encoding = tokenizer
                .encode(*text, true)
                .map_err(|e| EmbeddingError::TokenizerError(e.to_string()))?;

            let mut ids = encoding
                .get_ids()
                .iter()
                .map(|&id| id as i64)
                .collect::<Vec<_>>();
            let mut mask = encoding
                .get_attention_mask()
                .iter()
                .map(|&m| m as i64)
                .collect::<Vec<_>>();

            if ids.len() > max_len {
                ids.truncate(max_len);
                mask.truncate(max_len);
            }

            input_ids_batch.push(ids);
            attention_mask_batch.push(mask);
        }

        pad_batch(
            &mut input_ids_batch,
            &mut attention_mask_batch,
            self.fixed_seq_len,
        );

        Ok((input_ids_batch, attention_mask_batch))
    }

    /// Extract embedding from ONNX output tensor
    ///
    /// Handles both 2D [seq_len, hidden_dim] and 3D [batch_size, seq_len, hidden_dim] outputs.
    fn extract_embedding(
        &self,
        output_data: &[f32],
        output_shape: &[usize],
        attention_mask: &[i64],
    ) -> EmbeddingResult<Vec<f32>> {
        let output_dim = self.config.dimensions;

        if output_shape.len() == 3 {
            let seq_len = output_shape[1];
            let hidden_dim = output_shape[2];

            // The model decides this, not us: pooling a model with the head it
            // was not trained on lands its vectors in a subspace its similarity
            // objective never shaped. See [`OnnxPooling`].
            let pooled = match self.config.pooling {
                OnnxPooling::Cls => cls_pool(output_data, hidden_dim, output_dim),
                OnnxPooling::Mean => {
                    mean_pool(output_data, seq_len, hidden_dim, attention_mask, output_dim)
                }
            };
            Ok(l2_normalize(&pooled))
        } else if output_shape.len() == 2 {
            let embedding: Vec<f32> = output_data.iter().take(output_dim).copied().collect();
            Ok(l2_normalize(&embedding))
        } else {
            Err(EmbeddingError::InferenceError(format!(
                "Unexpected output shape: {output_shape:?}"
            )))
        }
    }
}

/// Pad every row of a tokenized batch to the longest one in THIS batch, not to
/// the model's `max_sequence_length`; or to `fixed`, for a model exported with a
/// fixed sequence length, which accepts nothing else.
///
/// Attention memory and time scale with `batch × heads × seq_len²`, so padding
/// a batch of short texts (entity names are a few tokens) to 512 tokens made it
/// cost as much as a batch of full chunks, enough to get an Android app killed
/// by the low-memory killer. The attention mask hides the padding. With a quantized model the padded length
/// still moves a vector slightly, as batch size does; see
/// `padding_length_barely_moves_an_embedding`.
fn pad_batch(input_ids: &mut [Vec<i64>], attention_mask: &mut [Vec<i64>], fixed: Option<usize>) {
    // At least 1: a tokenizer without special tokens encodes "" as no tokens.
    let longest = input_ids.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let len = fixed.unwrap_or(longest);
    for (ids, mask) in input_ids.iter_mut().zip(attention_mask) {
        ids.resize(len, 0); // [PAD] token
        mask.resize(len, 0); // padding mask
    }
}

impl OnnxEmbeddingEngine {
    /// Run ONNX inference over a SINGLE bounded batch of `texts`.
    ///
    /// A transformer's activation memory scales with `batch × seq_len`
    /// (attention is `batch × heads × seq_len²`), so the batch must stay small.
    /// The public [`OnnxEmbeddingEngine::embed`] splits large inputs into
    /// `config.batch_size` chunks before calling this — never pass an unbounded
    /// slice here.
    async fn embed_batch(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }

        let batch_size = texts.len();
        let (input_ids_batch, attention_mask_batch) = self.tokenize_batch(texts)?;
        // Every row has the same length (see tokenize_batch).
        let seq_len = input_ids_batch.first().map_or(1, Vec::len);

        let input_ids_flat: Vec<i64> = input_ids_batch.iter().flatten().copied().collect();
        let attention_mask_flat: Vec<i64> =
            attention_mask_batch.iter().flatten().copied().collect();

        let input_ids_tensor = Tensor::from_array((vec![batch_size, seq_len], input_ids_flat))
            .map_err(|e| EmbeddingError::InferenceError(e.to_string()))?;
        let attention_mask_tensor =
            Tensor::from_array((vec![batch_size, seq_len], attention_mask_flat))
                .map_err(|e| EmbeddingError::InferenceError(e.to_string()))?;
        let token_type_ids_tensor =
            Tensor::from_array((vec![batch_size, seq_len], vec![0i64; batch_size * seq_len]))
                .map_err(|e| EmbeddingError::InferenceError(e.to_string()))?;

        let session = Arc::clone(&self.session);
        let attention_masks = attention_mask_batch.clone();

        let (output_shape, output_data) = tokio::task::spawn_blocking(move || {
            #[allow(clippy::unwrap_used, reason = "lock poison is unrecoverable")]
            let mut session = session.lock().unwrap(); // lock poison is unrecoverable
            let outputs = session.run(ort::inputs! {
                "input_ids" => input_ids_tensor,
                "attention_mask" => attention_mask_tensor,
                "token_type_ids" => token_type_ids_tensor,
            })?;

            let (shape, data) = outputs[0].try_extract_tensor::<f32>()?;
            let shape_usize: Vec<usize> = shape.iter().map(|&d| d as usize).collect();
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((shape_usize, data.to_vec()))
        })
        .await
        .map_err(|e| EmbeddingError::InferenceError(e.to_string()))?
        .map_err(|e| EmbeddingError::InferenceError(e.to_string()))?;

        let mut embeddings = Vec::with_capacity(batch_size);

        if output_shape.len() == 3 {
            let seq_len = output_shape[1];
            let hidden_dim = output_shape[2];
            let sample_size = seq_len * hidden_dim;

            for (i, mask) in attention_masks.iter().enumerate().take(batch_size) {
                let start = i * sample_size;
                let end = start + sample_size;
                let sample_data = &output_data[start..end];

                let embedding =
                    self.extract_embedding(sample_data, &[1, seq_len, hidden_dim], mask)?;

                embeddings.push(embedding);
            }
        } else if output_shape.len() == 2 && batch_size == 1 {
            let embedding =
                self.extract_embedding(&output_data, &output_shape, &attention_masks[0])?;
            embeddings.push(embedding);
        } else {
            return Err(EmbeddingError::InferenceError(format!(
                "Unexpected output shape: {output_shape:?} for batch_size {batch_size}"
            )));
        }

        Ok(embeddings)
    }
}

#[async_trait]
impl EmbeddingEngine for OnnxEmbeddingEngine {
    /// Embed `texts`, splitting into `config.batch_size` sub-batches so the ONNX
    /// session never receives an unbounded batch. A transformer's activation
    /// memory scales with `batch × seq_len²`; embedding a whole corpus in one
    /// call (several thousand chunks) would allocate tens of GB and OOM.
    /// Sub-batching keeps peak memory flat regardless of how many texts are
    /// passed.
    async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let batch = self.config.batch_size.max(1);
        if texts.len() <= batch {
            return self.embed_batch(texts).await;
        }
        let mut embeddings = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(batch) {
            embeddings.extend(self.embed_batch(chunk).await?);
        }
        Ok(embeddings)
    }

    /// Embed a query, prepending `config.query_instruction` when the model has
    /// one. Passages are never prefixed, which is the asymmetry BGE is trained
    /// with — so this changes only the query side and leaves a stored index
    /// valid.
    async fn embed_query(&self, query: &str) -> EmbeddingResult<Vec<Vec<f32>>> {
        match self.config.query_instruction.as_deref() {
            Some(instruction) if !instruction.is_empty() => {
                let prefixed = format!("{instruction}{query}");
                self.embed(&[prefixed.as_str()]).await
            }
            _ => self.embed(&[query]).await,
        }
    }

    /// Every query gets `config.query_instruction`, as in
    /// [`EmbeddingEngine::embed_query`], and the batch is one `embed` call.
    async fn embed_queries(&self, queries: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
        match self.config.query_instruction.as_deref() {
            Some(instruction) if !instruction.is_empty() => {
                let prefixed: Vec<String> = queries
                    .iter()
                    .map(|query| format!("{instruction}{query}"))
                    .collect();
                let prefixed: Vec<&str> = prefixed.iter().map(String::as_str).collect();
                self.embed(&prefixed).await
            }
            _ => self.embed(queries).await,
        }
    }

    fn dimension(&self) -> usize {
        self.config.dimensions
    }

    fn batch_size(&self) -> usize {
        self.config.batch_size
    }

    fn max_concurrent_batches(&self) -> usize {
        crate::config::concurrent_batches(
            self.config.max_concurrent_data_points,
            self.config.batch_size,
        )
    }

    fn max_sequence_length(&self) -> usize {
        self.config.max_sequence_length
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_tokenization() {
        // Test HuggingFace tokenizer loading from file
        // This test will be skipped if tokenizer file doesn't exist
        let tokenizer_path = "../../target/models/bge-small-tokenizer.json";
        if std::path::Path::new(tokenizer_path).exists() {
            let tokenizer = Tokenizer::from_file(tokenizer_path).expect("Failed to load tokenizer");

            let encoding = tokenizer.encode("Hello world", true).unwrap();
            let ids = encoding.get_ids();

            assert!(!ids.is_empty());
            assert_eq!(ids[0], 101); // [CLS] for BERT-based models
        }
    }

    #[test]
    fn rows_are_padded_to_the_longest_in_the_batch() {
        let mut ids = vec![vec![101, 7, 102], vec![101, 102]];
        let mut mask = vec![vec![1, 1, 1], vec![1, 1]];
        pad_batch(&mut ids, &mut mask, None);
        assert_eq!(ids, vec![vec![101, 7, 102], vec![101, 102, 0]]);
        assert_eq!(mask, vec![vec![1, 1, 1], vec![1, 1, 0]]);

        // A tokenizer that yields nothing still gives a non-empty axis.
        let (mut ids, mut mask) = (vec![vec![]], vec![vec![]]);
        pad_batch(&mut ids, &mut mask, None);
        assert_eq!((ids, mask), (vec![vec![0]], vec![vec![0]]));
    }

    /// A word-level tokenizer that pads every text to `padding`, as
    /// all-MiniLM-L6-v2's tokenizer.json does.
    fn write_padding_tokenizer(dir: &std::path::Path, padding: usize) -> std::path::PathBuf {
        let path = dir.join("tokenizer.json");
        let json = serde_json::json!({
            "version": "1.0",
            "truncation": null,
            "padding": {
                "strategy": {"Fixed": padding}, "direction": "Right",
                "pad_to_multiple_of": null, "pad_id": 0, "pad_type_id": 0, "pad_token": "[PAD]"
            },
            "added_tokens": [],
            "normalizer": null,
            "pre_tokenizer": {"type": "Whitespace"},
            "post_processor": null,
            "decoder": null,
            "model": {
                "type": "WordLevel",
                "vocab": {"[PAD]": 0, "[UNK]": 1, "alice": 2, "hatter": 3},
                "unk_token": "[UNK]"
            }
        });
        std::fs::write(&path, json.to_string()).expect("write tokenizer");
        path
    }

    /// An engine on one of the tiny models in tests/fixtures/onnx, so these
    /// tests run without the downloaded artifacts.
    fn fixture_engine(model: &str, padding: usize, max: usize) -> OnnxEmbeddingEngine {
        let dir = tempfile::tempdir().expect("tempdir");
        OnnxEmbeddingEngine::new(OnnxEmbeddingConfig {
            model_path: format!("tests/fixtures/onnx/{model}.onnx").into(),
            tokenizer_path: write_padding_tokenizer(dir.path(), padding),
            dimensions: 2,
            max_sequence_length: max,
            pooling: OnnxPooling::Cls,
            ..Default::default()
        })
        .expect("engine creation")
    }

    #[tokio::test]
    async fn the_tokenizers_own_padding_is_ignored() {
        let engine = fixture_engine("echo_dynamic", 128, 512);
        let (ids, mask) = engine
            .tokenize_batch(&["alice hatter", "alice"])
            .expect("tokenize");
        assert_eq!(ids, vec![vec![2, 3], vec![2, 0]]);
        assert_eq!(mask, vec![vec![1, 1], vec![1, 0]]);
        assert_eq!(engine.embed(&["alice"]).await.expect("embed").len(), 1);
    }

    /// A static-shape export accepts one sequence length only.
    #[tokio::test]
    async fn a_fixed_length_model_gets_its_own_length() {
        for max in [4, 8, 512] {
            let engine = fixture_engine("echo_fixed8", 128, max);
            let long = "alice ".repeat(20);
            let texts = ["alice", long.as_str()];
            let (ids, mask) = engine.tokenize_batch(&texts).expect("tokenize");
            assert!(ids.iter().chain(&mask).all(|row| row.len() == 8), "{max}");
            // the configured limit still caps the real tokens
            assert_eq!(mask[1].iter().sum::<i64>(), max.min(8) as i64);
            assert_eq!(engine.embed(&texts).await.expect("embed").len(), 2);
        }
    }

    #[tokio::test]
    async fn a_zero_sequence_limit_is_refused() {
        let config = OnnxEmbeddingConfig {
            max_sequence_length: 0,
            ..Default::default()
        };
        for result in [
            OnnxEmbeddingEngine::new(config.clone()),
            OnnxEmbeddingEngine::with_auto_download(config).await,
        ] {
            let error = result.err().expect("refused").to_string();
            assert!(error.contains("EMBEDDING_MAX_SEQUENCE_LENGTH"), "{error}");
        }
    }

    /// Stores written before batches were padded to their longest text hold
    /// vectors computed at the full `max_sequence_length`. Those must stay
    /// comparable with new ones: the cosine is 0.995-0.997 on x86-64 Linux, the
    /// int8 noise the other bounds here allow for. A companion text longer than
    /// the maximum forces the old padding. Skips when the model artifacts have
    /// not been downloaded.
    #[tokio::test]
    async fn padding_length_barely_moves_an_embedding() {
        let model = "../../target/models/BGE-Small-v1.5-model_quantized.onnx";
        let tok = "../../target/models/bge-small-tokenizer.json";
        if !std::path::Path::new(model).exists() || !std::path::Path::new(tok).exists() {
            return; // model not available in this environment — skip
        }
        let engine = OnnxEmbeddingEngine::new(OnnxEmbeddingConfig {
            model_path: model.into(),
            tokenizer_path: tok.into(),
            batch_size: 32,
            ..Default::default()
        })
        .expect("engine creation");

        let long = "word ".repeat(600);
        let texts = [
            "alice",
            "mock turtle",
            "kestrel bay harbour festival",
            "The festival takes place on the second weekend of June.",
        ];
        let (rows, _) = engine.tokenize_batch(&texts).expect("tokenize");
        assert!(rows.iter().all(|r| r.len() < 32), "short texts stay short");

        let short = engine.embed(&texts).await.expect("embed");
        let mut with_long = texts.to_vec();
        with_long.push(&long);
        let full = engine.embed(&with_long).await.expect("embed");
        let cos = |a: &[f32], b: &[f32]| -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() };
        for (i, text) in texts.iter().enumerate() {
            let same = cos(&short[i], &full[i]);
            println!("{text}: {same}");
            assert!(same > 0.99, "{text}: cos={same}");
        }
    }

    /// `[CLS]` pooling takes row 0 of `last_hidden_state` — the first
    /// `hidden_dim` floats — and nothing else. Built as two rows so that a
    /// mean-pooling regression (which would average them) fails loudly.
    #[test]
    fn cls_pool_takes_the_first_token_only() {
        use crate::utils::cls_pool;

        let hidden_dim = 3;
        // row 0 = the [CLS] token, row 1 = a real token with very different values
        let last_hidden_state = vec![1.0, 2.0, 3.0, 100.0, 200.0, 300.0];

        assert_eq!(
            cls_pool(&last_hidden_state, hidden_dim, hidden_dim),
            vec![1.0, 2.0, 3.0]
        );
        // A narrower output dim truncates rather than reaching into row 1.
        assert_eq!(cls_pool(&last_hidden_state, hidden_dim, 2), vec![1.0, 2.0]);
    }

    /// `embed_query` prepends the model's instruction and `embed` does not, so
    /// the two must land in different places. This is the whole point of the
    /// asymmetry: a passage is never prefixed, so the stored index stays valid
    /// while queries move to where BGE was trained to look for them.
    #[tokio::test]
    async fn embed_query_applies_the_instruction_and_embed_does_not() {
        let model = "../../target/models/BGE-Small-v1.5-model_quantized.onnx";
        let tok = "../../target/models/bge-small-tokenizer.json";
        if !std::path::Path::new(model).exists() || !std::path::Path::new(tok).exists() {
            return; // model not available in this environment — skip
        }

        let config = OnnxEmbeddingConfig {
            model_path: model.into(),
            tokenizer_path: tok.into(),
            batch_size: 4,
            ..Default::default()
        };
        let instruction = config
            .query_instruction
            .clone()
            .expect("bge_small carries a query instruction");
        let engine = OnnxEmbeddingEngine::new(config).expect("engine creation");

        let query = "Who is Alice";
        let plain = engine.embed(&[query]).await.expect("embed")[0].clone();
        let as_query = engine.embed_query(query).await.expect("embed_query")[0].clone();
        let manual = engine
            .embed(&[format!("{instruction}{query}").as_str()])
            .await
            .expect("embed")[0]
            .clone();

        let cos = |a: &[f32], b: &[f32]| -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() };
        assert!(
            cos(&as_query, &manual) > 0.999,
            "embed_query must equal embedding the prefixed string"
        );
        assert!(
            cos(&as_query, &plain) < 0.999,
            "embed_query must not equal the unprefixed embedding"
        );
    }

    /// The batch path shapes every query exactly as `embed_query` does.
    ///
    /// The bound is 0.99, not 0.999: the model is quantized, and a batch pads
    /// shorter queries, so batched and single runs go through different int8
    /// kernel shapes. With ONNX Runtime 1.31 (`ort` 2.0.0-rc.15) the two agree
    /// at a cosine of ~0.996 on macOS arm64; 1.28 (rc.13) gave 0.9992. The
    /// change is in ORT's kernels: no `GraphOptimizationLevel` (`Disable`
    /// included) and no `mlas.disable_kleidiai` session setting moves it.
    /// The shaping bugs this test exists to catch (a missing or doubled query
    /// instruction) drop it to ~0.95-0.98 with this model.
    #[tokio::test]
    async fn embed_queries_matches_embed_query_per_query() {
        let model = "../../target/models/BGE-Small-v1.5-model_quantized.onnx";
        let tok = "../../target/models/bge-small-tokenizer.json";
        if !std::path::Path::new(model).exists() || !std::path::Path::new(tok).exists() {
            return; // model not available in this environment — skip
        }
        let engine = OnnxEmbeddingEngine::new(OnnxEmbeddingConfig {
            model_path: model.into(),
            tokenizer_path: tok.into(),
            batch_size: 4,
            ..Default::default()
        })
        .expect("engine creation");

        let queries = ["Who is Alice", "Where does Bob work"];
        let batch = engine.embed_queries(&queries).await.expect("embed_queries");
        assert_eq!(batch.len(), 2);
        for (query, vector) in queries.iter().zip(&batch) {
            let single = engine.embed_query(query).await.expect("embed_query")[0].clone();
            let cos: f32 = vector.iter().zip(&single).map(|(x, y)| x * y).sum();
            assert!(cos > 0.99, "{query}: batch {cos} vs embed_query");
        }
    }

    #[test]
    fn test_l2_normalization() {
        use crate::utils::{compute_norm, l2_normalize};

        let vec = vec![3.0, 4.0];
        let normalized = l2_normalize(&vec);
        let norm = compute_norm(&normalized);

        assert!((norm - 1.0).abs() < 0.001);
    }

    #[tokio::test]
    async fn test_engine_creation() {
        let config = OnnxEmbeddingConfig::default();
        // Will fail if model not present - that's expected
        let result = OnnxEmbeddingEngine::new(config);

        // Test passes if error is clear about missing model
        if let Err(e) = result {
            assert!(
                e.to_string().contains("Model file not found")
                    || e.to_string().contains("tokenizer")
            );
        }
    }

    /// SDK-1039 P23: the engine reports `embedding.batch_size` as its batch and
    /// honours `max_concurrent_data_points` (Python's
    /// `max(1, embedding_max_concurrent_data_points // batch_size)`,
    /// `index_data_points.py:58-59`) instead of the trait's default 150. Skips
    /// when the model artifacts have not been downloaded.
    #[tokio::test]
    async fn engine_batches_by_the_embedding_batch_settings() {
        let model = "../../target/models/BGE-Small-v1.5-model_quantized.onnx";
        let tok = "../../target/models/bge-small-tokenizer.json";
        if !std::path::Path::new(model).exists() || !std::path::Path::new(tok).exists() {
            return; // model not available in this environment — skip
        }
        let embedding = crate::config::EmbeddingConfig {
            provider: crate::EmbeddingProvider::Onnx,
            batch_size: 8,
            max_concurrent_data_points: 40,
            onnx: OnnxEmbeddingConfig {
                model_path: model.into(),
                tokenizer_path: tok.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let engine =
            OnnxEmbeddingEngine::new(embedding.onnx_engine_config()).expect("engine creation");
        assert_eq!(engine.batch_size(), 8);
        assert_eq!(engine.max_concurrent_batches(), 5);
    }

    /// Regression test for the unbounded-batch OOM: `embed` must split inputs
    /// larger than `config.batch_size` into sub-batches (so ONNX never sees a
    /// giant `[N, seq_len]` tensor), while returning one embedding per input
    /// that matches the single-batch result. Skips when the model artifacts
    /// have not been downloaded.
    #[tokio::test]
    async fn embed_sub_batches_large_inputs() {
        let model = "../../target/models/BGE-Small-v1.5-model_quantized.onnx";
        let tok = "../../target/models/bge-small-tokenizer.json";
        if !std::path::Path::new(model).exists() || !std::path::Path::new(tok).exists() {
            return; // model not available in this environment — skip
        }

        let config = OnnxEmbeddingConfig {
            model_path: model.into(),
            tokenizer_path: tok.into(),
            batch_size: 4, // force several sub-batches
            ..Default::default()
        };

        let engine = OnnxEmbeddingEngine::new(config).expect("engine creation");

        // 10 inputs with batch_size 4 → 3 sub-batches (4 + 4 + 2).
        let texts: Vec<String> = (0..10).map(|i| format!("sentence number {i}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();

        let chunked = engine.embed(&refs).await.expect("embed");
        assert_eq!(
            chunked.len(),
            10,
            "one embedding per input across sub-batches"
        );
        assert_eq!(chunked[0].len(), engine.dimension());

        // Sub-batching must not change an embedding's meaning. (Exact equality
        // can't be required: the quantized model selects batch-size-dependent
        // kernels, so values differ by numerical noise.) The L2-normalized
        // vectors must stay essentially parallel — cosine similarity ≈ 1.
        //
        // The bound is 0.99, not 0.999: dynamic int8 quantization makes this
        // noise a property of the model file, not of the pooling. Measured over
        // this corpus with ONNX Runtime, the worst same-text pair across
        // batch sizes 1 / 4 / N sits at cos ≈ 0.991 for mean pooling and
        // ≈ 0.995 for CLS. That is well inside the margin retrieval needs
        // (neighbouring chunks here differ by 0.05–0.4 cosine) but comfortably
        // outside 0.999, which this test used to assert and which only ever
        // held by luck.
        let single = engine.embed_batch(&refs).await.expect("embed_batch");
        assert_eq!(single.len(), chunked.len());
        for (a, b) in chunked.iter().zip(single.iter()) {
            assert_eq!(a.len(), b.len());
            let cos: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
            assert!(cos > 0.99, "chunked vs single-batch diverged: cos={cos}");
        }
    }
}
