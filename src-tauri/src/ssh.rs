//! Túnel SSH: un puerto local cuyo tráfico sale por el servidor SSH hacia la
//! base de datos, como `ssh -L`.

use crate::models::SshConfig;
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{MethodKind, Preferred};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::{JoinHandle, JoinSet};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CHANNEL_TIMEOUT: Duration = Duration::from_secs(15);

/// Prefijo con el que la interfaz reconoce que debe preguntar por la
/// identidad del servidor; detrás va un `HostKey` en JSON.
pub const UNKNOWN_HOST: &str = "ssh-host-desconocido:";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostKey {
    pub host: String,
    pub port: u16,
    /// Clave pública en formato OpenSSH.
    pub key: String,
    pub fingerprint: String,
}

#[derive(Debug)]
pub enum TunnelError {
    /// Primera vez que se ve este servidor: hay que preguntar.
    Unknown(HostKey),
    /// La identidad no es la que se aceptó.
    Changed(HostKey),
    Other(String),
}

impl From<TunnelError> for String {
    fn from(e: TunnelError) -> Self {
        match e {
            TunnelError::Unknown(key) => {
                format!("{UNKNOWN_HOST}{}", serde_json::to_string(&key).unwrap_or_default())
            }
            TunnelError::Changed(key) => format!(
                "La identidad del servidor SSH {}:{} cambió. Puede ser una reinstalación del servidor o alguien interceptando la conexión, así que no se envió ninguna contraseña. Identidad nueva: {}. Confírmala con el administrador; si es correcta, elimina las conexiones que usan este servidor y créalas de nuevo.",
                key.host, key.port, key.fingerprint
            ),
            TunnelError::Other(e) => e,
        }
    }
}

impl From<russh::Error> for TunnelError {
    fn from(e: russh::Error) -> Self {
        TunnelError::Other(format!("Error de SSH: {e}"))
    }
}

/// Servidores SSH aceptados por el usuario (`host:puerto` → clave pública).
pub struct KnownHosts {
    path: PathBuf,
}

static KNOWN_LOCK: Mutex<()> = Mutex::const_new(());

fn host_id(host: &str, port: u16) -> String {
    format!("{}:{port}", host.trim().to_lowercase())
}

impl KnownHosts {
    pub fn new(dir: &Path) -> Self {
        Self { path: dir.join("ssh_hosts.json") }
    }

    async fn read(&self) -> Result<BTreeMap<String, String>, String> {
        match tokio::fs::read(&self.path).await {
            // Dañado no es lo mismo que vacío: se perdería la protección.
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("El archivo {} está dañado: {e}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(format!("No se pudo leer {}: {e}", self.path.display())),
        }
    }

    async fn write(&self, hosts: &BTreeMap<String, String>) -> Result<(), String> {
        let error = |e: std::io::Error| format!("No se pudo guardar {}: {e}", self.path.display());
        if let Some(dir) = self.path.parent() {
            tokio::fs::create_dir_all(dir).await.map_err(error)?;
        }
        let json = serde_json::to_vec_pretty(hosts).map_err(|e| e.to_string())?;
        let temporary = self.path.with_extension("json.tmp");
        tokio::fs::write(&temporary, json).await.map_err(error)?;
        tokio::fs::rename(&temporary, &self.path).await.map_err(error)
    }

    pub async fn get(&self, host: &str, port: u16) -> Result<Option<String>, String> {
        let _guard = KNOWN_LOCK.lock().await;
        Ok(self.read().await?.remove(&host_id(host, port)))
    }

    /// Nunca sustituye una identidad distinta ya aceptada.
    pub async fn trust(&self, key: &HostKey) -> Result<(), String> {
        PublicKey::from_openssh(&key.key).map_err(|e| format!("Clave no válida: {e}"))?;
        let _guard = KNOWN_LOCK.lock().await;
        let mut hosts = self.read().await?;
        let id = host_id(&key.host, key.port);
        if hosts.get(&id).is_some_and(|known| *known != key.key) {
            return Err("Ya hay otra identidad aceptada para este servidor SSH.".into());
        }
        hosts.insert(id, key.key.clone());
        self.write(&hosts).await
    }

    pub async fn forget(&self, host: &str, port: u16) -> Result<(), String> {
        let _guard = KNOWN_LOCK.lock().await;
        let mut hosts = self.read().await?;
        if hosts.remove(&host_id(host, port)).is_some() {
            self.write(&hosts).await?;
        }
        Ok(())
    }
}

struct Client {
    expected: Option<PublicKey>,
    presented: Arc<StdMutex<Option<PublicKey>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        *self.presented.lock().unwrap_or_else(|e| e.into_inner()) = Some(key.clone());
        Ok(self.expected.as_ref().is_some_and(|e| e.key_data() == key.key_data()))
    }
}

