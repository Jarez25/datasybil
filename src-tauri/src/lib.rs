pub mod backup;
pub mod db;
pub mod designer;
pub mod edit;
pub mod export;
pub mod history;
pub mod models;
pub mod routines;
pub mod sql_file;
pub mod sql_split;
pub mod ssh;
pub mod storage;
pub mod structure;
pub mod updates;
pub mod workspace;

use backup::{ExportOptions, ExportSummary, ImportSummary, Progress, SqlFileInfo};
use db::DatabaseManager;
use designer::{Design, Plan};
use edit::{ApplyResult, Change, EditColumn, EditSource};
use history::HistoryEntry;
use models::{ColumnInfo, ConnectionConfig, DatabaseMetadata, DriverType, QueryResult, SqlValidationResult, SshConfig};
use routines::{Routine, Script};
use serde_json::Value;
use sql_file::SqlFile;
use ssh::{HostKey, KnownHosts};
use std::path::Path;
use std::sync::Arc;
use structure::TableStructure;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use updates::{Available, Updates};
use workspace::{Loaded, Owner, Workspace};

#[tauri::command]
async fn get_saved_connections(app: AppHandle) -> Result<Vec<ConnectionConfig>, String> {
    storage::open_store(&app)?.load().await
}

#[tauri::command]
async fn save_connection(app: AppHandle, config: ConnectionConfig) -> Result<(), String> {
    let store = storage::open_store(&app)?;
    let old_ssh = saved_ssh(&store.load().await?, &config.id);
    store.save(config).await?;
    forget_unused_host(&app, old_ssh).await
}

#[tauri::command]
async fn delete_saved_connection(
    app: AppHandle,
    id: String,
    manager: State<'_, DatabaseManager>,
) -> Result<(), String> {
    let _ = manager.disconnect(&id).await;
    let store = storage::open_store(&app)?;
    let old_ssh = saved_ssh(&store.load().await?, &id);
    store.delete(&id).await?;
    forget_unused_host(&app, old_ssh).await
}

fn saved_ssh(connections: &[ConnectionConfig], id: &str) -> Option<SshConfig> {
    connections.iter().find(|c| c.id == id)?.ssh.clone()
}

/// Sin conexiones que lo usen, se olvida la identidad del servidor SSH.
async fn forget_unused_host(app: &AppHandle, ssh: Option<SshConfig>) -> Result<(), String> {
    if let Some(ssh) = ssh
        && !uses_ssh_host(&storage::open_store(app)?.load().await?, &ssh.host, ssh.port)
    {
        known_hosts(app)?.forget(&ssh.host, ssh.port).await?;
    }
    Ok(())
}

fn known_hosts(app: &AppHandle) -> Result<KnownHosts, String> {
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    Ok(KnownHosts::new(&dir))
}

fn uses_ssh_host(connections: &[ConnectionConfig], host: &str, port: u16) -> bool {
    connections
        .iter()
        .filter_map(|c| c.ssh.as_ref())
        .any(|s| s.port == port && s.host.trim().eq_ignore_ascii_case(host.trim()))
}

/// Guarda la identidad de un servidor SSH que el usuario acaba de aceptar.
#[tauri::command]
async fn trust_ssh_host(app: AppHandle, key: HostKey) -> Result<(), String> {
    let hosts = known_hosts(&app)?;
    // Una identidad anterior solo cuenta si alguna conexión guardada la usa.
    if !uses_ssh_host(&storage::open_store(&app)?.load().await?, &key.host, key.port) {
        hosts.forget(&key.host, key.port).await?;
    }
    hosts.trust(&key).await
}

#[tauri::command]
async fn pick_ssh_key() -> Option<String> {
    let mut dialog = rfd::AsyncFileDialog::new().set_title("Elegir clave privada SSH");
    if let Some(home) = std::env::home_dir() {
        dialog = dialog.set_directory(home.join(".ssh"));
    }
    dialog.pick_file().await.map(|f| f.path().to_string_lossy().into_owned())
}

#[tauri::command]
async fn is_connection_active(id: String, manager: State<'_, DatabaseManager>) -> Result<bool, String> {
    Ok(manager.is_connected(&id).await)
}

