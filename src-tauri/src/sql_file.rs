//! Abrir y guardar archivos `.sql` del editor.

use serde::Serialize;
use std::path::Path;
use std::time::UNIX_EPOCH;

/// Más grande no se edita con soltura; para eso está Importar.
const MAX_BYTES: u64 = 5 * 1024 * 1024;
const BOM: char = '\u{feff}';

#[derive(Debug, PartialEq, Serialize)]
pub struct SqlFile {
    /// Con saltos `\n`; al guardar vuelven los del archivo.
    pub sql: String,
    pub stamp: String,
    pub bom: bool,
    pub crlf: bool,
}

/// Identifica la versión del archivo; `None` si no existe.
async fn stamp(path: &Path) -> std::io::Result<Option<(String, u64)>> {
    match tokio::fs::metadata(path).await {
        Ok(meta) => {
            let modified = meta.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default();
            Ok(Some((format!("{}-{}", modified.as_nanos(), meta.len()), meta.len())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub async fn open(path: &Path) -> Result<SqlFile, String> {
    let error = |e: std::io::Error| format!("No se pudo abrir {}: {e}", path.display());
    // Antes de leer: un cambio posterior se detecta al guardar.
    let Some((stamp, len)) = stamp(path).await.map_err(error)? else {
        return Err(format!("No existe {}.", path.display()));
    };
    if len > MAX_BYTES {
        return Err(format!(
            "{} ocupa {} MB y el editor admite hasta {} MB. Para ejecutarlo usa Importar en el menú de la base de datos.",
            path.display(),
            len.div_ceil(1024 * 1024),
            MAX_BYTES / 1024 / 1024
        ));
    }
    let bytes = tokio::fs::read(path).await.map_err(error)?;
    let text = String::from_utf8(bytes).ok().filter(|t| !t.contains('\0')).ok_or_else(|| {
        format!(
            "{} no está en UTF-8 y podría dañarse al guardarlo. Ábrelo con el Bloc de notas y guárdalo con codificación UTF-8.",
            path.display()
        )
    })?;
    let (bom, text) = match text.strip_prefix(BOM) {
        Some(rest) => (true, rest),
        None => (false, text.as_str()),
    };
    let windows = text.matches("\r\n").count();
    Ok(SqlFile {
        sql: text.replace("\r\n", "\n").replace('\r', "\n"),
        stamp,
        bom,
        crlf: windows * 2 > text.matches('\n').count(),
    })
}

/// Devuelve la versión escrita, o `None` sin tocar nada si el archivo cambió
/// desde `expected`.
pub async fn save(
    path: &Path,
    sql: &str,
    bom: bool,
    crlf: bool,
    expected: Option<&str>,
) -> Result<Option<String>, String> {
    let error = |e: std::io::Error| format!("No se pudo guardar {}: {e}", path.display());
    if let (Some(expected), Some((now, _))) = (expected, stamp(path).await.map_err(error)?)
        && expected != now
    {
        return Ok(None);
    }
    let mut text = if bom { String::from(BOM) } else { String::new() };
    text.push_str(&if crlf { sql.replace('\n', "\r\n") } else { sql.to_string() });
    tokio::fs::write(path, text).await.map_err(error)?;
    let written = stamp(path).await.map_err(error)?;
    Ok(Some(written.map(|(s, _)| s).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn abre_y_guarda_sin_alterar_el_archivo() {
        let path = std::env::temp_dir().join(format!("datasybil-ñ {}.sql", std::process::id()));
        for original in ["", "SELECT 'ñ';", "a\nb\n", "a\r\nb\r\n", "\u{feff}a\r\nb"] {
            std::fs::write(&path, original).unwrap();
            let f = open(&path).await.unwrap();
            assert!(!f.sql.contains(['\r', BOM]));
            let new = save(&path, &f.sql, f.bom, f.crlf, Some(&f.stamp)).await.unwrap().unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert_eq!(open(&path).await.unwrap().stamp, new);
        }

        // Cambiado por otro programa: no se pisa sin permiso.
        let f = open(&path).await.unwrap();
        std::fs::write(&path, "de otro programa").unwrap();
        assert_eq!(save(&path, "mío", false, false, Some(&f.stamp)).await.unwrap(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "de otro programa");
        assert!(save(&path, "mío", false, false, None).await.unwrap().is_some());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mío");

        for bad in [&b"SELECT '\xf1'"[..], b"\xff\xfeS\0E\0", b"a\0b"] {
            std::fs::write(&path, bad).unwrap();
            assert!(open(&path).await.unwrap_err().contains("UTF-8"));
        }
        std::fs::File::create(&path).unwrap().set_len(MAX_BYTES + 1).unwrap();
        assert!(open(&path).await.unwrap_err().contains("6 MB"));

        // Borrado: guardar lo vuelve a crear.
        std::fs::remove_file(&path).unwrap();
        assert!(open(&path).await.unwrap_err().contains("No existe"));
        assert!(save(&path, "x", false, false, Some(&f.stamp)).await.unwrap().is_some());
        std::fs::remove_file(&path).unwrap();
    }
}
