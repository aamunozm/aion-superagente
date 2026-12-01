//! **Arranque y supervisión del runtime LOCAL MTPLX.**
//!
//! MTPLX (MLX + multi-token prediction, Apple Silicon) sustituye a Ollama. Sirve en un solo
//! proceso el modelo de chat (Inkling 2 Mini Uncensored, texto + visión) y el de embeddings
//! (Qwen3-Embedding), con API OpenAI-compatible en `127.0.0.1:8000`.
//!
//! **Idempotente y respetuoso**: si ya hay un MTPLX respondiendo (la app de escritorio de
//! MTPLX o un `mtplx serve` del usuario), lo reutiliza; solo si NO hay, lanza `mtplx serve`
//! como hijo y lo termina al cerrar AION limpiamente. *Fail-open*: si no encuentra el
//! binario o no arranca a tiempo, AION sigue sirviendo y lo que dependa del modelo degrada.
//!
//! Binario: `AION_MTPLX_BIN` → `/opt/homebrew/bin/mtplx` → `/usr/local/bin/mtplx` → `mtplx`
//! del PATH. Se instala con `brew install youssofal/mtplx/mtplx`.

use crate::local_runtime::LocalRuntime;
use async_trait::async_trait;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Implementación de [`LocalRuntime`] para MTPLX.
pub struct MtplxRuntime;

#[async_trait]
impl LocalRuntime for MtplxRuntime {
    fn name(&self) -> &'static str {
        "mtplx"
    }
    async fn ensure_running(&self) -> bool {
        ensure_running().await
    }
    fn shutdown(&self) {
        shutdown()
    }
}

/// El hijo que LANZAMOS nosotros (si lo hicimos). Solo a este lo terminamos al cerrar.
static SPAWNED: Mutex<Option<Child>> = Mutex::new(None);

fn pid_file() -> std::path::PathBuf {
    crate::app_data_dir().join("mtplx.pid")
}

/// URL base del runtime (sin `/v1`).
pub(crate) fn base_url() -> String {
    aion_llm::MtplxEngine::base_url_from_env()
}

/// Puerto de la URL base (para `mtplx serve --port`).
fn port() -> String {
    base_url()
        .rsplit(':')
        .next()
        .map(|p| p.trim_end_matches('/').to_string())
        .filter(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
        .unwrap_or_else(|| "8000".to_string())
}

/// Modelo de chat a servir: el local configurado en el proveedor (o el de por defecto).
pub(crate) fn chat_model() -> String {
    crate::provider::local_chat_model(&crate::provider::load())
}

/// Modelo de embeddings a servir (mismo que usa `LocalEmbedder`).
pub(crate) fn embed_model() -> String {
    aion_memory::LocalEmbedder::default_local()
        .model()
        .to_string()
}

/// Resuelve el binario `mtplx`.
pub(crate) fn binary() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("AION_MTPLX_BIN") {
        let pb = std::path::PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    for known in ["/opt/homebrew/bin/mtplx", "/usr/local/bin/mtplx"] {
        let pb = std::path::PathBuf::from(known);
        if pb.exists() {
            return pb;
        }
    }
    std::path::PathBuf::from("mtplx")
}

/// ¿Responde ya un servidor MTPLX?
async fn is_up() -> bool {
    reqwest::Client::new()
        .get(format!("{}/health", base_url()))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

/// Argumentos de `mtplx serve` para el chat + embeddings de AION. El id servido es el mismo
/// id de repo que guarda la config (así `model` de cada petición coincide sin traducir).
pub(crate) fn serve_args(chat: &str, embed: &str, port: &str) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "serve".into(),
        "--model".into(),
        chat.into(),
        "--model-id".into(),
        chat.into(),
        "--embedding-model".into(),
        format!("{embed}={embed}"),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.into(),
        // Solo escucha en loopback; la API de AION (:8765) es la que lleva auth.
        "--no-auth".into(),
        "--no-stats-footer".into(),
        "--yes".into(),
    ];
    // SIN swap por defecto: MTPLX rechaza la petición antes que llevar el Mac a thrashing.
    // Con --allow-swap por defecto, un modelo de 17 GB en un Mac de 32 GB provocó un reinicio
    // de la sesión de macOS (WindowServer) por presión de memoria (dic-2026). Solo se activa a
    // propósito con `AION_MTPLX_ALLOW_SWAP`, bajo tu responsabilidad.
    if std::env::var("AION_MTPLX_ALLOW_SWAP").is_ok() {
        a.push("--allow-swap".into());
    }
    // VENTANA DE CONTEXTO acotada (16k por defecto; `AION_MTPLX_CONTEXT`). Sin ella MTPLX planifica
    // para la ventana completa del modelo (1M en Inkling): el plan de memoria queda
    // «OVERCOMMITTED» y, bajo presión, MTPLX tira su caché de prefijos en cada petición → cada
    // mensaje vuelve a procesar ~5k tokens (medido: 17,7 s). Con 16k la caché funciona y un
    // turno con el mismo sistema baja a ~3,6 s. Los prompts de AION rondan los 5-6k tokens.
    let ctx = std::env::var("AION_MTPLX_CONTEXT")
        .ok()
        .filter(|v| v.parse::<u32>().is_ok())
        .unwrap_or_else(|| "16384".into());
    a.extend(["--context-window".into(), ctx]);
    // Caché KV cuantizada: SOLO a petición (`AION_MTPLX_KV_QUANT=q8|q4`). Inkling no la soporta
    // (MTPLX la ignora con un aviso), así que no se activa por defecto.
    if let Ok(kv) = std::env::var("AION_MTPLX_KV_QUANT") {
        if matches!(kv.as_str(), "q8" | "q4") {
            a.extend(["--kv-quant".into(), kv]);
        }
    }
    // Los packs MTPLX traen cabezas MTP; los MLX genéricos solo corren en AR.
    if std::env::var("AION_MTPLX_NO_MTP").is_ok() {
        a.extend(["--no-mtp".into(), "--generation-mode".into(), "ar".into()]);
    }
    a
}