fn same_kind(a: &Algorithm, b: &Algorithm) -> bool {
    a == b || matches!((a, b), (Algorithm::Rsa { .. }, Algorithm::Rsa { .. }))
}

struct Login {
    ssh: SshConfig,
    expected: Option<PublicKey>,
}

impl Login {
    /// Comprueba la identidad del servidor antes de enviar credencial alguna.
    async fn connect(&self) -> Result<Handle<Client>, TunnelError> {
        tokio::time::timeout(CONNECT_TIMEOUT, self.connect_now())
            .await
            .map_err(|_| TunnelError::Other("El servidor SSH no respondió a tiempo.".into()))?
    }

    async fn connect_now(&self) -> Result<Handle<Client>, TunnelError> {
        let ssh = &self.ssh;
        let mut preferred = Preferred::DEFAULT;
        let mut keys = preferred.key.into_owned();
        if let Some(expected) = &self.expected {
            // Un servidor tiene varias claves: se pide la del tipo aceptado.
            keys.sort_by_key(|k| !same_kind(k, &expected.algorithm()));
        }
        preferred.key = keys.into();
        let mut config = client::Config::default();
        config.keepalive_interval = Some(Duration::from_secs(20));
        config.keepalive_max = 3;
        config.nodelay = true;
        config.preferred = preferred;
        let presented = Arc::new(StdMutex::new(None));
        let handler = Client { expected: self.expected.clone(), presented: presented.clone() };
        let stream = TcpStream::connect((ssh.host.trim(), ssh.port)).await.map_err(|e| {
            TunnelError::Other(format!("No se pudo llegar al servidor SSH {}:{}: {e}", ssh.host, ssh.port))
        })?;
        let _ = stream.set_nodelay(true);
        let mut handle = match client::connect_stream(Arc::new(config), stream, handler).await {
            Ok(handle) => handle,
            Err(e) => {
                let key = presented.lock().unwrap_or_else(|e| e.into_inner()).take();
                return Err(match key {
                    Some(key) if self.expected.as_ref().is_none_or(|x| x.key_data() != key.key_data()) => {
                        // Sin el comentario: no forma parte de la identidad.
                        let plain = PublicKey::from(key.key_data().clone());
                        let host_key = HostKey {
                            host: ssh.host.trim().to_string(),
                            port: ssh.port,
                            key: plain.to_openssh().map_err(|e| TunnelError::Other(e.to_string()))?,
                            fingerprint: format!("{} {}", key.algorithm(), key.fingerprint(HashAlg::Sha256)),
                        };
                        if self.expected.is_some() {
                            TunnelError::Changed(host_key)
                        } else {
                            TunnelError::Unknown(host_key)
                        }
                    }
                    _ => e.into(),
                });
            }
        };
        self.authenticate(&mut handle).await?;
        Ok(handle)
    }

    async fn authenticate(&self, handle: &mut Handle<Client>) -> Result<(), TunnelError> {
        let ssh = &self.ssh;
        let secret = ssh.password.clone().unwrap_or_default();
        let result = match ssh.key_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            Some(path) => {
                let key = load_key(path, &secret).await.map_err(TunnelError::Other)?;
                let hash = handle.best_supported_rsa_hash().await?.flatten();
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
                handle.authenticate_publickey(&ssh.username, key).await?
            }
            None => {
                let result = handle.authenticate_password(&ssh.username, &secret).await?;
                match &result {
                    // Muchos servidores piden la contraseña solo de este modo.
                    AuthResult::Failure { remaining_methods, partial_success: false }
                        if remaining_methods.contains(&MethodKind::KeyboardInteractive)
                            && !remaining_methods.contains(&MethodKind::Password) =>
                    {
                        keyboard_interactive(handle, &ssh.username, &secret).await?
                    }
                    _ => result,
                }
            }
        };
        match result {
            AuthResult::Success => Ok(()),
            AuthResult::Failure { partial_success: true, .. } => Err(TunnelError::Other(
                "El servidor SSH pide un segundo factor, que todavía no está soportado.".into(),
            )),
            AuthResult::Failure { .. } => Err(TunnelError::Other(format!(
                "El servidor SSH rechazó {} del usuario «{}».",
                if ssh.key_path.as_deref().is_some_and(|p| !p.trim().is_empty()) { "la clave" } else { "la contraseña" },
                ssh.username
            ))),
        }
    }
}

