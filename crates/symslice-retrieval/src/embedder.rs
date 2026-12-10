//! Dense-embedding front-end.

use std::sync::OnceLock;

use symslice_storage::EMBEDDING_DIM;

use crate::static_model::StaticModel;

pub const EMBEDDING_MODEL: &str = "potion-code-16M-v2@e9d2a44";

const CONFIG_JSON: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/embedder/potion-code-16M-v2/config.json"
));
const TOKENIZER_JSON: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/embedder/potion-code-16M-v2/tokenizer.json"
));
const MODEL_SAFETENSORS: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/embedder/potion-code-16M-v2/model.safetensors"
));

pub struct Embedder {
    inner: StaticModel,
}

impl Embedder {
    pub fn load() -> anyhow::Result<Self> {
        tracing::debug!("loading bundled potion-code-16M-v2 static embedder");
        let model = StaticModel::from_bundle(CONFIG_JSON, TOKENIZER_JSON, MODEL_SAFETENSORS)
            .map_err(|e| anyhow::anyhow!("static embedder load failed: {e}"))?;
        Ok(Self { inner: model })
    }

    pub fn encode(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let out: Vec<_> = texts
            .iter()
            .map(|text| self.inner.encode_single(text))
            .collect();
        if let Some(first) = out.first()
            && first.len() != EMBEDDING_DIM
        {
            anyhow::bail!(
                "embedder produced dim {}, expected {EMBEDDING_DIM}",
                first.len()
            );
        }
        Ok(out)
    }

    pub fn encode_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        let one = self.inner.encode_single(query);
        if one.len() != EMBEDDING_DIM {
            anyhow::bail!(
                "embedder produced dim {}, expected {EMBEDDING_DIM}",
                one.len()
            );
        }
        Ok(one)
    }
}

pub fn symbol_chunk_text(
    kind: &str,
    name: &str,
    signature: &str,
    summary: &str,
    source: &str,
) -> String {
    let cap = match kind {
        "function" | "method" => 512,
        _ => 256,
    };
    let src = take_chars(source, cap);
    let mut out = String::with_capacity(name.len() + signature.len() + summary.len() + src.len());
    out.push_str(kind);
    out.push(' ');
    out.push_str(name);
    out.push('\n');
    out.push_str(signature);
    out.push('\n');
    out.push_str(summary);
    out.push('\n');
    out.push_str(&src);
    out
}

pub fn section_chunk_text(
    heading: &str,
    heading_path: &str,
    summary: &str,
    content: &str,
) -> String {
    let body = take_chars(content, 512);
    format!("{heading}\n{heading_path}\n{summary}\n{body}")
}

fn take_chars(text: &str, cap: usize) -> String {
    text.chars().take(cap).collect()
}

/// Every slot uses the same immutable bundled model in this process.
pub struct EmbedderSlot(());

impl EmbedderSlot {
    pub const fn new() -> Self {
        Self(())
    }

    pub fn get(&self) -> Result<&std::sync::Arc<Embedder>, &str> {
        static MODEL: OnceLock<Result<std::sync::Arc<Embedder>, String>> = OnceLock::new();
        let slot = MODEL.get_or_init(|| {
            Embedder::load()
                .map(std::sync::Arc::new)
                .map_err(|e| e.to_string())
        });
        slot.as_ref().map_err(String::as_str)
    }
}

impl Default for EmbedderSlot {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn shared_embedder() -> &'static Embedder {
        static SHARED: OnceLock<Embedder> = OnceLock::new();
        SHARED.get_or_init(|| Embedder::load().unwrap())
    }

    #[derive(serde::Deserialize)]
    struct PotionExample {
        text: String,
        ids: Vec<u32>,
        vector: Vec<f32>,
    }

    #[test]
    fn bundled_potion_matches_tokenizers_and_model2vec() {
        let examples: Vec<PotionExample> =
            serde_json::from_str(include_str!("../tests/data/potion_embed_1k.json")).unwrap();
        assert!(examples.len() >= 1000);
        let embedder = shared_embedder();
        let texts: Vec<_> = examples
            .iter()
            .map(|example| example.text.clone())
            .collect();
        let vectors = embedder.encode(&texts).unwrap();
        assert_eq!(vectors.len(), examples.len());
        let mut worst = 0.0_f32;
        for (example, got) in examples.into_iter().zip(vectors) {
            assert_eq!(
                embedder.inner.token_ids(&example.text),
                example.ids,
                "{:?}",
                example.text
            );
            assert_eq!(got.len(), example.vector.len());
            for (a, b) in got.into_iter().zip(example.vector) {
                let error = (a - b).abs();
                assert!(error < 1e-5, "vector error {error} for {:?}", example.text);
                worst = worst.max(error);
            }
        }
        eprintln!("maximum Potion vector error: {worst}");
    }

    #[test]
    fn bundled_model_encodes_expected_dimension() {
        let embedder = shared_embedder();
        let vector = embedder.encode_query("hello world").unwrap();
        assert_eq!(vector.len(), EMBEDDING_DIM);
    }
}