const GIB: u64 = 1 << 30;

/// Ajustes de memoria de MTPLX para Macs justos (≤ 48 GB), medidos en un M-series de 32 GB con
/// Inkling (17 GB fijados en RAM):
/// - `MTPLX_SYSTEM_MEMORY_SHED_FLOOR_BYTES` = 1,5 GiB. MTPLX exige por defecto el DOBLE de su suelo
///   de aborto (memoria fijada / 16 ≈ 1,4 GB → ~2,75 GB libres) para admitir una petición: con un
///   modelo de 17 GB eso rechazaba casi todo. El suelo de ABORTO (la protección real contra el
///   colapso) no se toca: si la memoria baja de ahí durante el prefill, MTPLX sigue abortando.
/// - `MTPLX_SESSION_BANK_MAX_BYTES` = 2 GiB. La caché de prefijos (7 GB por defecto) se comía ese
///   margen y hacía fallar el turno siguiente. 2 GiB caben de sobra para el prefijo de AION.
///
/// Resultado: primer turno ~19 s en frío, siguientes ~1,6-1,9 s (5.120 tokens reutilizados), sin
/// rechazos y sin swap. Variables ya definidas por el usuario mandan; `AION_MTPLX_SHED_FLOOR_GB`
/// y `AION_MTPLX_SESSION_BANK_GB` ajustan los valores.
pub(crate) fn memory_env(ram_gb: f64) -> Vec<(String, String)> {
    if ram_gb <= 0.0 || ram_gb > 48.0 {
        return Vec::new();
    }
    let gib = |var: &str, default: f64| -> String {
        let v = std::env::var(var)
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(default);
        ((v * GIB as f64) as u64).to_string()
    };
    let mut out = Vec::new();
    if std::env::var("MTPLX_SYSTEM_MEMORY_SHED_FLOOR_BYTES").is_err() {
        out.push((
            "MTPLX_SYSTEM_MEMORY_SHED_FLOOR_BYTES".into(),
            gib("AION_MTPLX_SHED_FLOOR_GB", 1.5),
        ));
    }
    if std::env::var("MTPLX_SESSION_BANK_MAX_BYTES").is_err() {
        out.push((
            "MTPLX_SESSION_BANK_MAX_BYTES".into(),
            gib("AION_MTPLX_SESSION_BANK_GB", 2.0),
        ));
    }
    out
}