async fn keyboard_interactive(
    handle: &mut Handle<Client>,
    user: &str,
    secret: &str,
) -> Result<AuthResult, TunnelError> {
    let mut answer = handle.authenticate_keyboard_interactive_start(user, None).await?;
    let mut sent = false;
    loop {
        let responses = match answer {
            KeyboardInteractiveAuthResponse::Success => return Ok(AuthResult::Success),
            KeyboardInteractiveAuthResponse::Failure { remaining_methods, partial_success } => {
                return Ok(AuthResult::Failure { remaining_methods, partial_success });
            }
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } if prompts.is_empty() => Vec::new(),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. }
                if prompts.len() == 1 && !prompts[0].echo && !sent =>
            {
                sent = true;
                vec![secret.to_string()]
            }
            KeyboardInteractiveAuthResponse::InfoRequest { .. } => {
                return Err(TunnelError::Other(
                    "El servidor SSH pide datos además de la contraseña, y eso todavía no está soportado.".into(),
                ));
            }
        };
        answer = handle.authenticate_keyboard_interactive_respond(responses).await?;
    }
}

async fn load_key(path: &str, passphrase: &str) -> Result<russh::keys::PrivateKey, String> {
    let (path, passphrase) = (path.to_string(), passphrase.to_string());
    // Descifrar la clave es lento a propósito: fuera del hilo asíncrono.
    tokio::task::spawn_blocking(move || {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("No se pudo leer la clave SSH {path}: {e}"))?;
        if text.trim_start().starts_with("ssh-") {
            return Err(format!("{path} es la clave pública. Elige la privada (el archivo sin .pub)."));
        }
        let secret = (!passphrase.is_empty()).then_some(passphrase.as_str());
        russh::keys::decode_secret_key(&text, secret).map_err(|e| match e {
            russh::keys::Error::KeyIsEncrypted => "La clave SSH está protegida: escribe su frase.".to_string(),
            _ if secret.is_some() => format!("No se pudo abrir la clave SSH; comprueba la frase ({e})."),
            _ => format!("No se pudo abrir la clave SSH: {e}."),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

struct Forward {
    login: Login,
    handle: Mutex<Option<Arc<Handle<Client>>>>,
    host: String,
    port: u16,
    failure: watch::Sender<Option<String>>,
}

impl Forward {
    async fn handle(&self) -> Result<Arc<Handle<Client>>, String> {
        let mut slot = self.handle.lock().await;
        if let Some(handle) = slot.as_ref().filter(|h| !h.is_closed()) {
            return Ok(handle.clone());
        }
        let handle = Arc::new(self.login.connect().await.map_err(String::from)?);
        *slot = Some(handle.clone());
        Ok(handle)
    }

    async fn discard(&self, stale: &Arc<Handle<Client>>) {
        let mut slot = self.handle.lock().await;
        if slot.as_ref().is_some_and(|h| Arc::ptr_eq(h, stale)) {
            *slot = None;
        }
    }

    async fn serve(&self, socket: &mut TcpStream) -> Result<(), String> {
        for last_try in [false, true] {
            let handle = self.handle().await?;
            let opening = handle.channel_open_direct_tcpip(self.host.clone(), self.port.into(), "127.0.0.1", 0);
            match tokio::time::timeout(CHANNEL_TIMEOUT, opening).await {
                Ok(Ok(channel)) => {
                    let mut stream = channel.into_stream();
                    // Que se corte a mitad ya lo cuenta el motor de datos.
                    let _ = tokio::io::copy_bidirectional(socket, &mut stream).await;
                    return Ok(());
                }
                Ok(Err(russh::Error::ChannelOpenFailure(reason))) => {
                    return Err(format!(
                        "El túnel SSH funciona, pero el servidor SSH no pudo llegar a {}:{} ({reason:?}).",
                        self.host, self.port
                    ));
                }
                // Tras suspender el equipo la conexión puede estar muerta sin
                // saberlo: se abre otra una vez.
                Ok(Err(_)) | Err(_) if !last_try => self.discard(&handle).await,
                Ok(Err(e)) => return Err(format!("Error de SSH: {e}")),
                Err(_) => return Err("El servidor SSH dejó de responder.".into()),
            }
        }
        Ok(())
    }
}

/// Se cierra al soltarlo, junto con todo lo que pasaba por él.
pub struct Tunnel {
    pub port: u16,
    failure: watch::Receiver<Option<String>>,
    task: JoinHandle<()>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Tunnel {
    /// `known`: clave pública aceptada antes para este servidor.
    pub async fn open(
        ssh: &SshConfig,
        known: Option<&str>,
        host: &str,
        port: u16,
    ) -> Result<Self, TunnelError> {
        let expected = known
            .map(PublicKey::from_openssh)
            .transpose()
            .map_err(|e| TunnelError::Other(format!("La identidad guardada del servidor SSH no es válida: {e}")))?;
        let login = Login { ssh: ssh.clone(), expected };
        let handle = login.connect().await?;
        // Solo este equipo puede usar el puerto.
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| TunnelError::Other(format!("No se pudo abrir el túnel: {e}")))?;
        let local = listener.local_addr().map_err(|e| TunnelError::Other(e.to_string()))?.port();
        let (sender, failure) = watch::channel(None);
        let forward = Arc::new(Forward {
            login,
            handle: Mutex::new(Some(Arc::new(handle))),
            host: host.to_string(),
            port,
            failure: sender,
        });
        let task = tokio::spawn(async move {
            // Al abortar esta tarea se abortan también las suyas.
            let mut open = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((mut socket, _)) => {
                            let _ = socket.set_nodelay(true);
                            let forward = forward.clone();
                            open.spawn(async move {
                                // El motivo se anota antes de cortar al motor de datos.
                                if let Err(e) = forward.serve(&mut socket).await {
                                    forward.failure.send_replace(Some(e));
                                }
                            });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                    },
                    Some(_) = open.join_next(), if !open.is_empty() => {}
                }
            }
        });
        Ok(Self { port: local, failure, task })
    }

    /// Espera a que el túnel no pueda llegar a la base y dice por qué: el
    /// motor de datos solo vería una conexión cortada.
    pub fn failed(&self) -> impl Future<Output = String> + Send + 'static {
        let mut failure = self.failure.clone();
        failure.mark_unchanged();
        async move {
            loop {
                if failure.changed().await.is_err() {
                    return "El túnel SSH se cerró.".into();
                }
                if let Some(e) = failure.borrow_and_update().clone() {
                    return e;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DatabaseManager;
    use serde_json::{Value, json};

    fn known(name: &str) -> KnownHosts {
        let dir = std::env::temp_dir().join(format!("datasybil-ssh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        KnownHosts::new(&dir)
    }

    fn host_key(key: &str) -> HostKey {
        HostKey { host: "Servidor".into(), port: 22, key: key.into(), fingerprint: String::new() }
    }

    const A: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const B: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    #[tokio::test]
    async fn identidades_aceptadas() {
        let hosts = known("lista");
        assert_eq!(hosts.get("servidor", 22).await.unwrap(), None);
        hosts.trust(&host_key(A)).await.unwrap();
        assert_eq!(hosts.get("SERVIDOR", 22).await.unwrap().as_deref(), Some(A));
        assert_eq!(hosts.get("servidor", 23).await.unwrap(), None);
        assert!(hosts.trust(&host_key(B)).await.is_err());
        assert!(hosts.trust(&host_key("basura")).await.is_err());
        hosts.forget("servidor", 22).await.unwrap();
        hosts.trust(&host_key(B)).await.unwrap();
        std::fs::write(&hosts.path, "{roto").unwrap();
        assert!(hosts.get("servidor", 22).await.is_err());
    }

    /// `DATASYBIL_TEST_SSH=puerto,usuario,clave,carpeta`: servidor SSH en
    /// 127.0.0.1 que llega a un PostgreSQL llamado `ds-pg`; en la carpeta,
    /// `id_ed` (con la frase «frase ñ») e `id_rsa`.
    #[tokio::test]
    #[ignore]
    async fn ssh_real() {
        let settings = std::env::var("DATASYBIL_TEST_SSH").unwrap();
        let p: Vec<String> = settings.split(',').map(str::to_string).collect();
        let config = |ssh: Value, host: &str| {
            let mut s = json!({"host": "127.0.0.1", "port": p[0].parse::<u16>().unwrap(), "username": p[1]});
            s.as_object_mut().unwrap().extend(ssh.as_object().unwrap().clone());
            serde_json::from_value(json!({
                "id": "c", "name": "c", "driver": "postgres", "host": host, "port": 5432,
                "username": "postgres", "password": "cl@ve de/prueba", "ssl_mode": "prefer", "ssh": s
            }))
            .unwrap()
        };
        let password = json!({"password": p[2]});
        let m = Arc::new(DatabaseManager::new());

        // Desconocido: pregunta y no conecta, aunque la contraseña sea buena.
        let e = m.connect(config(password.clone(), "ds-pg")).await.unwrap_err();
        let key: HostKey = serde_json::from_str(e.strip_prefix(UNKNOWN_HOST).expect(&e)).unwrap();
        assert!(key.fingerprint.contains("SHA256:"), "{key:?}");
        assert!(!m.is_connected("c").await);
        // Otra identidad: se niega.
        let e = m.connect_with(config(password.clone(), "ds-pg"), Some(A.into())).await.unwrap_err();
        assert!(e.contains("cambió"), "{e}");

        let trusted = Some(key.key.clone());
        let ed = format!("{}/id_ed", p[3]);
        for auth in [
            password.clone(),
            json!({"key_path": ed, "password": "frase ñ"}),
            json!({"key_path": format!("{}/id_rsa", p[3])}),
        ] {
            m.connect_with(config(auth.clone(), "ds-pg"), trusted.clone()).await.unwrap_or_else(|e| panic!("{auth}: {e}"));
            let r = m.execute_query("c", "t", "SELECT 7 AS x, repeat('ñ', 3000000) AS y").await.unwrap();
            assert_eq!(r.rows[0][0], json!(7));
            assert_eq!(r.rows[0][1].as_str().unwrap().chars().count(), 3_000_000);
        }
        for (auth, host, expected) in [
            (json!({"password": "mala"}), "ds-pg", "rechazó la contraseña"),
            (json!({"key_path": ed}), "ds-pg", "escribe su frase"),
            (json!({"key_path": ed, "password": "mala"}), "ds-pg", "comprueba la frase"),
            (json!({"key_path": format!("{ed}.pub")}), "ds-pg", "clave pública"),
            (json!({"key_path": "no-existe"}), "ds-pg", "No se pudo leer"),
            (password.clone(), "no-existe", "no pudo llegar a no-existe:5432"),
        ] {
            let start = std::time::Instant::now();
            let e = m.connect_with(config(auth, host), trusted.clone()).await.unwrap_err();
            assert!(e.contains(expected), "{e}");
            assert!(start.elapsed() < Duration::from_secs(12), "{expected}: {:?}", start.elapsed());
        }

        // Cancelar pasa también por el túnel.
        let task = {
            let m = m.clone();
            tokio::spawn(async move { m.execute_query("c", "lenta", "SELECT pg_sleep(30)").await })
        };
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(m.cancel_query("c", "lenta").await.unwrap());
        assert!(task.await.unwrap().unwrap_err().contains("cancelada"));

        // Se corta el SSH: la siguiente consulta abre otro túnel sola.
        if let Ok(command) = std::env::var("DATASYBIL_TEST_SSH_CORTAR") {
            let mut parts = command.split('|');
            let out = std::process::Command::new(parts.next().unwrap()).args(parts).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let e = m.execute_query("c", "t", "SELECT 1").await.unwrap_err();
            assert!(e.contains("Se perdió la conexión"), "{e}");
            assert_eq!(m.execute_query("c", "t", "SELECT 2").await.unwrap().rows[0][0], json!(2));
            m.execute_query("c", "otra", "SELECT 3").await.unwrap();
        }

        // Al desconectar, el puerto local deja de aceptar.
        let port = m.tunnel_port("c").await.unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_ok());
        m.disconnect("c").await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    /// Además de lo anterior, el servidor SSH ve en su `localhost` el MySQL
    /// de `DATASYBIL_TEST_MYSQL` (`ssh -R`).
    #[tokio::test]
    #[ignore]
    async fn mysql_por_ssh() {
        let settings = std::env::var("DATASYBIL_TEST_SSH").unwrap();
        let s: Vec<&str> = settings.split(',').collect();
        let settings = std::env::var("DATASYBIL_TEST_MYSQL").unwrap();
        let d: Vec<&str> = settings.split(',').collect();
        let config: crate::models::ConnectionConfig = serde_json::from_value(json!({
            "id": "c", "name": "c", "driver": "mysql", "host": "localhost",
            "port": d[0].parse::<u16>().unwrap(), "username": d[1], "password": d[2],
            "ssh": {"host": "127.0.0.1", "port": s[0].parse::<u16>().unwrap(), "username": s[1], "password": s[2]}
        }))
        .unwrap();
        let m = DatabaseManager::new();
        let e = m.connect(config.clone()).await.unwrap_err();
        let key: HostKey = serde_json::from_str(e.strip_prefix(UNKNOWN_HOST).expect(&e)).unwrap();
        m.connect_with(config, Some(key.key)).await.unwrap();
        let r = m.execute_query("c", "t", "SELECT @@port, repeat('ñ', 1000000)").await.unwrap();
        assert_eq!(r.rows[0][0].to_string().trim_matches('"'), d[0]);
        assert_eq!(r.rows[0][1].as_str().unwrap().chars().count(), 1_000_000);
    }
}
