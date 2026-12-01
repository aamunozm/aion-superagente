//! **Modelos LOCALES de MTPLX**: listar, descargar y borrar.
//!
//! MTPLX lee los modelos de la caché estándar de Hugging Face (`~/.cache/huggingface/hub`,
//! o `HF_HUB_CACHE` / `HF_HOME`), con un directorio `models--org--nombre` por repo. Los ids de
//! modelo de AION son ids de repo (`org/nombre`), así que listar/borrar es leer esa caché y
//! descargar es `hf download <id>` (la CLI de Hugging Face que trae MTPLX).

use std::path::{Path, PathBuf};

/// Directorio de la caché de modelos de Hugging Face.
pub fn hf_cache_dir() -> PathBuf {
    if let Ok(p) = std::env::var("HF_HUB_CACHE") {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("HF_HOME") {
        return PathBuf::from(p).join("hub");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".cache/huggingface/hub")
}

/// `org/nombre` → `models--org--nombre`. `None` si el id no es un repo válido (evita que un id
/// con `..` o rutas absolutas apunte fuera de la caché al borrar).
pub fn repo_dir_name(id: &str) -> Option<String> {
    let id = id.trim();
    let (org, name) = id.split_once('/')?;
    let ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !ok(org) || !ok(name) {
        return None;
    }
    Some(format!("models--{org}--{name}"))
}

/// `models--org--nombre` → `org/nombre`.
fn id_from_dir_name(d: &str) -> Option<String> {
    let rest = d.strip_prefix("models--")?;
    let (org, name) = rest.split_once("--")?;
    Some(format!("{org}/{name}"))
}

/// Tamaño en bytes de un directorio, SIGUIENDO enlaces (la caché HF usa symlinks a blobs).
fn dir_size(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten()
        .map(|e| {
            let path = e.path();
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => dir_size(&path),
                Ok(m) => m.len(),
                Err(_) => 0,
            }
        })
        .sum()
}

/// Bytes ya descargados de un repo (blobs reales, sin contar dos veces los enlaces).
fn downloaded_bytes(repo_dir: &Path) -> u64 {
    fn walk(p: &Path) -> u64 {
        let Ok(rd) = std::fs::read_dir(p) else {
            return 0;
        };
        rd.flatten()
            .map(|e| {
                let path = e.path();
                match std::fs::symlink_metadata(&path) {
                    Ok(m) if m.is_dir() => walk(&path),
                    Ok(m) if m.is_file() => m.len(),
                    _ => 0,
                }
            })
            .sum()
    }
    // Blobs completos + descargas en curso (`.incomplete`).
    walk(&repo_dir.join("blobs"))
}

/// Modelo instalado en la caché.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Installed {
    pub name: String,
    pub size_gb: f64,
}

/// Lista los modelos completos de la caché (los que tienen un snapshot con pesos o config).
pub fn installed() -> Vec<Installed> {
    let Ok(rd) = std::fs::read_dir(hf_cache_dir()) else {
        return Vec::new();
    };
    let mut out: Vec<Installed> = rd
        .flatten()
        .filter_map(|e| {
            let name = id_from_dir_name(&e.file_name().to_string_lossy())?;
            let snaps = e.path().join("snapshots");
            let bytes = dir_size(&snaps);
            (bytes > 0).then(|| Installed {
                name,
                size_gb: ((bytes as f64 / 1e9) * 10.0).round() / 10.0,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// ¿Está el modelo descargado (snapshot con `config.json`)?
pub fn is_installed(id: &str) -> bool {
    let Some(d) = repo_dir_name(id) else {
        return false;
    };
    let snaps = hf_cache_dir().join(d).join("snapshots");
    std::fs::read_dir(snaps)
        .map(|rd| rd.flatten().any(|s| s.path().join("config.json").exists()))
        .unwrap_or(false)
}

/// Borra un modelo de la caché (libera disco).
pub fn remove(id: &str) -> Result<(), String> {
    let d = repo_dir_name(id).ok_or_else(|| format!("id de modelo inválido: «{id}»"))?;
    let path = hf_cache_dir().join(d);
    if !path.exists() {
        return Err(format!("el modelo «{id}» no está instalado"));
    }
    std::fs::remove_dir_all(&path).map_err(|e| format!("no pude borrar «{id}»: {e}"))
}

/// Resuelve la CLI `hf`: `AION_HF_BIN` → la del venv de MTPLX (Homebrew) → `hf` del PATH.
pub fn hf_binary() -> PathBuf {
    if let Ok(p) = std::env::var("AION_HF_BIN") {
        return PathBuf::from(p);
    }
    for root in ["/opt/homebrew/var/mtplx", "/usr/local/var/mtplx"] {
        if let Ok(rd) = std::fs::read_dir(root) {
            let mut venvs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("bin/hf"))
                .filter(|p| p.exists())
                .collect();
            venvs.sort();
            if let Some(p) = venvs.pop() {
                return p;
            }
        }
    }
    PathBuf::from("hf")
}

/// Tamaño total del repo según la API de Hugging Face (para el % de progreso). `None` si no
/// hay red o el repo no existe.
async fn remote_size(id: &str) -> Option<u64> {
    let url = format!("https://huggingface.co/api/models/{id}?blobs=true");
    let v: serde_json::Value = reqwest::Client::new()
        .get(url)
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let total: u64 = v["siblings"]
        .as_array()?
        .iter()
        .filter_map(|s| s["size"].as_u64())
        .sum();
    (total > 0).then_some(total)
}

/// Descarga un modelo con `hf download`, informando el progreso (0-100) cada ~2 s. Reanuda lo
/// ya bajado. Devuelve error legible si falla.
pub async fn download(id: &str, mut progress: impl FnMut(f64)) -> Result<(), String> {
    let d = repo_dir_name(id).ok_or_else(|| format!("id de modelo inválido: «{id}»"))?;
    let repo_dir = hf_cache_dir().join(d);
    let total = remote_size(id).await;
    let mut child = tokio::process::Command::new(hf_binary())
        .arg("download")
        .arg(id)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("no pude lanzar `hf download` (¿MTPLX instalado?): {e}"))?;
    loop {
        tokio::select! {
            status = child.wait() => {
                let status = status.map_err(|e| e.to_string())?;
                if status.success() && is_installed(id) {
                    progress(100.0);
                    return Ok(());
                }
                let mut err = String::new();
                if let Some(mut se) = child.stderr.take() {
                    use tokio::io::AsyncReadExt;
                    let _ = se.read_to_string(&mut err).await;
                }
                let tail: String = err.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
                return Err(format!("`hf download {id}` falló ({status}): {tail}"));
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                if let Some(t) = total {
                    let pct = (downloaded_bytes(&repo_dir) as f64 / t as f64 * 100.0).min(99.0);
                    progress(pct.round());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_dir_names_are_safe() {
        assert_eq!(
            repo_dir_name("mlx-community/Qwen3-Embedding-0.6B-8bit").as_deref(),
            Some("models--mlx-community--Qwen3-Embedding-0.6B-8bit")
        );
        assert!(repo_dir_name("../etc").is_none());
        assert!(repo_dir_name("org/..").is_none());
        assert!(repo_dir_name("org/a/b").is_none());
        assert!(repo_dir_name("gemma4-reason").is_none());
        assert_eq!(
            id_from_dir_name("models--munaikh--Inkling-2").as_deref(),
            Some("munaikh/Inkling-2")
        );
    }
}
