//! Configuración del proveedor de LLM elegido en el onboarding: modelo LOCAL
//! (MTPLX) o una API externa OpenAI-compatible (OpenRouter, Groq, Google…).
//! Persistido en el directorio de datos para que la elección sobreviva.
//!
//! `model`/`base_url`/`api_key` describen el motor ACTIVO (lo que lee `build_engine`
//! y el resto del sistema). Además recordamos `local_model` y `ext_model` para poder
//! ALTERNAR local↔API desde el chat sin perder la otra configuración: las credenciales
//! externas se conservan aunque el motor activo sea local (`build_engine` las ignora
//! mientras `kind == "local"`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// "local" (MTPLX) o "external" (API OpenAI-compatible).
    pub kind: String,
    /// Modelo del motor ACTIVO: id de repo HF para MTPLX (p. ej.
    /// "munaikh/Inkling-2-Mini-Uncensored-AtomicChat-MTPLX-4bit") o el de la API externa.
    pub model: String,
    /// Base URL para API externa (p. ej. https://api.deepseek.com).
    #[serde(default)]
    pub base_url: String,
    /// API key para la API externa (se guarda local, 0600).
    #[serde(default)]
    pub api_key: String,
    /// Último modelo LOCAL usado (recordado para alternar de vuelta a MTPLX).
    #[serde(default)]
    pub local_model: String,
    /// Último modelo EXTERNO usado (recordado para alternar de vuelta a la API).
    #[serde(default)]
    pub ext_model: String,
    /// Modelo LOCAL ligero, OPCIONAL, para tareas de FONDO (traducción del puente MCP,
    /// resúmenes, extracción de lecciones). Independiente del modelo de chat: en un equipo
    /// potente puedes chatear con uno grande y hacer el trabajo de fondo con uno de 1-3B;
    /// en uno modesto, todo ligero. Vacío → las tareas de fondo usan `local_model`.
    #[serde(default)]
    pub utility_model: String,
    /// Modelo LOCAL especializado en TRADUCCIÓN, OPCIONAL (p. ej. "translategemma:12b" o
    /// "gemmax2"). Solo lo usa la compactación ES/IT→EN del puente MCP (`mcp_compact`). Un
    /// modelo afinado para traducción interpreta mejor la INTENCIÓN que el genérico (ver
    /// auditoría de interpretación). Vacío → cae a `utility_model`/`local_model`. El override
    /// por env `AION_TRANSLATION_MODEL` tiene prioridad (para probar sin tocar el archivo).
    #[serde(default)]
    pub translation_model: String,
    /// Runtime de inferencia LOCAL: "mtplx" (por defecto). Costura para futuros motores.
    /// Vacío se trata como "mtplx". Ver crate::local_runtime.
    #[serde(default)]
    pub runtime: String,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: "local".into(),
            model: aion_llm::MTPLX_DEFAULT_MODEL.into(),
            base_url: String::new(),
            api_key: String::new(),
            local_model: aion_llm::MTPLX_DEFAULT_MODEL.into(),
            ext_model: String::new(),
            utility_model: String::new(),
            translation_model: String::new(),
            runtime: "mtplx".into(),
        }
    }
}

impl ProviderConfig {
    /// ¿Hay una API externa configurada (recordada), aunque el motor activo sea local?
    pub fn has_external(&self) -> bool {
        !self.base_url.is_empty() && !self.api_key.is_empty() && !self.ext_model.is_empty()
    }
    /// ¿Hay un modelo local recordado al que volver?
    pub fn has_local(&self) -> bool {
        !self.local_model.is_empty()
    }
    /// Modelo LOCAL para tareas de fondo: el utilitario ligero si está configurado, si no
    /// el local normal. Cadena vacía si no hay ninguno (las tareas de fondo se saltan).
    #[allow(dead_code)] // usado por el puente MCP (traducción) cuando está activo
    pub fn background_model(&self) -> String {
        let util = self.utility_model.trim();
        if !util.is_empty() {
            return util.to_string();
        }
        self.local_model.trim().to_string()
    }

