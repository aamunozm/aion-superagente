//! Generación de embeddings vía MTPLX (`/v1/embeddings`, OpenAI-compatible).
//!
//! Modelo por defecto: **Qwen3-Embedding-0.6B (MLX 8-bit)** — multilingüe (español
//! incluido), 1024 dimensiones, ligero (~0,6 GB) para convivir en RAM con el modelo de chat.
//! Sustituye a BGE-M3 sobre Ollama: el espacio vectorial cambia, así que la memoria se
//! reindexa al detectar el cambio de modelo (ver [`aion_kernel::Embedder::model`]).
//! Cambiable con `AION_EMBED_MODEL`; el servidor con `AION_LLM_URL`.

use aion_kernel::{AionError, Result};
use serde::Deserialize;

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8000";
/// Id del repo de Hugging Face del modelo de embeddings por defecto.
pub const DEFAULT_EMBED_MODEL: &str = "mlx-community/Qwen3-Embedding-0.6B-8bit";

/// Cliente de embeddings local (MTPLX).
pub struct LocalEmbedder {
    base_url: String,
    model: String,
    http: reqwest::Client,
}

impl LocalEmbedder {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let base_url = base_url
            .trim_end_matches('/')
            .trim_end_matches("/v1")
            .to_string();
        Self {
            base_url,
            model: model.into(),
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .unwrap_or_default(),
        }
    }

    pub fn default_local() -> Self {
        let url = std::env::var("AION_LLM_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string());
        let model =
            std::env::var("AION_EMBED_MODEL").unwrap_or_else(|_| DEFAULT_EMBED_MODEL.to_string());
        Self::new(url, model)
    }

    /// Nombre del modelo de embeddings en uso (para marcar la memoria y detectar
    /// cuándo hay que reindexar tras un cambio de modelo).
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Devuelve el embedding de un texto.
    pub async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        let body = serde_json::json!({ "model": self.model, "input": text });
        let resp = self
            .http
            .post(format!("{}/v1/embeddings", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|e| AionError::Memory(format!("petición de embedding falló: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let detail: String = resp
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            return Err(AionError::Memory(format!(
                "MTPLX embeddings devolvió {status}: {detail}"
            )));
        }
        let parsed: EmbeddingResponse = resp
            .json()
            .await
            .map_err(|e| AionError::Memory(format!("respuesta de embedding inválida: {e}")))?;
        parsed
            .data
            .into_iter()
            .next()
            .map(|d| d.embedding)
            .ok_or_else(|| AionError::Memory("respuesta de embedding vacía".into()))
    }
}

/// LocalEmbedder es UNA implementación del trait [`aion_kernel::Embedder`]. Así la
/// memoria depende del trait, no del runtime: un embedder MLX/Candle u otro puede sustituirlo
/// sin tocar `VectorMemory`. Delega en los métodos inherentes (que siguen disponibles para
/// los llamadores directos).
#[async_trait::async_trait]
impl aion_kernel::Embedder for LocalEmbedder {
    async fn embed(&self, text: &str) -> Result<Vec<f32>> {
        LocalEmbedder::embed(self, text).await
    }
    fn model(&self) -> &str {
        LocalEmbedder::model(self)
    }
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    embedding: Vec<f32>,
}
