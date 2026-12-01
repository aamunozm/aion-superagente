//! Onboarding inteligente: escanea el hardware del equipo, deduce el "nivel"
//! (bajo / medio / superior) y recomienda el LLM local más adecuado, ofreciendo
//! alternativas. La UI usa esto para guiar la primera configuración.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemScan {
    pub os: String,
    pub arch: String,
    pub cpu_cores: usize,
    pub ram_gb: f64,
    pub disk_free_gb: f64,
    pub gpu: String,
    /// Nivel recomendado: "bajo" | "medio" | "superior".
    pub tier: String,
    pub tier_reason: String,
    /// **Sensores vivos del cuerpo** (estado físico AHORA, no fijo): batería, energía,
    /// presión térmica, tiempo encendido. Es lo que convierte el escáner de hardware en
    /// percepción real del propio equipo, no una ficha estática.
    #[serde(default)]
    pub sensors: HostSensors,
}

/// Lecturas instantáneas de los sensores del equipo. Todo opcional: si el SO no expone
/// una señal (o falla la lectura), queda en `None` y AION simplemente no la menciona.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostSensors {
    /// % de carga de batería (None en equipos sin batería o si no se pudo leer).
    #[serde(default)]
    pub battery_pct: Option<i64>,
    /// Fuente de energía: "enchufado" | "con batería".
    #[serde(default)]
    pub power: Option<String>,
    /// Presión térmica: "normal" | "elevada (CPU limitada al N%)".
    #[serde(default)]
    pub thermal: Option<String>,
    /// Tiempo encendido, en lenguaje natural ("3 horas", "2 días").
    #[serde(default)]
    pub uptime: Option<String>,
}