#[tauri::command]
async fn export_query_result(
    default_filename: String,
    format: String,
    columns: Vec<ColumnInfo>,
    rows: Vec<Vec<Value>>,
) -> Result<Option<String>, String> {
    export::export_results_dialog(&default_filename, &format, &columns, &rows).await
}

#[tauri::command]
async fn connect_db(
    app: AppHandle,
    mut config: ConnectionConfig,
    manager: State<'_, DatabaseManager>,
) -> Result<String, String> {
    if !matches!(config.driver, DriverType::Sqlite) {
        let store = storage::open_store(&app)?;
        store.fill_password(&mut config).await?;
        store.fill_ssh_password(&mut config).await?;
    }
    let host_key = match &config.ssh {
        Some(ssh) => known_hosts(&app)?.get(&ssh.host, ssh.port).await?,
        None => None,
    };
    manager.connect_with(config, host_key).await
}

#[tauri::command]
async fn disconnect_db(
    id: String,
    manager: State<'_, DatabaseManager>,
) -> Result<(), String> {
    manager.disconnect(&id).await
}

#[tauri::command]
async fn get_schema_metadata(
    id: String,
    manager: State<'_, DatabaseManager>,
) -> Result<DatabaseMetadata, String> {
    manager.get_schema_metadata(&id).await
}

#[tauri::command]
async fn execute_query(
    id: String,
    session_id: String,
    sql: String,
    manager: State<'_, DatabaseManager>,
) -> Result<QueryResult, String> {
    manager.execute_query(&id, &session_id, &sql).await
}

#[tauri::command]
async fn cancel_query(
    id: String,
    session_id: String,
    manager: State<'_, DatabaseManager>,
) -> Result<bool, String> {
    manager.cancel_query(&id, &session_id).await
}

#[tauri::command]
async fn prepare_edit(
    source: EditSource,
    manager: State<'_, DatabaseManager>,
) -> Result<Vec<EditColumn>, String> {
    manager.prepare_edit(source).await
}

#[tauri::command]
async fn preview_edits(
    source: EditSource,
    changes: Vec<Change>,
    manager: State<'_, DatabaseManager>,
) -> Result<Vec<String>, String> {
    manager.preview_edits(source, changes).await
}

#[tauri::command]
async fn apply_edits(
    source: EditSource,
    changes: Vec<Change>,
    reviewed: Vec<String>,
    manager: State<'_, DatabaseManager>,
) -> Result<ApplyResult, String> {
    manager.apply_edits(source, changes, reviewed).await
}

#[tauri::command]
async fn get_history(app: AppHandle) -> Result<Vec<HistoryEntry>, String> {
    history::open_history(&app)?.load().await
}

#[tauri::command]
async fn add_history(app: AppHandle, entry: HistoryEntry) -> Result<bool, String> {
    history::open_history(&app)?.add(&entry).await
}

#[tauri::command]
async fn clear_history(app: AppHandle) -> Result<(), String> {
    history::open_history(&app)?.clear().await
}

#[tauri::command]
async fn pick_backup_path(default_filename: String) -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Guardar respaldo como...")
        .set_file_name(default_filename)
        .add_filter("Archivo SQL (*.sql)", &["sql"])
        .save_file()
        .await
        .map(|f| f.path().to_string_lossy().into_owned())
}

#[tauri::command]
async fn pick_sql_file() -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Elegir archivo .sql")
        .add_filter("Archivo SQL (*.sql)", &["sql"])
        .add_filter("Todos los archivos (*.*)", &["*"])
        .pick_file()
        .await
        .map(|f| f.path().to_string_lossy().into_owned())
}

#[tauri::command]
async fn pick_save_path(default_filename: String) -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Guardar consulta como...")
        .set_file_name(default_filename)
        .add_filter("Archivo SQL (*.sql)", &["sql"])
        .add_filter("Todos los archivos (*.*)", &["*"])
        .save_file()
        .await
        .map(|f| f.path().to_string_lossy().into_owned())
}