    /// Modelo LOCAL para TRADUCIR (puente MCP). Prioridad: env `AION_TRANSLATION_MODEL` >
    /// `translation_model` configurado > `background_model()`. Así un traductor especializado
    /// (TranslateGemma/GemmaX2) es un cambio de CONFIG, no de código, con fallback seguro: si
    /// no hay nada especializado, traduce con el de fondo de siempre (fail-open conservado).
    #[allow(dead_code)]
    pub fn translation_model(&self) -> String {
        if let Ok(env) = std::env::var("AION_TRANSLATION_MODEL") {
            let env = env.trim();
            if !env.is_empty() {
                return env.to_string();
            }
        }
        let tm = self.translation_model.trim();
        if !tm.is_empty() {
            return tm.to_string();
        }
        self.background_model()
    }
}

fn path() -> std::path::PathBuf {
    crate::app_data_dir().join("provider.json")
}

pub fn load() -> ProviderConfig {
    let cfg = match std::fs::read_to_string(path()) {
        Ok(t) => serde_json::from_str(&t).unwrap_or_default(),
        Err(_) => ProviderConfig::default(),
    };
    migrate_from_ollama(cfg)
}

/// ¿Es un id de modelo servible por MTPLX? Los ids son repos de Hugging Face (`org/nombre`);
/// los nombres de Ollama no tienen `/` (`gemma4-reason`) o llevan etiqueta `:tag`
/// (`huihui_ai/llama3.2-abliterate:1b`).
pub fn is_local_model_id(m: &str) -> bool {
    let m = m.trim();
    m.contains('/') && !m.contains(':') && !m.starts_with('/')
}

/// Migración Ollama → MTPLX (en memoria, idempotente): una config guardada por una versión
/// anterior apunta a modelos de Ollama que ya no existen. Los modelos LOCALES con nombre de
/// Ollama pasan al modelo MTPLX por defecto; los de fondo/traducción se vacían (caen al local);
/// el runtime pasa a "mtplx". Las credenciales y el modelo EXTERNO no se tocan.
pub fn migrate_from_ollama(mut cfg: ProviderConfig) -> ProviderConfig {
    let default = aion_llm::MTPLX_DEFAULT_MODEL;
    if cfg.kind != "external" && !is_local_model_id(&cfg.model) {
        cfg.model = default.into();
    }
    if !cfg.local_model.trim().is_empty() && !is_local_model_id(&cfg.local_model) {
        cfg.local_model = default.into();
    }
    if !cfg.utility_model.trim().is_empty() && !is_local_model_id(&cfg.utility_model) {
        cfg.utility_model.clear();
    }
    if !cfg.translation_model.trim().is_empty() && !is_local_model_id(&cfg.translation_model) {
        cfg.translation_model.clear();
    }
    if cfg.runtime.trim().is_empty() || cfg.runtime.trim() == "ollama" {
        cfg.runtime = "mtplx".into();
    }
    cfg
}

