//! Implementación de [`LlmEngine`] sobre **MTPLX** (MLX + multi-token prediction, Apple Silicon).
//!
//! MTPLX sirve una API OpenAI-compatible (`/v1/chat/completions`, `/v1/embeddings`,
//! `/v1/models`, `/health`) en `127.0.0.1:8000` por defecto. Sustituye a Ollama como runtime
//! local de AION. El modelo por defecto es Inkling 2 Mini Uncensored (pack MTPLX 4-bit, con
//! visión), así que el mismo motor cubre chat, razonamiento y visión.
//!
//! El razonamiento llega separado en `reasoning_content` (o `reasoning`) del delta, igual que
//! el `thinking` de Ollama, y se emite como [`StreamChunk::Thinking`].

use aion_kernel::traits::{GenerateRequest, LlmEngine, StreamChunk};
use aion_kernel::types::{Message, Role};
use aion_kernel::{AionError, Result};
use async_trait::async_trait;
use futures_util::StreamExt;

/// URL por defecto del servidor MTPLX (sin `/v1`).
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8000";
/// Modelo de chat por defecto: id del repo de Hugging Face (MTPLX lo sirve con ese mismo id).
pub const DEFAULT_MODEL: &str = "munaikh/Inkling-2-Mini-Uncensored-AtomicChat-MTPLX-4bit";

/// Motor LLM que habla con un servidor MTPLX local.
pub struct MtplxEngine {
    base_url: String,
    model: String,
    id: String,
    http: reqwest::Client,
    /// Penalización de repetición opcional (anti-bucle en respuestas cortas de voz).
    repetition_penalty: Option<f32>,
    top_p: Option<f32>,
    /// Prioridad frente a otras peticiones al MISMO runtime (MTPLX atiende de una en una).
    priority: Priority,
}

/// Prioridad de una petición al runtime local.
///
/// MTPLX sirve un solo modelo y procesa las peticiones en serie: un lazo autónomo de AION
/// (diario, intenciones, reflexión…) con un prompt de miles de tokens deja en cola el mensaje
/// del usuario durante decenas de segundos. Las peticiones `Background` ceden: esperan a que no
/// haya ninguna `Foreground` en curso y, si llega una mientras generan, se CANCELAN (se suelta
/// la conexión de streaming y MTPLX deja de generar) y devuelven [`PREEMPTED`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Interactivo (chat, agente, visión): nunca espera a trabajo de fondo.
    Foreground,
    /// Trabajo autónomo: cede ante cualquier petición interactiva.
    Background,
}

/// Error con el que termina una petición de fondo interrumpida por una interactiva.
pub const PREEMPTED: &str = "petición de fondo cedida al chat (prioridad interactiva)";

static FG_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static FG_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn fg_notify() -> &'static tokio::sync::Notify {
    static N: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// Marca una petición interactiva en curso mientras vive; al entrar interrumpe las de fondo.
struct ForegroundGuard;

