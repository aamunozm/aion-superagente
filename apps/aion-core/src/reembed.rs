//! **Re-embebido global al cambiar de modelo de embeddings.**
//!
//! Los vectores de un modelo no son comparables con los de otro, aunque tengan la MISMA
//! dimensión: BGE-M3 (Ollama) y Qwen3-Embedding-0.6B (MTPLX) son ambos de 1024, así que el
//! chequeo por dimensión de `VectorMemory::reindex_if_needed` no detecta el cambio y la
//! recuperación devolvería basura en silencio. Este módulo guarda el modelo con el que se
//! indexó (`embed_model.txt`) y, si no coincide con el actual, re-embebe TODOS los almacenes
//! persistentes desde su texto original:
//!
//! | archivo | texto embebido |
//! |---|---|
//! | `memory.jsonl` | `content` |
//! | `experience.jsonl`, `usermodel.jsonl` | `text` |
//! | `episodic.jsonl` | `"{topic≤80}. {detail≤400}"` (igual que `episodic::capture`) |
//! | `knowledge.jsonl` | `content` |
//! | `graph.jsonl` | nodos: concepto normalizado (id sin `c:`); comunidades: `summary` |
//! | `projects/*/source_index.jsonl` | `text` |
//! | `skills_emb.jsonl` | caché: se borra y se regenera sola |
//!
//! Se ejecuta ANTES de que el daemon cargue los almacenes en RAM (si no, el estado en memoria
//! pisaría los vectores nuevos en la siguiente escritura). Cada archivo se reescribe de forma
//! atómica, con copia previa `*.pre-reembed.bak`; ante el primer fallo se aborta SIN escribir
//! el sello, así que el siguiente arranque reintenta.

use std::path::{Path, PathBuf};

const STAMP: &str = "embed_model.txt";

/// Qué texto se embebe para una línea de un almacén. `None` = la línea no lleva embedding.
type TextFn = fn(&serde_json::Value) -> Option<(String, &'static str)>;

fn field(v: &serde_json::Value, k: &str) -> Option<String> {
    v[k].as_str()
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
}

fn has_vec(v: &serde_json::Value, k: &str) -> bool {
    v[k].as_array().map(|a| !a.is_empty()).unwrap_or(false)
}

fn text_content(v: &serde_json::Value) -> Option<(String, &'static str)> {
    has_vec(v, "embedding")
        .then(|| field(v, "content"))
        .flatten()
        .map(|t| (t, "embedding"))
}

fn text_text(v: &serde_json::Value) -> Option<(String, &'static str)> {
    has_vec(v, "embedding")
        .then(|| field(v, "text"))
        .flatten()
        .map(|t| (t, "embedding"))
}

fn text_episodic(v: &serde_json::Value) -> Option<(String, &'static str)> {
    if !has_vec(v, "embedding") {
        return None;
    }
    let topic: String = v["topic"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect();
    let detail: String = v["detail"]
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(400)
        .collect();
    (!detail.is_empty()).then(|| (format!("{topic}. {detail}"), "embedding"))
}

fn text_graph(v: &serde_json::Value) -> Option<(String, &'static str)> {
    match v["t"].as_str() {
        Some("node") if has_vec(v, "embedding") => {
            let id = v["id"].as_str().unwrap_or("");
            let norm = id
                .strip_prefix("c:")
                .map(str::to_string)
                .filter(|s| !s.is_empty())
                .or_else(|| field(v, "label").map(|l| crate::graph::normalize_concept(&l)))?;
            Some((norm, "embedding"))
        }
        Some("community") if has_vec(v, "summary_embedding") => {
            field(v, "summary").map(|s| (s, "summary_embedding"))
        }
        _ => None,
    }
}

/// Almacenes a re-embeber (ruta + extractor de texto).
fn stores() -> Vec<(PathBuf, TextFn)> {
    let d = crate::app_data_dir();
    let mut v: Vec<(PathBuf, TextFn)> = vec![
        (PathBuf::from(crate::memory_path()), text_content),
        (d.join("experience.jsonl"), text_text),
        (d.join("usermodel.jsonl"), text_text),
        (d.join("episodic.jsonl"), text_episodic),
        (crate::knowledge_path(), text_content),
        (crate::graph_path(), text_graph),
    ];
    if let Ok(rd) = std::fs::read_dir(d.join("projects")) {
        for e in rd.flatten() {
            let p = e.path().join("source_index.jsonl");
            if p.exists() {
                v.push((p, text_text));
            }
        }
    }
    v
}

fn stamp_path() -> PathBuf {
    crate::app_data_dir().join(STAMP)
}

/// Modelo con el que está indexado el disco. Sin sello y con datos → se asume el anterior
/// (BGE-M3), es decir, hay que migrar.
pub fn indexed_model() -> Option<String> {
    std::fs::read_to_string(stamp_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// ¿Hace falta re-embeber? (el modelo actual difiere del sellado y hay algo que migrar).
pub fn needed() -> bool {
    let current = crate::mtplx_runtime::embed_model();
    if indexed_model().as_deref() == Some(current.as_str()) {
        return false;
    }
    let any_data = stores().iter().any(|(p, _)| p.exists());
    if !any_data {
        // Instalación nueva: nada que migrar; se sella directamente.
        let _ = std::fs::write(stamp_path(), &current);
        return false;
    }
    true
}

/// Re-embebe un archivo JSONL. Devuelve cuántos vectores se regeneraron.
async fn reembed_file(
    path: &Path,
    text_of: TextFn,
    embedder: &aion_memory::LocalEmbedder,
) -> Result<usize, String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(0);
    };
    let mut out = String::with_capacity(raw.len());
    let mut n = 0usize;
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut v: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // Línea ilegible: se conserva tal cual (no perder datos por un re-embebido).
                out.push_str(line);
                out.push('\n');
                continue;
            }
        };
        if let Some((text, key)) = text_of(&v) {
            let emb = embedder
                .embed(&text)
                .await
                .map_err(|e| format!("{}: {e}", path.display()))?;
            v[key] = serde_json::json!(emb);
            n += 1;
        }
        out.push_str(&serde_json::to_string(&v).map_err(|e| e.to_string())?);
        out.push('\n');
    }
    if n > 0 {
        let bak = path.with_extension("jsonl.pre-reembed.bak");
        if !bak.exists() {
            std::fs::copy(path, &bak).map_err(|e| format!("backup {}: {e}", bak.display()))?;
        }
        crate::write_atomic(path, &out);
    }
    Ok(n)
}