/// Fusiona una config entrante (de la UI) con la guardada, conservando lo que la UI
/// no reenvía: la API key (que nunca vuelve al cliente) y la configuración del motor
/// NO activo (para poder alternar). Esto es lo que hace seguro pasar de local↔API.
pub fn merge(incoming: ProviderConfig) -> ProviderConfig {
    let prev = load();
    let mut out = incoming;
    if out.kind == "external" {
        // La key solo se conserva si apunta al MISMO endpoint y la UI no la reescribió.
        if out.api_key.is_empty() && out.base_url == prev.base_url {
            out.api_key = prev.api_key.clone();
        }
        // El modelo activo es el externo → recuérdalo; conserva el local de antes.
        if !out.model.is_empty() {
            out.ext_model = out.model.clone();
        }
        out.local_model = if !prev.local_model.is_empty() {
            prev.local_model.clone()
        } else if prev.kind == "local" {
            prev.model.clone()
        } else {
            prev.local_model.clone()
        };
    } else {
        // Motor local activo: recuerda el modelo local…
        out.local_model = out.model.clone();
        // …y CONSERVA las credenciales externas (ignoradas mientras kind=local).
        if out.base_url.is_empty() {
            out.base_url = prev.base_url.clone();
        }
        if out.api_key.is_empty() {
            out.api_key = prev.api_key.clone();
        }
        out.ext_model = if !prev.ext_model.is_empty() {
            prev.ext_model.clone()
        } else if prev.kind == "external" {
            prev.model.clone()
        } else {
            prev.ext_model.clone()
        };
    }
    // El modelo utilitario es independiente del motor activo: si la UI no lo reenvía,
    // se conserva el previo (no se pierde al alternar local↔API).
    if out.utility_model.trim().is_empty() {
        out.utility_model = prev.utility_model.clone();
    }
    // El modelo de traducción también es independiente del motor activo: se conserva.
    if out.translation_model.trim().is_empty() {
        out.translation_model = prev.translation_model.clone();
    }
    // Igual con el runtime local elegido.
    if out.runtime.trim().is_empty() {
        out.runtime = prev.runtime.clone();
    }
    out
}

/// Modelo de chat LOCAL que debe servir MTPLX según esta config.
pub fn local_chat_model(cfg: &ProviderConfig) -> String {
    let m = if cfg.kind == "external" {
        cfg.local_model.trim()
    } else {
        cfg.model.trim()
    };
    if m.is_empty() {
        aion_llm::MTPLX_DEFAULT_MODEL.to_string()
    } else {
        m.to_string()
    }
}

/// Publica el modelo local en `AION_LOCAL_MODEL` para que `MtplxEngine::default_local()` (los
/// lazos de fondo) use el MISMO modelo que sirve MTPLX.
pub fn sync_env(cfg: &ProviderConfig) {
    std::env::set_var("AION_LOCAL_MODEL", local_chat_model(cfg));
}

pub fn save(cfg: &ProviderConfig) -> std::io::Result<()> {
    sync_env(cfg);
    // Contiene la API key de la API externa: se escribe con permisos 0600 (owner-only)
    // y rename atómico, igual que el resto de secretos. Nunca world-readable.
    let json = serde_json::to_string_pretty(cfg)?;
    crate::write_atomic_secret(&path(), &json);
    Ok(())
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn ollama_config_migrates_to_mtplx_keeping_external() {
        let old = ProviderConfig {
            kind: "local".into(),
            model: "gemma4-reason:latest".into(),
            base_url: "https://api.deepseek.com".into(),
            api_key: "k".into(),
            local_model: "gemma4-reason:latest".into(),
            ext_model: "deepseek-chat".into(),
            utility_model: "huihui_ai/llama3.2-abliterate:1b".into(),
            translation_model: "translategemma:12b".into(),
            runtime: "ollama".into(),
        };
        let m = migrate_from_ollama(old);
        assert_eq!(m.model, aion_llm::MTPLX_DEFAULT_MODEL);
        assert_eq!(m.local_model, aion_llm::MTPLX_DEFAULT_MODEL);
        assert!(m.utility_model.is_empty());
        assert!(m.translation_model.is_empty());
        assert_eq!(m.runtime, "mtplx");
        assert_eq!(m.ext_model, "deepseek-chat");
        assert_eq!(m.api_key, "k");
    }

    #[test]
    fn external_active_model_is_untouched_and_idempotent() {
        let cfg = ProviderConfig {
            kind: "external".into(),
            model: "deepseek-chat".into(),
            ..ProviderConfig::default()
        };
        let once = migrate_from_ollama(cfg);
        assert_eq!(once.model, "deepseek-chat");
        let twice = migrate_from_ollama(once.clone());
        assert_eq!(twice.model, once.model);
        assert!(is_local_model_id("mlx-community/Qwen3-4B"));
        assert!(!is_local_model_id("dolphin3:8b"));
    }
}
