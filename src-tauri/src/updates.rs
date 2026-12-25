//! Avisar de una versión nueva e instalarla al cerrar.
//!
//! La descarga se comprueba con la clave pública de `tauri.conf.json`. Se
//! instala al salir y no antes, para que el cierre normal guarde las pestañas
//! y avise de lo que se perdería.

use crate::backup::{OnProgress, Progress};
use serde::Serialize;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};

#[derive(Default)]
pub struct Updates {
    found: Mutex<Option<Update>>,
    /// Descargada y comprobada: se instala al salir.
    ready: Mutex<Option<(Update, Vec<u8>)>>,
    open: Mutex<Instance>,
}

#[derive(Debug, Serialize)]
pub struct Available {
    version: String,
    notes: Option<String>,
    /// Si no (portable, Linux), se descarga a mano.
    installable: bool,
}

/// Marca que esta ventana está abierta. El instalador cierra todas las de
/// DataSybil sin preguntar, así que no debe haber otra con trabajo a medias.
#[derive(Default)]
struct Instance(Option<File>);

impl Instance {
    fn file(dir: &Path) -> std::io::Result<File> {
        std::fs::create_dir_all(dir)?;
        File::options().create(true).truncate(false).write(true).open(dir.join("instances.lock"))
    }

    fn register(&mut self, dir: &Path) {
        self.0 = Self::file(dir).ok().filter(|f| f.try_lock_shared().is_ok());
    }

    fn others(&mut self, dir: &Path) -> Result<bool, String> {
        self.0 = None;
        let file = Self::file(dir).map_err(|e| e.to_string())?;
        let others = match file.try_lock() {
            Ok(()) => false,
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(e)) => return Err(e.to_string()),
        };
        drop(file);
        self.register(dir);
        Ok(others)
    }
}

/// El instalador deja `uninstall.exe` al lado; el portable no lo tiene.
fn is_installed(exe: &Path) -> bool {
    cfg!(windows) && exe.with_file_name("uninstall.exe").is_file()
}

fn locked<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn register(app: &AppHandle) {
    if let Ok(dir) = app.path().app_config_dir() {
        locked(&app.state::<Updates>().open).register(&dir);
    }
}

fn others_open(app: &AppHandle) -> Result<bool, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    locked(&app.state::<Updates>().open).others(&dir)
}

pub async fn check(app: &AppHandle) -> Result<Option<Available>, String> {
    let fail = |e: tauri_plugin_updater::Error| format!("No se pudo buscar actualizaciones: {e}");
    let updater = app.updater_builder().timeout(Duration::from_secs(20)).build().map_err(fail)?;
    let found = updater.check().await.map_err(fail)?;
    let available = found.as_ref().map(|u| Available {
        version: u.version.clone(),
        notes: u.body.clone(),
        installable: std::env::current_exe().is_ok_and(|exe| is_installed(&exe)),
    });
    *locked(&app.state::<Updates>().found) = found;
    Ok(available)
}

pub async fn download(app: &AppHandle, on_progress: OnProgress) -> Result<(), String> {
    let mut update = locked(&app.state::<Updates>().found)
        .clone()
        .ok_or("Vuelve a buscar actualizaciones.")?;
    if others_open(app)? {
        return Err("Hay otra ventana de DataSybil abierta. Ciérrala antes de actualizar.".into());
    }
    update.timeout = Some(Duration::from_secs(600));
    let mut done = 0;
    let bytes = update
        .download(
            |size, total| {
                done += size as u64;
                on_progress(Progress { done, total: total.unwrap_or(0), detail: String::new() });
            },
            || {},
        )
        .await
        .map_err(|e| format!("No se pudo descargar la actualización: {e}"))?;
    *locked(&app.state::<Updates>().ready) = Some((update, bytes));
    Ok(())
}

/// Al salir. Si sale bien no vuelve: el instalador toma el relevo y reabre.
pub fn install_ready(app: &AppHandle) {
    let Some((update, bytes)) = locked(&app.state::<Updates>().ready).take() else {
        return;
    };
    let result = match others_open(app) {
        Ok(true) => Err("Hay otra ventana de DataSybil abierta.".to_string()),
        Ok(false) => update.install(bytes).map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("DataSybil")
            .set_description(format!("No se instaló la actualización: {e}\n\nSe volverá a ofrecer al abrir DataSybil."))
            .show();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_otras_ventanas_y_el_portable() {
        let dir = std::env::temp_dir().join(format!("datasybil-actualizar-{}", std::process::id()));
        let (mut first, mut second) = (Instance::default(), Instance::default());
        first.register(&dir);
        assert!(!first.others(&dir).unwrap());
        second.register(&dir);
        assert!(first.others(&dir).unwrap() && second.others(&dir).unwrap());
        drop(second);
        assert!(!first.others(&dir).unwrap());

        let exe = dir.join("datasybil.exe");
        assert!(!is_installed(&exe));
        std::fs::write(dir.join("uninstall.exe"), "").unwrap();
        assert_eq!(is_installed(&exe), cfg!(windows));
        drop(first);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