impl ForegroundGuard {
    fn enter() -> Self {
        use std::sync::atomic::Ordering::SeqCst;
        FG_ACTIVE.fetch_add(1, SeqCst);
        FG_EPOCH.fetch_add(1, SeqCst);
        fg_notify().notify_waiters();
        ForegroundGuard
    }
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        FG_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// ¿Hay alguna petición interactiva en curso?
pub fn foreground_busy() -> bool {
    FG_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// Espera a que no haya peticiones interactivas en curso.
async fn wait_foreground_idle() {
    while foreground_busy() {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Se resuelve en cuanto empieza una petición interactiva posterior a `epoch`.
async fn preempted_since(epoch: u64) {
    loop {
        let notified = fg_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if FG_EPOCH.load(std::sync::atomic::Ordering::SeqCst) != epoch {
            return;
        }
        notified.await;
    }
}

impl MtplxEngine {
    /// Crea un motor con base_url (sin `/v1`) y modelo explícitos.
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        let base_url = base_url.trim_end_matches("/v1").to_string();
        let model = model.into();
        // FIABILIDAD: timeouts. Si el runtime se cuelga, la petición no debe bloquear la cola
        // para siempre. `read_timeout` corta si NO llegan bytes en 120 s (el streaming normal
        // fluye token a token, así que no lo afecta).
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .read_timeout(std::time::Duration::from_secs(120))
            .build()
            .unwrap_or_default();
        Self {
            id: format!("mtplx:{model}"),
            base_url,
            model,
            http,
            repetition_penalty: None,
            top_p: None,
            priority: Priority::Foreground,
        }
    }

    /// URL del runtime local: `AION_LLM_URL` si está definida, si no `127.0.0.1:8000`.
    pub fn base_url_from_env() -> String {
        std::env::var("AION_LLM_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
    }

    /// Modelo local servido: `AION_LOCAL_MODEL` (lo fija aion-core desde la config del
    /// proveedor al arrancar / al cambiar de modelo) o Inkling por defecto.
    pub fn local_model_from_env() -> String {
        std::env::var("AION_LOCAL_MODEL")
            .ok()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_MODEL.to_string())
    }

    /// Motor con los valores por defecto de AION (URL + modelo local configurables).
    pub fn default_local() -> Self {
        Self::new(Self::base_url_from_env(), Self::local_model_from_env())
    }

    /// Marca el motor como trabajo de FONDO: cede ante el chat (ver [`Priority`]).
    pub fn background(mut self) -> Self {
        self.priority = Priority::Background;
        self
    }

    /// Fija penalización de repetición + top_p (p. ej. para el modo voz).
    pub fn with_sampling(mut self, repetition_penalty: f32, top_p: f32) -> Self {
        self.repetition_penalty = Some(repetition_penalty);
        self.top_p = Some(top_p);
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}/v1/{path}", self.base_url)
    }

    /// Precarga el modelo (warmup) para que el PRIMER mensaje no pague la carga.
    pub async fn warmup(&self) {
        let body = serde_json::json!({
            "model": self.model,
            "messages": [{ "role": "user", "content": "ok" }],
            "stream": false,
            "max_tokens": 1,
            "chat_template_kwargs": thinking_kwargs(false),
        });
        let _ = self
            .http
            .post(self.url("chat/completions"))
            .json(&body)
            .send()
            .await;
    }

    /// ¿Está el modelo servido por MTPLX? (`/v1/models` lista el modelo cargado).
    pub async fn model_ready(&self) -> bool {
        let Ok(resp) = self.http.get(self.url("models")).send().await else {
            return false;
        };
        let Ok(text) = resp.text().await else {
            return false;
        };
        text.contains(&format!("\"{}\"", self.model))
    }

    pub(crate) fn build_body(&self, req: &GenerateRequest, stream: bool) -> serde_json::Value {
        let messages: Vec<_> = req
            .messages
            .iter()
            .map(|m| serde_json::json!({ "role": role_str(m.role), "content": m.content }))
            .collect();
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "stream": stream,
            // Razonamiento on/off por petición (plantillas tipo Qwen/Inkling).
            "chat_template_kwargs": thinking_kwargs(req.think),
        });
        let obj = body.as_object_mut().expect("body es objeto");
        if let Some(t) = req.temperature {
            obj.insert("temperature".into(), t.into());
        }
        if let Some(m) = req.max_tokens {
            obj.insert("max_tokens".into(), m.into());
        }
        if let Some(rp) = self.repetition_penalty {
            obj.insert("repetition_penalty".into(), rp.into());
        }
        if let Some(tp) = self.top_p {
            obj.insert("top_p".into(), tp.into());
        }
        if stream {
            obj.insert(
                "stream_options".into(),
                serde_json::json!({ "include_usage": true }),
            );
        }
        body
    }

    /// Genera a partir de un prompt + una imagen (base64, sin prefijo `data:`) — visión.
    pub async fn generate_with_image(&self, prompt: &str, image_b64: &str) -> Result<Message> {
        let mime = sniff_mime(image_b64);
        let body = serde_json::json!({
            "model": self.model,
            "stream": false,
            "chat_template_kwargs": thinking_kwargs(false),
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": prompt },
                    { "type": "image_url",
                      "image_url": { "url": format!("data:{mime};base64,{image_b64}") } }
                ]
            }],
        });
        let resp = self
            .http
            .post(self.url("chat/completions"))
            .json(&body)
            .send()
            .await
            .map_err(|e| AionError::Llm(format!("petición a MTPLX falló: {e}")))?;
        if !resp.status().is_success() {
            return Err(mtplx_failure(&self.model, resp).await);
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| AionError::Llm(format!("respuesta inválida de MTPLX: {e}")))?;
        Ok(Message {
            role: Role::Assistant,
            content: v["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            thinking: None,
        })
    }
}

