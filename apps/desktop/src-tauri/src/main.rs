//! Shell de escritorio de AION (Tauri v2).
//!
//! Arranca TODO el backend automáticamente al abrir la app y lo detiene al cerrar.
//! Un solo doble-clic, sin terminal:
//!
//! 1. **Modelos** — `aion-core models-ensure` descarga (si faltan) el modelo de chat y el de
//!    embeddings a la caché de MTPLX.
//! 2. **Control-plane** (auth/licencias) como sidecar.
//! 3. **Núcleo** (chat/agente/memoria) como sidecar. El núcleo arranca y supervisa el runtime
//!    LOCAL **MTPLX** (`mtplx serve` en `127.0.0.1:8000`, Apple Silicon; requiere
//!    `brew install youssofal/mtplx/mtplx`) y apunta su PID en `mtplx.pid` para que este
//!    shell lo termine al salir aunque el núcleo muera sin apagado limpio.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, RunEvent, WindowEvent};
use tauri_plugin_shell::process::CommandChild;
use tauri_plugin_shell::ShellExt;

/// Muestra (y enfoca) la ventana principal desde la bandeja o el icono del Dock.
/// En macOS restaura el icono del Dock (política Regular), que ocultamos al cerrar.
fn show_main(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

/// Procesos hijos para detenerlos limpiamente al salir.
#[derive(Default)]
struct Sidecars {
    /// Sidecars Tauri (núcleo + control-plane).
    tauri: Mutex<Vec<CommandChild>>,
}

/// Carpeta de DATOS de AION (la MISMA que usa `aion-core::app_data_dir`). Todo lo que AION genera
/// vive aquí, para que borrar esta carpeta (o la app) no deje rastro en el equipo.
fn aion_data_dir() -> Option<std::path::PathBuf> {
    if cfg!(windows) {
        std::env::var("APPDATA")
            .ok()
            .map(|a| std::path::PathBuf::from(a).join("AION"))
    } else if cfg!(target_os = "macos") {
        std::env::var("HOME")
            .ok()
            .map(|h| std::path::PathBuf::from(h).join("Library/Application Support/AION"))
    } else {
        std::env::var("HOME")
            .ok()
            .map(|h| std::path::PathBuf::from(h).join(".local/share/AION"))
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(Sidecars::default())
        .setup(|app| {
            // 1) Modelos locales: descarga en segundo plano lo que falte (idempotente).
            if let Ok(cmd) = app.shell().sidecar("aion-core") {
                let _ = cmd.args(["models-ensure"]).spawn();
            }

            let mut tauri_children = Vec::new();

            // 2) Control-plane (auth/licencias) en :8787.
            match app.shell().sidecar("aion-control-plane") {
                Ok(cmd) => match cmd.spawn() {
                    Ok((_rx, child)) => tauri_children.push(child),
                    Err(e) => eprintln!("AION: no se pudo lanzar control-plane: {e}"),
                },
                Err(e) => eprintln!("AION: sidecar control-plane no encontrado: {e}"),
            }

            // 3) Núcleo (chat/agente/memoria) en :8765; arranca y supervisa MTPLX.
            match app.shell().sidecar("aion-core") {
                Ok(cmd) => match cmd.args(["serve", "127.0.0.1:8765"]).spawn()
                {
                    Ok((_rx, child)) => tauri_children.push(child),
                    Err(e) => eprintln!("AION: no se pudo lanzar el núcleo: {e}"),
                },
                Err(e) => eprintln!("AION: sidecar núcleo no encontrado: {e}"),
            }

            *app.state::<Sidecars>().tauri.lock().unwrap() = tauri_children;

            // Abrir A PANTALLA COMPLETA sin parpadeo en dos etapas. La ventana nace
            // OCULTA (`"visible": false`) y con el color de fondo de la app
            // (`backgroundColor`), así el instante previo a pintar no es un fogonazo
            // blanco. En vez de `maximize()` —que en macOS puede ANIMAR pequeña→grande—
            // fijamos tamaño y posición al ÁREA DE TRABAJO del monitor MIENTRAS está
            // oculta (sin animación) y solo entonces la mostramos. Fallback a maximize().
            if let Some(win) = app.get_webview_window("main") {
                let sized = match win.current_monitor() {
                    Ok(Some(m)) => {
                        let wa = m.work_area();
                        win.set_position(wa.position).is_ok() && win.set_size(wa.size).is_ok()
                    }
                    _ => false,
                };
                if !sized {
                    let _ = win.maximize();
                }
                let _ = win.show();
                let _ = win.set_focus();

                // CERRAR LA VENTANA = OCULTAR A LA BARRA DE MENÚ (no salir). El proceso
                // sigue vivo, así que el núcleo aion-core (:8765) y con él Claude Code,
                // la memoria y el agente SIGUEN funcionando en background. Salir de verdad
                // se hace desde la bandeja ("Salir") o con ⌘Q.
                let handle = app.handle().clone();
                win.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        if let Some(w) = handle.get_webview_window("main") {
                            let _ = w.hide();
                        }
                        // macOS: quita el icono del Dock → queda SOLO en la barra de menú.
                        #[cfg(target_os = "macos")]
                        let _ = handle.set_activation_policy(tauri::ActivationPolicy::Accessory);
                    }
                });
            }

            // BANDEJA (barra de menú): AION queda "arriba" aunque cierres la ventana.
            // Icono con menú "Mostrar aplicación" / "Salir". Clic izquierdo → mostrar.
            if let Some(icon) = app.default_window_icon().cloned() {
                let show_i =
                    MenuItem::with_id(app, "show", "Mostrar aplicación", true, None::<&str>)?;
                let sep = PredefinedMenuItem::separator(app)?;
                let quit_i = MenuItem::with_id(app, "quit", "Salir", true, None::<&str>)?;
                let menu = Menu::with_items(app, &[&show_i, &sep, &quit_i])?;
                let _tray = TrayIconBuilder::with_id("aion-tray")
                    .icon(icon)
                    .tooltip("AION")
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(|app, event| match event.id.as_ref() {
                        "show" => show_main(app),
                        // "Salir": cierre DEFINITIVO. Dispara RunEvent::Exit, que mata los
                        // sidecars (aion-core, control-plane, MTPLX) limpiamente.
                        "quit" => app.exit(0),
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            show_main(tray.app_handle());
                        }
                    })
                    .build(app)?;
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error al arrancar AION desktop")
        .run(|app, event| {
            // Al salir, detener TODOS los procesos para no dejar huérfanos.
            if let RunEvent::ExitRequested { .. } | RunEvent::Exit = event {
                if let Some(state) = app.try_state::<Sidecars>() {
                    for child in state.tauri.lock().unwrap().drain(..) {
                        let _ = child.kill();
                    }
                    // MTPLX lo lanzó el núcleo (que acabamos de matar sin apagado limpio):
                    // termínalo por su PID apuntado. Uno externo del usuario no tiene pidfile.
                    #[cfg(unix)]
                    if let Some(pidfile) = aion_data_dir().map(|d| d.join("mtplx.pid")) {
                        if let Some(pid) = std::fs::read_to_string(&pidfile)
                            .ok()
                            .and_then(|s| s.trim().parse::<i32>().ok())
                        {
                            unsafe {
                                libc::kill(pid, libc::SIGTERM);
                            }
                        }
                        let _ = std::fs::remove_file(pidfile);
                    }
                }
            }
        });
}
