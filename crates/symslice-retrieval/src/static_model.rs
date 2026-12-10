//! On-device static embedding model (potion-code-16M-v2).

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{
    bert_wordpiece::BertWordPieceTokenizer,
    safetensors_minimal::{decode_f16, read_matrix},
};

#[derive(Deserialize)]
struct Config {
    normalize: bool,
}

#[derive(Debug)]
pub(super) struct StaticModel {
    tokenizer: BertWordPieceTokenizer,
    embeddings: &'static [[u8; 2]],
    dim: usize,
    normalize: bool,
    median_token_length: usize,
    unk_id: u32,
}

impl StaticModel {
    pub(super) fn from_bundle(
        config: &[u8],
        tokenizer: &[u8],
        weights: &'static [u8],
    ) -> Result<Self> {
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
            .take(MAX_TOKENS)
            .filter(|&id| id != self.unk_id)
        {
            let start = id as usize * self.dim;
            if let Some(row) = self.embeddings.get(start..start + self.dim) {
                add_row(&mut sum, row);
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

fn add_row(sum: &mut [f32], row: &[[u8; 2]]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("f16c") && sum.len().is_multiple_of(8) {
        // Both slices contain dim elements. The loop loads only full chunks.
        unsafe { add_row_f16c(sum, row) };
        return;
    }
    for (sum, &value) in sum.iter_mut().zip(row) {
        *sum += decode_f16(value);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "f16c")]
fn add_row_f16c(sum: &mut [f32], row: &[[u8; 2]]) {
    use std::arch::x86_64::{
        _mm_loadu_si128, _mm256_add_ps, _mm256_cvtph_ps, _mm256_loadu_ps, _mm256_storeu_ps,
    };

    for (sums, weights) in sum
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(row.as_chunks::<8>().0)
    {
        // Full chunks supply 32 bytes of sums and 16 bytes of weights.
        // The unaligned intrinsics accept the slice's ordinary alignment.
        unsafe {
            let halves = _mm_loadu_si128(weights.as_ptr().cast());
            let values = _mm256_cvtph_ps(halves);
            let previous = _mm256_loadu_ps(sums.as_ptr());
            _mm256_storeu_ps(sums.as_mut_ptr(), _mm256_add_ps(previous, values));
        }
    }
}