/// Variables de plantilla que encienden/apagan el razonamiento. Cada familia usa la suya:
/// Qwen lee `enable_thinking`; Inkling lee `reasoning_effort` (por defecto 0,9 = razona a
/// fondo SIEMPRE, también ante un «hola»). Jinja ignora las que una plantilla no usa.
fn thinking_kwargs(think: bool) -> serde_json::Value {
    serde_json::json!({
        "enable_thinking": think,
        "reasoning_effort": if think { "medium" } else { "none" },
    })
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// Deduce el MIME de una imagen base64 por su cabecera (PNG/JPEG/GIF/WebP); JPEG por defecto.
fn sniff_mime(b64: &str) -> &'static str {
    if b64.starts_with("iVBOR") {
        "image/png"
    } else if b64.starts_with("R0lG") {
        "image/gif"
    } else if b64.starts_with("UklG") {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

/// Texto de razonamiento de un mensaje/delta: MTPLX usa `reasoning_content` (estilo vLLM) y
/// algunos parsers `reasoning`.
fn reasoning_of(v: &serde_json::Value) -> Option<&str> {
    v["reasoning_content"]
        .as_str()
        .or_else(|| v["reasoning"].as_str())
        .filter(|s| !s.is_empty())
}

/// Error que MTPLX incrusta en un chunk de stream (o en una respuesta 200). `None` si no hay.
fn stream_error(v: &serde_json::Value) -> Option<String> {
    let err = &v["error"];
    let finished_in_error = v["choices"][0]["finish_reason"].as_str() == Some("error");
    if err.is_null() && !finished_in_error {
        return None;
    }
    let code = err["code"].as_str().unwrap_or("");
    let msg = err["message"].as_str().unwrap_or("error desconocido");
    Some(if code == "insufficient_memory" {
        "MTPLX no tiene memoria libre para generar: cierra apps pesadas (o la VM de Docker/Colima) \
         y vuelve a intentarlo."
            .to_string()
    } else {
        let detail: String = msg.chars().take(240).collect();
        format!("MTPLX falló al generar: {detail}")
    })
}

/// Error HTTP de MTPLX → mensaje claro y accionable.
async fn mtplx_failure(model: &str, resp: reqwest::Response) -> AionError {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let low = body.to_lowercase();
    let msg = if status.as_u16() == 404
        || low.contains("not found")
        || low.contains("unknown model")
    {
        format!(
            "MTPLX no está sirviendo el modelo «{model}». Descárgalo con `hf download {model}` y \
             reinicia AION (o elige otro modelo en Ajustes)."
        )
    } else if low.contains("memory") || low.contains("fit") {
        format!("el modelo «{model}» no cabe en la memoria de este equipo. Elige uno más pequeño.")
    } else if !body.trim().is_empty() {
        let detail: String = body.trim().chars().take(200).collect();
        format!("MTPLX devolvió {status}: {detail}")
    } else {
        format!("MTPLX devolvió {status}. ¿Está `mtplx serve` corriendo con «{model}»?")
    };
    AionError::Llm(msg)
}

impl MtplxEngine {
    async fn generate_raw(&self, req: GenerateRequest) -> Result<Message> {
        let resp = self
            .http
            .post(self.url("chat/completions"))
            .json(&self.build_body(&req, false))
            .send()
            .await
            .map_err(|e| AionError::Llm(format!("petición a MTPLX falló: {e}")))?;
        if !resp.status().is_success() {
            return Err(mtplx_failure(&self.model, resp).await);
        }
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| AionError::Llm(format!("respuesta inválida de MTPLX: {e}")))?;
        if let Some(err) = stream_error(&v) {
            return Err(AionError::Llm(err));
        }
        let msg = &v["choices"][0]["message"];
        Ok(Message {
            role: Role::Assistant,
            content: msg["content"].as_str().unwrap_or("").to_string(),
            thinking: reasoning_of(msg).map(str::to_string),
        })
    }

    async fn generate_stream_raw(
        &self,
        req: GenerateRequest,
        mut on_chunk: Box<dyn FnMut(StreamChunk) + Send>,
    ) -> Result<()> {
        let resp = self
            .http
            .post(self.url("chat/completions"))
            .json(&self.build_body(&req, true))
            .send()
            .await
            .map_err(|e| AionError::Llm(format!("petición a MTPLX falló: {e}")))?;
        if !resp.status().is_success() {
            return Err(mtplx_failure(&self.model, resp).await);
        }

        let started = std::time::Instant::now();
        let mut ttft_ms: Option<u128> = None;
        let mut first_token_at: Option<std::time::Instant> = None;
        let mut tokens = 0u32;
        let mut usage_tokens: Option<u32> = None;
        let mut stream = resp.bytes_stream();
        // Búfer de BYTES: no corromper multibyte partido entre chunks (ver `crate::take_line`).
        let mut buf: Vec<u8> = Vec::new();
        let finish = |tokens: u32,
                      usage: Option<u32>,
                      first: Option<std::time::Instant>,
                      ttft: Option<u128>,
                      on_chunk: &mut Box<dyn FnMut(StreamChunk) + Send>| {
            let n = usage.unwrap_or(tokens);
            let tps = first
                .map(|t| t.elapsed().as_secs_f32())
                .filter(|s| *s > 0.0)
                .map(|s| n as f32 / s)
                .unwrap_or(0.0);
            tracing::info!(
                ttft_ms = ttft.unwrap_or(0) as u64,
                gen_tokens = n,
                gen_tps = tps,
                "métricas LLM (MTPLX)"
            );
            on_chunk(StreamChunk::Done {
                tokens: n,
                tokens_per_sec: tps,
            });
        };
        while let Some(item) = stream.next().await {
            let bytes = item.map_err(|e| AionError::Llm(format!("error de stream: {e}")))?;
            buf.extend_from_slice(&bytes);
            while let Some(line) = crate::take_line(&mut buf) {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    finish(tokens, usage_tokens, first_token_at, ttft_ms, &mut on_chunk);
                    return Ok(());
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                    continue;
                };
                // MTPLX informa los fallos DENTRO del stream (HTTP 200 + `error` y
                // finish_reason "error"), p. ej. memoria insuficiente: es un error, no una
                // respuesta vacía.
                if let Some(err) = stream_error(&v) {
                    return Err(AionError::Llm(err));
                }
                if let Some(n) = v["usage"]["completion_tokens"].as_u64() {
                    usage_tokens = Some(n as u32);
                }
                let delta = &v["choices"][0]["delta"];
                if let Some(t) = reasoning_of(delta) {
                    ttft_ms.get_or_insert_with(|| started.elapsed().as_millis());
                    first_token_at.get_or_insert_with(std::time::Instant::now);
                    tokens += 1;
                    on_chunk(StreamChunk::Thinking {
                        text: t.to_string(),
                    });
                }
                if let Some(t) = delta["content"].as_str().filter(|s| !s.is_empty()) {
                    ttft_ms.get_or_insert_with(|| started.elapsed().as_millis());
                    first_token_at.get_or_insert_with(std::time::Instant::now);
                    tokens += 1;
                    on_chunk(StreamChunk::Answer {
                        text: t.to_string(),
                    });
                }
            }
        }
        finish(tokens, usage_tokens, first_token_at, ttft_ms, &mut on_chunk);
        Ok(())
    }

    /// Genera por streaming y devuelve el mensaje completo (respuesta + razonamiento).
    async fn collect_stream(&self, req: GenerateRequest) -> Result<Message> {
        let acc = std::sync::Arc::new(std::sync::Mutex::new((String::new(), String::new())));
        let acc2 = acc.clone();
        self.generate_stream_raw(
            req,
            Box::new(move |chunk| {
                let mut a = acc2.lock().unwrap_or_else(|e| e.into_inner());
                match chunk {
                    StreamChunk::Answer { text } => a.0.push_str(&text),
                    StreamChunk::Thinking { text } => a.1.push_str(&text),
                    StreamChunk::Done { .. } => {}
                }
            }),
        )
        .await?;
        let (content, thinking) =
            std::mem::take(&mut *acc.lock().unwrap_or_else(|e| e.into_inner()));
        Ok(Message {
            role: Role::Assistant,
            content,
            thinking: (!thinking.is_empty()).then_some(thinking),
        })
    }
}