/// Lee los sensores del equipo. macOS: `pmset` (batería/térmica) + `sysctl` (uptime).
/// Otros SO: por ahora sin sensores (devuelve todo `None`). Barato y tolerante a fallos.
pub fn read_sensors() -> HostSensors {
    #[cfg(target_os = "macos")]
    {
        let mut s = HostSensors::default();
        // Batería y fuente de energía.
        if let Ok(out) = std::process::Command::new("pmset")
            .args(["-g", "batt"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(idx) = txt.find('%') {
                let pct: String = txt[..idx]
                    .chars()
                    .rev()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                if let Ok(n) = pct.parse::<i64>() {
                    s.battery_pct = Some(n);
                }
            }
            // "Now drawing from 'AC Power'" → enchufado; si no, con batería.
            if s.battery_pct.is_some() {
                s.power = Some(
                    if txt.contains("AC Power") {
                        "enchufado"
                    } else {
                        "con batería"
                    }
                    .into(),
                );
            }
        }
        // Presión térmica: CPU_Speed_Limit < 100 ⇒ el sistema está limitando por calor.
        if let Ok(out) = std::process::Command::new("pmset")
            .args(["-g", "therm"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(line) = txt.lines().find(|l| l.contains("CPU_Speed_Limit")) {
                let lim: i64 = line
                    .split('=')
                    .nth(1)
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(100);
                s.thermal = Some(if lim >= 100 {
                    "normal".into()
                } else {
                    format!("elevada (CPU limitada al {lim}%)")
                });
            } else if txt.contains("No thermal") {
                s.thermal = Some("normal".into());
            }
        }
        // Uptime desde kern.boottime: "{ sec = 1699900000, usec = 0 } ...".
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "kern.boottime"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(after) = txt.split("sec =").nth(1) {
                let boot: i64 = after
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse()
                    .unwrap_or(0);
                if boot > 0 {
                    let up = chrono::Utc::now().timestamp() - boot;
                    if up > 0 {
                        s.uptime = Some(crate::awareness::humanize_secs(up));
                    }
                }
            }
        }
        s
    }
    #[cfg(not(target_os = "macos"))]
    {
        HostSensors::default()
    }
}

/// Escanea el equipo y deduce el nivel recomendado.
pub fn scan() -> SystemScan {
    use sysinfo::{Disks, System};
    let mut sys = System::new();
    sys.refresh_memory();
    sys.refresh_cpu_all();

    let ram_gb = sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0;
    sys.refresh_cpu_all();
    let cpu_cores = sys
        .physical_core_count()
        .unwrap_or_else(|| sys.cpus().len());

    let disk_free_gb = Disks::new_with_refreshed_list()
        .list()
        .iter()
        .map(|d| d.available_space())
        .max()
        .unwrap_or(0) as f64
        / 1024.0
        / 1024.0
        / 1024.0;

    let arch = std::env::consts::ARCH.to_string();
    let os = std::env::consts::OS.to_string();
    // GPU aproximada: Apple Silicon trae GPU Metal integrada potente.
    let gpu = if os == "macos" && arch == "aarch64" {
        "Apple Silicon (GPU Metal integrada)".to_string()
    } else if os == "macos" {
        "Mac Intel (sin GPU dedicada asumida)".to_string()
    } else {
        "GPU no detectada (se asume CPU)".to_string()
    };

    // Aceleración real: Apple Silicon usa Metal (rápido). El resto, salvo GPU dedicada
    // que aquí no detectamos, corre en CPU → un modelo grande (12B) es MUY lento por
    // mucha RAM que haya (en CPU ~5 tok/s = respuestas de minutos). Por eso el tier no
    // depende solo de la RAM: sin aceleración se limita a un modelo intermedio.
    let accelerated = os == "macos" && arch == "aarch64";

    let (tier, tier_reason) = if ram_gb < 8.5 {
        (
            "bajo",
            format!("{ram_gb:.0} GB de RAM: conviene un modelo ligero para que vaya fluido."),
        )
    } else if !accelerated {
        // CPU sin GPU: aunque sobre RAM, evitamos el 12B (lento). Modelo intermedio.
        (
            "medio",
            format!(
                "{ram_gb:.0} GB de RAM pero sin GPU: en CPU un modelo grande va muy lento; \
                 un modelo intermedio (7-8B) es lo más fluido."
            ),
        )
    } else if ram_gb < 24.0 {
        (
            "medio",
            format!("{ram_gb:.0} GB de RAM: un modelo intermedio equilibra calidad y velocidad."),
        )
    } else {
        (
            "superior",
            format!("{ram_gb:.0} GB de RAM + GPU: puedes con un modelo grande de máxima calidad."),
        )
    };

    SystemScan {
        os,
        arch,
        cpu_cores,
        ram_gb: (ram_gb * 10.0).round() / 10.0,
        disk_free_gb: (disk_free_gb * 10.0).round() / 10.0,
        gpu,
        tier: tier.to_string(),
        tier_reason,
        sensors: read_sensors(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    /// Id del repo de Hugging Face que sirve MTPLX (`hf download <model_id>`).
    pub model_id: String,
    pub size_gb: f64,
    pub tier: String,
    pub note: String,
    pub recommended: bool,
}

/// Catálogo de modelos LOCALES (packs MTPLX) por nivel, marcando el recomendado para `tier`.
/// Tamaños verificados en Hugging Face (nov-2026). Solo los packs MTPLX aprovechan la
/// multi-token prediction; cualquier modelo MLX corre igual, pero más lento (AR).
pub fn catalog(tier: &str) -> Vec<ModelOption> {
    let m = |id: &str, name: &str, model_id: &str, size: f64, t: &str, note: &str| ModelOption {
        id: id.into(),
        name: name.into(),
        model_id: model_id.into(),
        size_gb: size,
        tier: t.into(),
        note: note.into(),
        recommended: t == tier,
    };
    vec![
        // ── Bajo consumo (8 GB de RAM o más) ──
        m("qwen35-4b", "Qwen 3.5 4B · MTPLX", "Youssofal/Qwen3.5-4B-MTPLX-Optimized-Speed", 2.6, "bajo",
          "Pack oficial MTPLX, ligero y rápido. Con los filtros de seguridad del modelo original."),
        // ── Medio (16 GB o más) ──
        m("qwen35-9b", "Qwen 3.5 9B · MTPLX", "Youssofal/Qwen3.5-9B-MTPLX-Optimized-Speed", 8.7, "medio",
          "Pack oficial MTPLX, buen equilibrio para uso diario. Con filtros de seguridad."),
        // ── Superior (32 GB o más) ──
        m("inkling2-mini-uncensored", "Inkling 2 Mini · sin censura (AION)", aion_llm::MTPLX_DEFAULT_MODEL, 17.2, "superior",
          "El modelo de AION: Inkling 2 Mini sin censura, MoE con visión (texto + imagen), MTP 4-bit. Pide 32 GB de RAM."),
    ]
}
