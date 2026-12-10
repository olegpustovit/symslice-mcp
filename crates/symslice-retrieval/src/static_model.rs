//! On-device static embedding model (potion-base-8M).

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{bert_wordpiece::BertWordPieceTokenizer, safetensors_minimal::read_matrix};

#[derive(Deserialize)]
struct Config {
    normalize: bool,
}

#[derive(Debug)]
pub(super) struct StaticModel {
    tokenizer: BertWordPieceTokenizer,
    embeddings: Vec<f32>,
    dim: usize,
    normalize: bool,
    median_token_length: usize,
    unk_id: u32,
}

impl StaticModel {
    pub(super) fn from_bundle(config: &[u8], tokenizer: &[u8], weights: &[u8]) -> Result<Self> {
        let Config { normalize } = serde_json::from_slice(config).context("model config")?;
        let tokenizer: BertWordPieceTokenizer =
            serde_json::from_slice(tokenizer).context("tokenizer")?;
        let (median_token_length, unk_id) = tokenizer.model_parameters()?;
        let (dim, embeddings) = read_matrix(weights)?;
        Ok(Self {
            tokenizer,
            embeddings,
            dim,
            normalize,
            median_token_length,
            unk_id,
        })
    }

    pub(super) fn token_ids(&self, text: &str) -> Vec<u32> {
        self.tokenizer.encode(text, self.unk_id)
    }

    pub(super) fn encode_single(&self, text: &str) -> Vec<f32> {
        const MAX_TOKENS: usize = 512;
        let end = text
            .char_indices()
            .nth(MAX_TOKENS.saturating_mul(self.median_token_length))
            .map_or(text.len(), |(index, _)| index);
        let mut sum = vec![0.0; self.dim];
        let mut count = 0;
        for id in self
            .token_ids(&text[..end])
            .into_iter()
            .filter(|&id| id != self.unk_id)
            .take(MAX_TOKENS)
        {
            let start = id as usize * self.dim;
            if let Some(row) = self.embeddings.get(start..start + self.dim) {
                for (sum, &value) in sum.iter_mut().zip(row) {
                    *sum += value;
                }
                count += 1;
            }
        }
        for value in &mut sum {
            *value /= count.max(1) as f32;
        }
        if self.normalize {
            let norm = sum.iter().map(|&v| v * v).sum::<f32>().sqrt().max(1e-12);
            for value in &mut sum {
                *value /= norm;
            }
        }
        sum
    }
}