#[async_trait]
impl LlmEngine for MtplxEngine {
    fn id(&self) -> &str {
        &self.id
    }

    async fn generate(&self, req: GenerateRequest) -> Result<Message> {
        match self.priority {
            Priority::Foreground => {
                let _fg = ForegroundGuard::enter();
                self.generate_raw(req).await
            }
            Priority::Background => {
                wait_foreground_idle().await;
                let epoch = FG_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
                tokio::select! {
                    // En STREAMING: si se cancela, soltar la conexión hace que MTPLX deje de
                    // generar (una petición no-streaming seguiría ocupándolo hasta terminar).
                    r = self.collect_stream(req) => r,
                    _ = preempted_since(epoch) => Err(AionError::Llm(PREEMPTED.into())),
                }
            }
        }
    }

    async fn generate_stream(
        &self,
        req: GenerateRequest,
        on_chunk: Box<dyn FnMut(StreamChunk) + Send>,
    ) -> Result<()> {
        match self.priority {
            Priority::Foreground => {
                let _fg = ForegroundGuard::enter();
                self.generate_stream_raw(req, on_chunk).await
            }
            Priority::Background => {
                wait_foreground_idle().await;
                let epoch = FG_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
                tokio::select! {
                    r = self.generate_stream_raw(req, on_chunk) => r,
                    _ = preempted_since(epoch) => Err(AionError::Llm(PREEMPTED.into())),
                }
            }
        }
    }