/// Re-embebe todos los almacenes con el modelo actual y escribe el sello. `force` ignora el
/// sello. Requiere MTPLX sirviendo el modelo de embeddings.
pub async fn run(force: bool) -> Result<usize, String> {
    if !force && !needed() {
        return Ok(0);
    }
    let embedder = aion_memory::LocalEmbedder::default_local();
    // Sondeo: si MTPLX no responde, abortar antes de tocar nada.
    embedder
        .embed("sondeo")
        .await
        .map_err(|e| format!("MTPLX no sirve embeddings: {e}"))?;
    let from = indexed_model().unwrap_or_else(|| "bge-m3 (Ollama)".into());
    tracing::info!(from = %from, to = embedder.model(), "re-embebiendo almacenes");
    let started = std::time::Instant::now();
    let mut total = 0usize;
    for (path, f) in stores() {
        let n = reembed_file(&path, f, &embedder).await?;
        if n > 0 {
            tracing::info!(file = %path.display(), n, "re-embebido");
        }
        total += n;
    }
    // Caché de skills: se regenera sola con el modelo nuevo.
    let _ = std::fs::remove_file(crate::app_data_dir().join("skills_emb.jsonl"));
    std::fs::write(stamp_path(), embedder.model()).map_err(|e| e.to_string())?;
    tracing::info!(
        total,
        secs = started.elapsed().as_secs(),
        "re-embebido completo"
    );
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extractors_pick_the_embedded_text() {
        let mem = serde_json::json!({"content": "hola", "embedding": [0.1]});
        assert_eq!(text_content(&mem).unwrap().0, "hola");
        let no_vec = serde_json::json!({"content": "hola", "embedding": []});
        assert!(text_content(&no_vec).is_none());

        let ep = serde_json::json!({"topic": "viaje", "detail": "fuimos a Roma en tren", "embedding": [1.0]});
        assert_eq!(
            text_episodic(&ep).unwrap().0,
            "viaje. fuimos a Roma en tren"
        );

        let node = serde_json::json!({"t": "node", "id": "c:proyecto vega", "label": "Proyecto Vega", "embedding": [1.0]});
        assert_eq!(
            text_graph(&node).unwrap(),
            ("proyecto vega".to_string(), "embedding")
        );
        let com =
            serde_json::json!({"t": "community", "summary": "resumen", "summary_embedding": [1.0]});
        assert_eq!(
            text_graph(&com).unwrap(),
            ("resumen".to_string(), "summary_embedding")
        );
        let edge = serde_json::json!({"t": "edge", "a": "x", "b": "y"});
        assert!(text_graph(&edge).is_none());
    }
}
