use crate::models::ConnectionConfig;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

/// Evita que dos guardados simultáneos se pisen.
static FILE_LOCK: Mutex<()> = Mutex::const_new(());

/// Almacén de contraseñas. En la app es el del sistema operativo.
pub trait SecretStore: Clone + Send + 'static {
    fn get(&self, id: &str) -> Result<Option<String>, String>;
    fn set(&self, id: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, id: &str) -> Result<(), String>;
}

/// Administrador de credenciales de Windows / Secret Service de Linux.
#[derive(Clone)]
pub struct SystemSecrets {
    service: String,
}

impl SystemSecrets {
    fn entry(&self, id: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(&self.service, id).map_err(secret_error)
    }
}

fn secret_error(e: keyring::Error) -> String {
    format!("Error en el almacén seguro de contraseñas: {}", e)
}

impl SecretStore for SystemSecrets {
    fn get(&self, id: &str) -> Result<Option<String>, String> {
        match self.entry(id)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(secret_error(e)),
        }
    }

    fn set(&self, id: &str, secret: &str) -> Result<(), String> {
        self.entry(id)?.set_password(secret).map_err(secret_error)
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        match self.entry(id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(secret_error(e)),
        }
    }
}

/// Nombre en el almacén de la contraseña o frase del túnel SSH.
fn ssh_secret_id(id: &str) -> String {
    format!("{id}.ssh")
}

/// Conexiones guardadas: los datos van a un JSON y las contraseñas a `S`.
pub struct ConnectionStore<S> {
    path: PathBuf,
    secrets: S,
}

pub fn open_store(app: &AppHandle) -> Result<ConnectionStore<SystemSecrets>, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("Error obteniendo directorio de configuración: {}", e))?;
    Ok(ConnectionStore {
        path: dir.join("connections.json"),
        secrets: SystemSecrets {
            service: app.config().identifier.clone(),
        },
    })
}

