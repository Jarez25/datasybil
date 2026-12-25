//! Historial de consultas: una línea JSON por ejecución, solo en este equipo.
//! Se guarda el SQL, nunca los resultados.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

static FILE_LOCK: Mutex<()> = Mutex::const_new(());
const MAX_ENTRIES: usize = 1000;
/// Un volcado pegado en el editor no debe acabar en el historial.
const MAX_SQL_BYTES: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Milisegundos desde 1970.
    pub at: i64,
    pub connection_id: String,
    pub connection_name: String,
    pub sql: String,
    pub ok: bool,
    pub summary: String,
}

pub struct History {
    path: PathBuf,
}

pub fn open_history(app: &AppHandle) -> Result<History, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(History {
        path: dir.join("history.jsonl"),
    })
}

/// Sentencias que llevan una contraseña escrita: no se guardan en disco.
pub(crate) fn has_credentials(sql: &str) -> bool {
    let upper = sql.to_uppercase();
    let words: Vec<&str> = upper
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    let account = words.windows(2).any(|w| {
        matches!(w[0], "CREATE" | "ALTER" | "SET" | "GRANT")
            && matches!(w[1], "USER" | "ROLE" | "PASSWORD")
    });
    (account && words.contains(&"PASSWORD"))
        || words
            .windows(2)
            .any(|w| w[0] == "IDENTIFIED" && matches!(w[1], "BY" | "WITH"))
        || words.contains(&"MASTER_PASSWORD")
        || words.contains(&"SOURCE_PASSWORD")
}

impl History {
    async fn read(&self) -> Result<Vec<HistoryEntry>, String> {
        match tokio::fs::read(&self.path).await {
            // Una línea a medias (corte de luz) no invalida el resto.
            Ok(bytes) => Ok(String::from_utf8_lossy(&bytes)
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("No se pudo leer el historial: {}", e)),
        }
    }

    /// Las más recientes primero. Aprovecha para recortar el archivo.
    pub async fn load(&self) -> Result<Vec<HistoryEntry>, String> {
        let _guard = FILE_LOCK.lock().await;
        let mut entries = self.read().await?;
        if entries.len() > MAX_ENTRIES {
            entries.drain(..entries.len() - MAX_ENTRIES);
            let mut text = String::new();
            for entry in &entries {
                text.push_str(&serde_json::to_string(entry).map_err(|e| e.to_string())?);
                text.push('\n');
            }
            let temporary: &Path = &self.path.with_extension("jsonl.tmp");
            let error = |e: std::io::Error| format!("No se pudo recortar el historial: {}", e);
            tokio::fs::write(temporary, text).await.map_err(error)?;
            tokio::fs::rename(temporary, &self.path).await.map_err(error)?;
        }
        entries.reverse();
        Ok(entries)
    }

    /// Devuelve `false` si la entrada no se guarda (contraseñas o demasiado larga).
    pub async fn add(&self, entry: &HistoryEntry) -> Result<bool, String> {
        if entry.sql.len() > MAX_SQL_BYTES || has_credentials(&entry.sql) {
            return Ok(false);
        }
        let _guard = FILE_LOCK.lock().await;
        let error = |e: std::io::Error| format!("No se pudo guardar el historial: {}", e);
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(error)?;
        }
        let line = serde_json::to_string(entry).map_err(|e| e.to_string())? + "\n";
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
            .map_err(error)?;
        file.write_all(line.as_bytes()).await.map_err(error)?;
        file.flush().await.map_err(error)?;
        Ok(true)
    }

    pub async fn clear(&self) -> Result<(), String> {
        let _guard = FILE_LOCK.lock().await;
        match tokio::fs::remove_file(&self.path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("No se pudo borrar el historial: {}", e))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(sql: &str) -> HistoryEntry {
        HistoryEntry {
            at: 1,
            connection_id: "c".into(),
            connection_name: "Local".into(),
            sql: sql.into(),
            ok: true,
            summary: "1 filas".into(),
        }
    }

    #[test]
    fn detecta_sentencias_con_contrasena() {
        for sql in [
            "CREATE USER a IDENTIFIED BY 'x'",
            "alter user a identified with mysql_native_password by 'x'",
            "ALTER ROLE a WITH PASSWORD 'x'",
            "SET PASSWORD = 'x'",
            "SELECT 1;\nCREATE ROLE a LOGIN PASSWORD 'x'",
        ] {
            assert!(has_credentials(sql), "{sql}");
        }
        for sql in [
            "SELECT password FROM users",
            "UPDATE users SET password_hash = 'x'",
            "DROP USER a",
        ] {
            assert!(!has_credentials(sql), "{sql}");
        }
    }

    #[tokio::test]
    async fn guarda_recorta_y_borra() {
        let path = std::env::temp_dir().join(format!("datasybil-hist-{}.jsonl", std::process::id()));
        let h = History { path: path.clone() };
        h.clear().await.unwrap();
        assert!(h.load().await.unwrap().is_empty());
        assert!(h.add(&entry("SELECT 1;\nSELECT 'ñ'")).await.unwrap());
        assert!(!h.add(&entry("CREATE USER a IDENTIFIED BY 'x'")).await.unwrap());
        assert_eq!(h.load().await.unwrap(), [entry("SELECT 1;\nSELECT 'ñ'")]);

        // Línea dañada en medio y exceso de entradas.
        let line = serde_json::to_string(&entry("viejo")).unwrap() + "\n";
        std::fs::write(&path, format!("{{\"at\":\n{}", line.repeat(MAX_ENTRIES + 5))).unwrap();
        h.add(&entry("nuevo")).await.unwrap();
        let entries = h.load().await.unwrap();
        assert_eq!((entries.len(), entries[0].sql.as_str()), (MAX_ENTRIES, "nuevo"));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), MAX_ENTRIES);
        h.clear().await.unwrap();
        assert!(!path.exists());
    }
}