    async fn health(&self) -> Result<()> {
        let resp = self
            .http
            .get(format!("{}/health", self.base_url))
            .send()
            .await
            .map_err(|e| AionError::Llm(format!("MTPLX no responde: {e}")))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(AionError::Llm(format!(
                "MTPLX no saludable: {}",
                resp.status()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_id_includes_model() {
        let e = MtplxEngine::new("http://127.0.0.1:8000", "org/modelo");
        assert_eq!(e.id(), "mtplx:org/modelo");
    }

    #[test]
    fn base_url_strips_v1_suffix() {
        let e = MtplxEngine::new("http://127.0.0.1:8000/v1/", "m");
        assert_eq!(e.url("models"), "http://127.0.0.1:8000/v1/models");
    }

    #[test]
    fn body_carries_think_and_sampling() {
        let e = MtplxEngine::new("http://x", "m").with_sampling(1.1, 0.9);
        let req = GenerateRequest {
            messages: vec![Message::user("hola")],
            think: true,
            temperature: Some(0.7),
            max_tokens: Some(32),
        };
        let body = e.build_body(&req, true);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(body["chat_template_kwargs"]["reasoning_effort"], "medium");
        let quiet = e.build_body(
            &GenerateRequest {
                messages: vec![Message::user("hola")],
                think: false,
                temperature: None,
                max_tokens: None,
            },
            false,
        );
        assert_eq!(quiet["chat_template_kwargs"]["reasoning_effort"], "none");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 32);
        assert!((body["temperature"].as_f64().unwrap() - 0.7).abs() < 1e-6);
        assert!((body["repetition_penalty"].as_f64().unwrap() - 1.1).abs() < 1e-6);
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn reasoning_field_variants() {
        let a = serde_json::json!({ "reasoning_content": "pienso" });
        let b = serde_json::json!({ "reasoning": "pienso" });
        let c = serde_json::json!({ "content": "hola" });
        assert_eq!(reasoning_of(&a), Some("pienso"));
        assert_eq!(reasoning_of(&b), Some("pienso"));
        assert_eq!(reasoning_of(&c), None);
    }

    #[test]
    fn stream_errors_are_detected() {
        let oom = serde_json::json!({
            "choices": [{ "delta": {}, "finish_reason": "error" }],
            "error": { "code": "insufficient_memory", "message": "insufficient memory: ..." }
        });
        assert!(stream_error(&oom).unwrap().contains("memoria"));
        let ok = serde_json::json!({ "choices": [{ "delta": { "content": "hola" } }] });
        assert!(stream_error(&ok).is_none());
    }

    #[tokio::test]
    async fn foreground_preempts_background() {
        let epoch = FG_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
        let waiter = tokio::spawn(preempted_since(epoch));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "sin chat no hay cesión");
        {
            let _fg = ForegroundGuard::enter();
            assert!(foreground_busy());
            tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("el fondo debe enterarse de que llegó el chat")
                .unwrap();
        }
        assert!(!foreground_busy());
        // Una espera iniciada DESPUÉS del chat no se dispara por ese chat ya pasado.
        let now = FG_EPOCH.load(std::sync::atomic::Ordering::SeqCst);
        let later = tokio::spawn(preempted_since(now));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!later.is_finished());
        later.abort();
    }

    #[test]
    fn mime_sniffing() {
        assert_eq!(sniff_mime("iVBORw0KGgo"), "image/png");
        assert_eq!(sniff_mime("/9j/4AAQ"), "image/jpeg");
    }
}