#[tauri::command]
async fn open_sql_file(path: String) -> Result<SqlFile, String> {
    sql_file::open(Path::new(&path)).await
}

/// `None`: el archivo cambió desde `expected` y no se tocó.
#[tauri::command]
async fn save_sql_file(
    path: String,
    sql: String,
    bom: bool,
    crlf: bool,
    expected: Option<String>,
) -> Result<Option<String>, String> {
    sql_file::save(Path::new(&path), &sql, bom, crlf, expected.as_deref()).await
}

#[tauri::command]
async fn load_workspace(app: AppHandle, owner: State<'_, Owner>) -> Result<Loaded, String> {
    workspace::load(&app, &owner).await
}

#[tauri::command]
async fn save_workspace(
    app: AppHandle,
    owner: State<'_, Owner>,
    workspace: Workspace,
) -> Result<Vec<String>, String> {
    workspace::save(&app, &owner, workspace).await
}

#[tauri::command]
async fn inspect_sql(path: String, driver: DriverType) -> Result<SqlFileInfo, String> {
    backup::inspect_sql(Path::new(&path), driver).await
}

fn progress_to(channel: Channel<Progress>) -> backup::OnProgress {
    Arc::new(move |progress| {
        let _ = channel.send(progress);
    })
}

#[tauri::command]
async fn export_backup(
    id: String,
    session_id: String,
    schema: String,
    path: String,
    options: ExportOptions,
    on_progress: Channel<Progress>,
    manager: State<'_, DatabaseManager>,
) -> Result<ExportSummary, String> {
    manager
        .export_backup(&id, &session_id, &schema, Path::new(&path), options, progress_to(on_progress))
        .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn import_sql(
    id: String,
    session_id: String,
    schema: String,
    path: String,
    allow_other_databases: bool,
    on_progress: Channel<Progress>,
    manager: State<'_, DatabaseManager>,
) -> Result<ImportSummary, String> {
    manager
        .import_sql(&id, &session_id, &schema, Path::new(&path), allow_other_databases, progress_to(on_progress))
        .await
}

#[tauri::command]
async fn table_structure(
    id: String,
    session_id: String,
    schema: String,
    table: String,
    manager: State<'_, DatabaseManager>,
) -> Result<TableStructure, String> {
    manager.table_structure(&id, &session_id, &schema, &table).await
}

#[tauri::command]
async fn routine_script(
    id: String,
    session_id: String,
    routine: Routine,
    script: Script,
    manager: State<'_, DatabaseManager>,
) -> Result<String, String> {
    manager.routine_script(&id, &session_id, routine, script).await
}

#[tauri::command]
async fn load_design(
    id: String,
    session_id: String,
    schema: String,
    table: String,
    manager: State<'_, DatabaseManager>,
) -> Result<Design, String> {
    manager.load_design(&id, &session_id, &schema, &table).await
}

/// SQL que crearía la tabla (sin `old`) o que la llevaría de `old` a `new`.
#[tauri::command]
async fn plan_design(
    id: String,
    schema: String,
    old: Option<Design>,
    new: Design,
    manager: State<'_, DatabaseManager>,
) -> Result<Plan, String> {
    manager.plan_design(&id, &schema, old.as_ref(), &new).await
}

#[tauri::command]
async fn apply_design(
    id: String,
    session_id: String,
    schema: String,
    old: Option<Design>,
    new: Design,
    manager: State<'_, DatabaseManager>,
) -> Result<(), String> {
    manager.apply_design(&id, &session_id, &schema, old, &new).await
}

#[tauri::command]
async fn close_session(
    session_id: String,
    manager: State<'_, DatabaseManager>,
) -> Result<(), String> {
    manager.close_session(&session_id).await;
    Ok(())
}

#[tauri::command]
fn validate_sql(
    sql: String,
    driver: DriverType,
    manager: State<'_, DatabaseManager>,
) -> SqlValidationResult {
    manager.validate_sql(&sql, &driver)
}

#[tauri::command]
async fn create_demo_sqlite(manager: State<'_, DatabaseManager>) -> Result<String, String> {
    let id = "demo-sqlite".to_string();
    let config = ConnectionConfig {
        id: id.clone(),
        name: "Demo Store (SQLite)".to_string(),
        driver: DriverType::Sqlite,
        host: None,
        port: None,
        username: None,
        password: None,
        database: Some("demo.db".to_string()),
        file_path: Some(":memory:".to_string()),
        ssl_mode: None,
        ssh: None,
        create_if_missing: None,
    };

    manager.connect(config).await?;

    // Populate with demo tables & data (E-commerce / Users / Orders / Products)
    let init_sql = r#"
        CREATE TABLE users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            email TEXT UNIQUE NOT NULL,
            role TEXT DEFAULT 'developer',
            created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        );

        CREATE TABLE products (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            title TEXT NOT NULL,
            category TEXT NOT NULL,
            price REAL NOT NULL,
            stock INTEGER DEFAULT 0
        );

        CREATE TABLE orders (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id INTEGER REFERENCES users(id),
            product_id INTEGER REFERENCES products(id),
            quantity INTEGER NOT NULL,
            total_amount REAL NOT NULL,
            status TEXT DEFAULT 'completed',
            order_date TIMESTAMP DEFAULT CURRENT_TIMESTAMP
        );

        INSERT INTO users (name, email, role) VALUES 
            ('Ada Lovelace', 'ada@computing.org', 'admin'),
            ('Alan Turing', 'alan@bletchley.ac.uk', 'developer'),
            ('Grace Hopper', 'grace@navy.mil', 'architect'),
            ('Linus Torvalds', 'linus@kernel.org', 'maintainer'),
            ('Margaret Hamilton', 'margaret@mit.edu', 'lead');

        INSERT INTO products (title, category, price, stock) VALUES
            ('Mechanical Keyboard Pro', 'Hardware', 149.99, 45),
            ('UltraWide 4K Monitor', 'Display', 599.00, 18),
            ('Ergonomic Mesh Chair', 'Furniture', 320.50, 12),
            ('USB-C 10Gbps Dock', 'Accessories', 89.90, 80),
            ('Noise-Canceling Headset', 'Audio', 199.99, 30);

        INSERT INTO orders (user_id, product_id, quantity, total_amount, status) VALUES
            (1, 1, 2, 299.98, 'completed'),
            (2, 2, 1, 599.00, 'completed'),
            (3, 4, 3, 269.70, 'processing'),
            (4, 1, 1, 149.99, 'completed'),
            (5, 5, 2, 399.98, 'completed');
    "#;

    const SETUP_SESSION: &str = "demo-setup";
    manager.execute_query(&id, SETUP_SESSION, init_sql).await?;
    manager.close_session(SETUP_SESSION).await;

    Ok(id)
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<Available>, String> {
    updates::check(&app).await
}

/// Descarga y comprueba la versión nueva; se instala al cerrar la ventana.
#[tauri::command]
async fn download_update(app: AppHandle, on_progress: Channel<Progress>) -> Result<(), String> {
    updates::download(&app, progress_to(on_progress)).await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let db_manager = DatabaseManager::new();

    tauri::Builder::default()
        .manage(db_manager)
        .manage(Owner::default())
        .manage(Updates::default())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            updates::register(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_saved_connections,
            save_connection,
            delete_saved_connection,
            is_connection_active,
            connect_db,
            trust_ssh_host,
            pick_ssh_key,
            disconnect_db,
            get_schema_metadata,
            execute_query,
            cancel_query,
            close_session,
            prepare_edit,
            preview_edits,
            apply_edits,
            get_history,
            add_history,
            clear_history,
            pick_backup_path,
            pick_sql_file,
            pick_save_path,
            open_sql_file,
            save_sql_file,
            load_workspace,
            save_workspace,
            inspect_sql,
            export_backup,
            import_sql,
            table_structure,
            routine_script,
            load_design,
            plan_design,
            apply_design,
            validate_sql,
            create_demo_sqlite,
            export_query_result,
            check_update,
            download_update
        ])
        .build(tauri::generate_context!())
        .expect("error while running datasybil application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                updates::install_ready(app);
            }
        });
}