impl<S: SecretStore> ConnectionStore<S> {
    /// El almacén del sistema es bloqueante: se usa fuera del hilo asíncrono.
    async fn with_secrets<T: Send + 'static>(
        &self,
        action: impl FnOnce(S) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let secrets = self.secrets.clone();
        tokio::task::spawn_blocking(move || action(secrets))
            .await
            .map_err(|e| e.to_string())?
    }

    async fn set_secret(&self, id: &str, secret: String) -> Result<(), String> {
        let id = id.to_string();
        self.with_secrets(move |s| {
            if secret.is_empty() {
                s.delete(&id)
            } else {
                s.set(&id, &secret)
            }
        })
        .await
    }

    async fn read(&self) -> Result<Vec<ConnectionConfig>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let bytes = tokio::fs::read(&self.path)
            .await
            .map_err(|e| format!("Error leyendo archivo de conexiones: {}", e))?;
        // Si está dañado se avisa: tratarlo como vacío haría perder todo al guardar.
        serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "El archivo de conexiones está dañado ({}): {}",
                self.path.display(),
                e
            )
        })
    }

    async fn write(&self, configs: &[ConnectionConfig]) -> Result<(), String> {
        let error = |e: std::io::Error| format!("Error guardando archivo de conexiones: {}", e);
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(error)?;
        }
        let json = serde_json::to_vec_pretty(configs)
            .map_err(|e| format!("Error serializando conexiones: {}", e))?;
        // Se escribe aparte y se renombra para no dejar el archivo a medias.
        let temporary: &Path = &self.path.with_extension("json.tmp");
        tokio::fs::write(temporary, json).await.map_err(error)?;
        tokio::fs::rename(temporary, &self.path)
            .await
            .map_err(error)
    }

    /// Devuelve las conexiones sin contraseña. Las que sigan en texto plano
    /// (versiones anteriores) se pasan al almacén seguro.
    pub async fn load(&self) -> Result<Vec<ConnectionConfig>, String> {
        let _guard = FILE_LOCK.lock().await;
        let mut configs = self.read().await?;

        let mut migrated = false;
        for config in configs.iter_mut() {
            if let Some(password) = config.password.clone() {
                match self.set_secret(&config.id, password).await {
                    Ok(()) => {
                        config.password = None;
                        migrated = true;
                    }
                    // Se deja en el archivo para no perderla; se reintenta al abrir.
                    Err(e) => {
                        eprintln!("No se pudo migrar la contraseña de {}: {}", config.name, e)
                    }
                }
            }
        }
        if migrated {
            self.write(&configs).await?;
        }
        for config in configs.iter_mut() {
            config.password = None;
        }
        Ok(configs)
    }

    pub async fn save(&self, mut config: ConnectionConfig) -> Result<(), String> {
        let _guard = FILE_LOCK.lock().await;
        let mut configs = self.read().await?;

        if let Some(password) = config.password.take() {
            self.set_secret(&config.id, password).await?;
        }
        // Sin contraseña indicada se conserva la guardada; sin túnel, sobra.
        let ssh_password = match config.ssh.as_mut() {
            Some(ssh) => ssh.password.take(),
            None => Some(String::new()),
        };
        if let Some(password) = ssh_password {
            self.set_secret(&ssh_secret_id(&config.id), password).await?;
        }
        config.create_if_missing = None;

        if let Some(existing) = configs.iter_mut().find(|c| c.id == config.id) {
            *existing = config;
        } else {
            configs.push(config);
        }
        self.write(&configs).await
    }

    pub async fn delete(&self, id: &str) -> Result<(), String> {
        let _guard = FILE_LOCK.lock().await;
        let mut configs = self.read().await?;
        configs.retain(|c| c.id != id);
        self.write(&configs).await?;
        self.set_secret(&ssh_secret_id(id), String::new()).await?;
        self.set_secret(id, String::new()).await
    }

    /// Completa la contraseña o frase del túnel SSH.
    pub async fn fill_ssh_password(&self, config: &mut ConnectionConfig) -> Result<(), String> {
        if let Some(ssh) = config.ssh.as_mut().filter(|ssh| ssh.password.is_none()) {
            let id = ssh_secret_id(&config.id);
            ssh.password = self.with_secrets(move |s| s.get(&id)).await?;
        }
        Ok(())
    }

    /// Completa la contraseña de una conexión guardada.
    pub async fn fill_password(&self, config: &mut ConnectionConfig) -> Result<(), String> {
        if config.password.is_some() {
            return Ok(());
        }
        let id = config.id.clone();
        config.password = self.with_secrets(move |s| s.get(&id)).await?;
        if config.password.is_none() {
            // Puede seguir en el archivo si la migración falló.
            let configs = self.read().await?;
            config.password = configs
                .into_iter()
                .find(|c| c.id == config.id)
                .and_then(|c| c.password);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DriverType;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};

    #[derive(Clone, Default)]
    struct FakeSecrets {
        saved: Arc<StdMutex<HashMap<String, String>>>,
        broken: bool,
    }

    impl SecretStore for FakeSecrets {
        fn get(&self, id: &str) -> Result<Option<String>, String> {
            if self.broken {
                return Ok(None);
            }
            Ok(self.saved.lock().unwrap().get(id).cloned())
        }
        fn set(&self, id: &str, secret: &str) -> Result<(), String> {
            if self.broken {
                return Err("no disponible".into());
            }
            self.saved.lock().unwrap().insert(id.into(), secret.into());
            Ok(())
        }
        fn delete(&self, id: &str) -> Result<(), String> {
            self.saved.lock().unwrap().remove(id);
            Ok(())
        }
    }

    fn store(name: &str, secrets: FakeSecrets) -> ConnectionStore<FakeSecrets> {
        let dir = std::env::temp_dir().join(format!("datasybil-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        ConnectionStore {
            path: dir.join("connections.json"),
            secrets,
        }
    }

    fn config(id: &str, password: Option<&str>) -> ConnectionConfig {
        ConnectionConfig {
            id: id.into(),
            name: id.into(),
            driver: DriverType::MySql,
            host: Some("localhost".into()),
            port: Some(3306),
            username: Some("root".into()),
            password: password.map(Into::into),
            database: None,
            file_path: None,
            ssl_mode: None,
            ssh: None,
            create_if_missing: Some(true),
        }
    }

    #[tokio::test]
    async fn la_contrasena_no_llega_al_archivo_y_se_recupera() {
        let store = store("guardar", FakeSecrets::default());
        store.save(config("a", Some("s3creta ñ"))).await.unwrap();

        let file = std::fs::read_to_string(&store.path).unwrap();
        assert!(!file.contains("s3creta"));
        assert!(!file.contains("create_if_missing"));

        let mut loaded = store.load().await.unwrap().remove(0);
        assert_eq!(loaded.password, None);
        store.fill_password(&mut loaded).await.unwrap();
        assert_eq!(loaded.password.as_deref(), Some("s3creta ñ"));

        store.delete("a").await.unwrap();
        assert!(store.load().await.unwrap().is_empty());
        assert!(store.secrets.saved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn la_clave_del_tunel_tampoco_llega_al_archivo() {
        let store = store("ssh", FakeSecrets::default());
        let mut c = config("a", Some("base"));
        c.ssh = Some(crate::models::SshConfig {
            host: "servidor".into(),
            port: 22,
            username: "ana".into(),
            key_path: Some("C:/id".into()),
            password: Some("fr4se ñ".into()),
        });
        store.save(c).await.unwrap();
        assert!(!std::fs::read_to_string(&store.path).unwrap().contains("fr4se"));
        let mut loaded = store.load().await.unwrap().remove(0);
        assert_eq!(loaded.ssh.as_ref().unwrap().password, None);
        store.fill_ssh_password(&mut loaded).await.unwrap();
        store.fill_password(&mut loaded).await.unwrap();
        assert_eq!(loaded.ssh.unwrap().password.as_deref(), Some("fr4se ñ"));
        assert_eq!(loaded.password.as_deref(), Some("base"));

        // Editar sin escribir contraseñas conserva las dos y no duplica.
        let mut edited = store.load().await.unwrap().remove(0);
        edited.name = "Otro nombre".into();
        store.save(edited).await.unwrap();
        let mut all = store.load().await.unwrap();
        assert_eq!(all.len(), 1);
        let mut edited = all.remove(0);
        assert_eq!(edited.name, "Otro nombre");
        store.fill_password(&mut edited).await.unwrap();
        store.fill_ssh_password(&mut edited).await.unwrap();
        assert_eq!(edited.password.as_deref(), Some("base"));
        assert_eq!(edited.ssh.as_ref().unwrap().password.as_deref(), Some("fr4se ñ"));

        // Al quitar el túnel se borra solo su clave.
        edited.password = None;
        edited.ssh = None;
        store.save(edited).await.unwrap();
        assert_eq!(store.secrets.get("a").unwrap().as_deref(), Some("base"));
        assert_eq!(store.secrets.get(&ssh_secret_id("a")).unwrap(), None);
        store.delete("a").await.unwrap();
        assert!(store.secrets.saved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn migra_las_contrasenas_en_texto_plano() {
        let store = store("migrar", FakeSecrets::default());
        let old = serde_json::to_vec(&vec![config("vieja", Some("plana"))]).unwrap();
        std::fs::write(&store.path, old).unwrap();

        store.load().await.unwrap();
        assert!(
            !std::fs::read_to_string(&store.path)
                .unwrap()
                .contains("plana")
        );
        assert_eq!(
            store.secrets.get("vieja").unwrap().as_deref(),
            Some("plana")
        );
    }

    #[tokio::test]
    async fn si_la_migracion_falla_no_se_pierde_la_contrasena() {
        let broken = FakeSecrets {
            broken: true,
            ..Default::default()
        };
        let store = store("migrar-falla", broken);
        let old = serde_json::to_vec(&vec![config("vieja", Some("plana"))]).unwrap();
        std::fs::write(&store.path, old).unwrap();

        let mut loaded = store.load().await.unwrap().remove(0);
        assert_eq!(loaded.password, None);
        store.fill_password(&mut loaded).await.unwrap();
        assert_eq!(loaded.password.as_deref(), Some("plana"));
    }

    #[tokio::test]
    async fn un_archivo_danado_no_se_sobrescribe() {
        let store = store("danado", FakeSecrets::default());
        std::fs::write(&store.path, "{roto").unwrap();
        assert!(store.save(config("a", None)).await.is_err());
        assert_eq!(std::fs::read_to_string(&store.path).unwrap(), "{roto");
    }

    /// Usa el almacén real del sistema: `cargo test -- --ignored almacen_real`.
    #[test]
    #[ignore]
    fn almacen_real() {
        let secrets = SystemSecrets {
            service: "com.datasybil.prueba".into(),
        };
        secrets.set("prueba", "clave ñ 'x'").unwrap();
        assert_eq!(
            secrets.get("prueba").unwrap().as_deref(),
            Some("clave ñ 'x'")
        );
        secrets.delete("prueba").unwrap();
        assert_eq!(secrets.get("prueba").unwrap(), None);
    }
}