/// Asegura que haya un MTPLX escuchando. Idempotente. Devuelve `true` si quedó disponible.
async fn ensure_running() -> bool {
    if is_up().await {
        tracing::debug!("MTPLX ya responde — reutilizo el servidor existente");
        return true;
    }
    let bin = binary();
    let args = serve_args(&chat_model(), &embed_model(), &port());
    tracing::info!(bin = %bin.display(), ?args, "lanzando MTPLX");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::app_data_dir().join("mtplx.log"));
    let mut cmd = Command::new(&bin);
    cmd.args(&args);
    let ram_gb = crate::onboarding::scan().ram_gb;
    for (k, v) in memory_env(ram_gb) {
        tracing::info!(var = %k, valor = %v, ram_gb, "MTPLX: ajuste de memoria para Mac justo");
        cmd.env(k, v);
    }
    match log {
        Ok(f) => {
            let f2 = f.try_clone().ok();
            cmd.stdout(f);
            match f2 {
                Some(f2) => cmd.stderr(f2),
                None => cmd.stderr(std::process::Stdio::null()),
            };
        }
        Err(_) => {
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
    }
    match cmd.spawn() {
        Ok(child) => {
            // PID apuntado: el shell de escritorio lo termina al salir aunque este proceso
            // muera sin apagado limpio (los sidecars Tauri se matan con SIGKILL).
            let _ = std::fs::write(pid_file(), child.id().to_string());
            *SPAWNED.lock().unwrap_or_else(|e| e.into_inner()) = Some(child)
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                "no pude lanzar MTPLX (¿instalado? `brew install youssofal/mtplx/mtplx`)"
            );
            return false;
        }
    }
    // Cargar ~17 GB de pesos tarda: health-check hasta 3 min.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(180) {
        if is_up().await {
            tracing::info!("MTPLX arriba y respondiendo");
            return true;
        }
        // Si el hijo murió (p. ej. memoria insuficiente), no esperes en vano.
        if let Some(child) = SPAWNED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                tracing::error!(%status, "MTPLX terminó al arrancar; ver mtplx.log");
                return false;
            }
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    tracing::error!("MTPLX no respondió en 180 s; ver mtplx.log");
    false
}

/// Termina el MTPLX que lanzamos NOSOTROS (si lo hicimos). Uno externo no se toca.
fn shutdown() {
    if let Some(mut child) = SPAWNED.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(pid_file());
        tracing::info!("MTPLX detenido (lo habíamos lanzado nosotros)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_env_only_on_tight_macs() {
        assert!(
            memory_env(64.0).is_empty(),
            "un Mac holgado usa los valores de MTPLX"
        );
        assert!(
            memory_env(0.0).is_empty(),
            "sin lectura de RAM no se toca nada"
        );
        let env = memory_env(32.0);
        if std::env::var("MTPLX_SYSTEM_MEMORY_SHED_FLOOR_BYTES").is_err()
            && std::env::var("AION_MTPLX_SHED_FLOOR_GB").is_err()
        {
            assert!(env.contains(&(
                "MTPLX_SYSTEM_MEMORY_SHED_FLOOR_BYTES".to_string(),
                (3 * GIB / 2).to_string()
            )));
        }
        if std::env::var("MTPLX_SESSION_BANK_MAX_BYTES").is_err()
            && std::env::var("AION_MTPLX_SESSION_BANK_GB").is_err()
        {
            assert!(env.contains(&(
                "MTPLX_SESSION_BANK_MAX_BYTES".to_string(),
                (2 * GIB).to_string()
            )));
        }
    }

    #[test]
    fn serve_args_serve_chat_and_embeddings_on_loopback() {
        let a = serve_args("org/chat", "org/emb", "8000");
        let s = a.join(" ");
        assert!(s.starts_with("serve --model org/chat --model-id org/chat"));
        assert!(s.contains("--embedding-model org/emb=org/emb"));
        assert!(s.contains("--host 127.0.0.1 --port 8000"));
        assert!(s.contains("--no-auth"));
        if std::env::var("AION_MTPLX_ALLOW_SWAP").is_err() {
            assert!(!s.contains("--allow-swap"), "el swap debe ser opt-in");
        }
        if std::env::var("AION_MTPLX_CONTEXT").is_err() {
            assert!(s.contains("--context-window 16384"));
        }
        if std::env::var("AION_MTPLX_KV_QUANT").is_err() {
            assert!(
                !s.contains("--kv-quant"),
                "la caché KV cuantizada es opt-in"
            );
        }
    }
}
