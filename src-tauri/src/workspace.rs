//! Pestañas abiertas, para encontrarlas igual al volver a abrir la app.
//! Se guarda el SQL escrito, nunca los resultados ni sentencias con contraseñas.

use crate::history::has_credentials;
use serde::{Deserialize, Serialize};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

static FILE_LOCK: Mutex<()> = Mutex::const_new(());

/// Archivo `.sql` del que salió la pestaña.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabFile {
    pub path: String,
    /// Versión del archivo que se leyó o escribió por última vez.
    pub stamp: String,
    pub bom: bool,
    pub crlf: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    pub id: String,
    pub title: String,
    /// `None`: llevaba una contraseña y no se guardó.
    pub sql: Option<String>,
    pub connection_id: Option<String>,
    /// Consulta creada al abrir una tabla y sin tocar.
    pub generated: bool,
    pub file: Option<TabFile>,
    /// Tiene cambios que no están en `file`.
    pub dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub active: String,
    pub tabs: Vec<SavedTab>,
}

#[derive(Debug, Serialize)]
pub struct Loaded {
    pub workspace: Option<Workspace>,
    /// `false` en una segunda ventana de la app: no guarda, para no pisar las
    /// pestañas de la primera.
    pub owner: bool,
    pub warning: Option<String>,
}

pub struct WorkspaceStore {
    path: PathBuf,
}

/// Bloqueo que mantiene la primera ventana mientras está abierta.
#[derive(Default)]
pub struct Owner(std::sync::Mutex<Option<File>>);

impl Owner {
    fn claim(&self, dir: &Path) -> Result<bool, String> {
        let mut held = self.0.lock().map_err(|e| e.to_string())?;
        if held.is_some() {
            return Ok(true);
        }
        let file = std::fs::create_dir_all(dir)
            .and_then(|()| File::options().create(true).truncate(false).write(true).open(dir.join("workspace.lock")))
            .map_err(|e| format!("No se pudieron preparar las pestañas guardadas: {e}"))?;
        // Si el disco no admite bloqueos se sigue como única ventana.
        if matches!(file.try_lock(), Err(TryLockError::WouldBlock)) {
            return Ok(false);
        }
        *held = Some(file);
        Ok(true)
    }

    fn is_held(&self) -> bool {
        self.0.lock().is_ok_and(|held| held.is_some())
    }
}

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_data_dir().map_err(|e| e.to_string())
}

pub async fn load(app: &AppHandle, owner: &Owner) -> Result<Loaded, String> {
    let dir = data_dir(app)?;
    if !owner.claim(&dir)? {
        return Ok(Loaded { workspace: None, owner: false, warning: None });
    }
    WorkspaceStore::new(&dir).load().await
}

pub async fn save(app: &AppHandle, owner: &Owner, workspace: Workspace) -> Result<Vec<String>, String> {
    if !owner.is_held() {
        return Err("DataSybil ya está abierto en otra ventana, que es la que conserva sus pestañas.".into());
    }
    WorkspaceStore::new(&data_dir(app)?).save(workspace).await
}

impl WorkspaceStore {
    pub fn new(dir: &Path) -> Self {
        Self { path: dir.join("workspace.json") }
    }

    pub async fn load(&self) -> Result<Loaded, String> {
        let _guard = FILE_LOCK.lock().await;
        let bytes = match tokio::fs::read(&self.path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Loaded { workspace: None, owner: true, warning: None });
            }
            Err(e) => return Err(format!("No se pudieron leer las pestañas guardadas: {e}")),
        };
        match serde_json::from_slice(&bytes) {
            Ok(workspace) => Ok(Loaded { workspace: Some(workspace), owner: true, warning: None }),
            Err(e) => {
                // Se aparta en vez de pisarlo: puede tener consultas recuperables.
                let aside = self.path.with_extension("damaged.json");
                tokio::fs::rename(&self.path, &aside)
                    .await
                    .map_err(|e| format!("No se pudo apartar el archivo de pestañas dañado: {e}"))?;
                Ok(Loaded {
                    workspace: None,
                    owner: true,
                    warning: Some(format!(
                        "Las pestañas guardadas estaban dañadas ({e}). Se conservó una copia en {}.",
                        aside.display()
                    )),
                })
            }
        }
    }

    /// Devuelve las pestañas cuyo texto se perdería al cerrar.
    pub async fn save(&self, mut workspace: Workspace) -> Result<Vec<String>, String> {
        let mut lost = Vec::new();
        for tab in &mut workspace.tabs {
            if tab.sql.as_deref().is_some_and(has_credentials) {
                tab.sql = None;
                // Sin cambios, el texto sigue en su archivo.
                if tab.file.is_none() || tab.dirty {
                    lost.push(tab.id.clone());
                }
            }
        }
        let json = serde_json::to_vec(&workspace).map_err(|e| e.to_string())?;
        let _guard = FILE_LOCK.lock().await;
        let error = |e: std::io::Error| format!("No se pudieron guardar las pestañas: {e}");
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(error)?;
        }
        let temporary: &Path = &self.path.with_extension("json.tmp");
        tokio::fs::write(temporary, json).await.map_err(error)?;
        tokio::fs::rename(temporary, &self.path).await.map_err(error)?;
        Ok(lost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: &str, sql: &str) -> SavedTab {
        SavedTab {
            id: id.into(),
            title: "Consola 1".into(),
            sql: Some(sql.into()),
            connection_id: Some("c".into()),
            generated: false,
            file: None,
            dirty: false,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("datasybil-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn conserva_las_pestanas_menos_las_contrasenas() {
        let dir = temp_dir("pestanas");
        let store = WorkspaceStore::new(&dir);
        assert!(store.load().await.unwrap().workspace.is_none());

        let secret = "CREATE USER a IDENTIFIED BY 'secreta'";
        let file = Some(TabFile { path: "a.sql".into(), stamp: "1-2".into(), bom: true, crlf: true });
        let mut clean = tab("limpia", secret);
        clean.file = file.clone();
        let mut dirty = tab("cambiada", secret);
        dirty.file = file;
        dirty.dirty = true;
        let tabs = vec![tab("normal", "SELECT 'ñ';\n"), tab("consola", secret), clean, dirty];
        let mut expected = Workspace { active: "normal".into(), tabs };
        assert_eq!(store.save(expected.clone()).await.unwrap(), ["consola", "cambiada"]);

        assert!(!std::fs::read_to_string(&store.path).unwrap().contains("secreta"));
        for t in &mut expected.tabs[1..] {
            t.sql = None;
        }
        assert_eq!(store.load().await.unwrap().workspace, Some(expected));

        // Dañado: se avisa y se aparta sin perderlo.
        std::fs::write(&store.path, "{\"active\":").unwrap();
        let loaded = store.load().await.unwrap();
        assert!(loaded.workspace.is_none() && loaded.warning.is_some());
        assert_eq!(std::fs::read_to_string(dir.join("workspace.damaged.json")).unwrap(), "{\"active\":");
        assert!(store.load().await.unwrap().warning.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn solo_una_ventana_guarda() {
        let dir = temp_dir("ventanas");
        let (first, second) = (Owner::default(), Owner::default());
        assert!(first.claim(&dir).unwrap() && first.claim(&dir).unwrap());
        assert!(!second.claim(&dir).unwrap() && !second.is_held());
        drop(first);
        assert!(second.claim(&dir).unwrap());
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
