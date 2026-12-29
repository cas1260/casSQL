//! Repositório de Consultas (Query Store).
//!
//! Cada banco tem um arquivo próprio em `<pasta de dados>/query_store`, fora do catálogo e do WAL: a 0.2.4 não olha essa pasta, e um
//! arquivo perdido ou ilegível só afeta o Query Store daquele banco. O nome é o `database_id`, que não muda ao renomear e não é
//! reaproveitado; a data de criação confere que o banco ainda é o mesmo.

use super::*;
use cassql_core::private_fs;
use cassql_sql_parser::QueryStoreChange;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};

mod capture;
mod procedures;
mod views;

pub(crate) use capture::Access;
pub use capture::Observation;
pub(crate) use procedures::system_proc;

const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Options {
    enabled: bool,
    /// Vale também com o recurso desligado: `= ON` volta a este modo.
    read_only: bool,
    flush_interval_seconds: i32,
    interval_length_minutes: i32,
    max_storage_size_mb: i32,
    stale_query_threshold_days: i32,
    max_plans_per_query: i32,
    /// 1 ALL, 2 AUTO, 3 NONE, 4 CUSTOM.
    capture_mode: u8,
    size_based_cleanup: bool,
    wait_stats: bool,
    policy_execution_count: i32,
    policy_compile_cpu_ms: i32,
    policy_execution_cpu_ms: i32,
    policy_stale_hours: i32,
}

impl Default for Options {
    /// Os valores do SQL Server 2025, menos o estado, que lá nasce ligado.
    fn default() -> Self {
        Self {
            enabled: false, read_only: false, flush_interval_seconds: 900, interval_length_minutes: 60, max_storage_size_mb: 1000,
            stale_query_threshold_days: 30, max_plans_per_query: 200, capture_mode: 2, size_based_cleanup: true, wait_stats: true,
            policy_execution_count: 30, policy_compile_cpu_ms: 1000, policy_execution_cpu_ms: 100, policy_stale_hours: 24,
        }
    }
}

impl Options {
    fn apply(&mut self, change: &QueryStoreChange) {
        fn set<T: Copy>(target: &mut T, value: Option<T>) { if let Some(value) = value { *target = value; } }
        // OPERATION_MODE sem `= ON` também liga.
        set(&mut self.enabled, change.read_only.map(|_| true));
        set(&mut self.enabled, change.enabled);
        set(&mut self.read_only, change.read_only);
        set(&mut self.flush_interval_seconds, change.flush_interval_seconds);
        set(&mut self.interval_length_minutes, change.interval_length_minutes);
        set(&mut self.max_storage_size_mb, change.max_storage_size_mb);
        set(&mut self.stale_query_threshold_days, change.stale_query_threshold_days);
        set(&mut self.max_plans_per_query, change.max_plans_per_query);
        set(&mut self.capture_mode, change.capture_mode);
        set(&mut self.size_based_cleanup, change.size_based_cleanup);
        set(&mut self.wait_stats, change.wait_stats);
        set(&mut self.policy_execution_count, change.policy_execution_count);
        set(&mut self.policy_compile_cpu_ms, change.policy_compile_cpu_ms);
        set(&mut self.policy_execution_cpu_ms, change.policy_execution_cpu_ms);
        set(&mut self.policy_stale_hours, change.policy_stale_hours);
    }
}

#[derive(Serialize, Deserialize)]
struct OptionsFile {
    version: u32,
    created_at_ms: i64,
    options: Options,
    #[serde(default)]
    data: capture::Data,
}

#[derive(Debug, Clone, Default)]
struct Store {
    created_at_ms: i64,
    options: Options,
    data: capture::Data,
    dirty: bool,
    changing: bool,
    epoch: u64,
    last_flush_ms: i64,
    size: u64,
    /// O arquivo não pôde ser lido: `ERROR` até o próximo `ALTER DATABASE ... SET QUERY_STORE`.
    failed: bool,
}

pub(crate) struct QueryStore {
    local: bool,
    active: AtomicBool,
    shared: Arc<Shared>,
    stop: SyncSender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    dir: PathBuf,
    disk: Mutex<()>,
    stores: Mutex<HashMap<i32, Store>>,
}

const MAX_FILE: u64 = 32 * 1024 * 1024;

impl QueryStore {
    /// Nunca impede a abertura do motor. No Raft (`local` falso) nada é lido nem apagado.
    pub(crate) fn open(data_dir: &Path, cat: &CatalogManager, local: bool) -> Self {
        let dir = data_dir.join("query_store");
        let mut stores = HashMap::new();
        let entries = if local {
            std::fs::read_dir(&dir).inspect_err(|error| {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(path = %dir.display(), %error, "Repositório de Consultas indisponível; iniciando vazio");
                }
            }).ok()
        } else { None };
        let databases = cat.list_databases();
        let mut budget = MAX_FILE;
        for path in entries.into_iter().flatten().flatten().map(|entry| entry.path()) {
            let Some(id) = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".json")).and_then(|id| id.parse::<i32>().ok())
            else { continue };
            let owner = databases.iter().find(|db| db.database_id == id);
            if owner.is_none() { remove_file(&path); continue; }
            let read = read_store(&path, budget);
            match (owner, read) {
                (Some(db), Ok((file, size))) if file.created_at_ms == db.created_at_ms => {
                    budget -= size;
                    stores.insert(id, Store { created_at_ms: db.created_at_ms, options: file.options, data: file.data, size, ..Store::default() });
                }
                (Some(db), Err(error)) => {
                    tracing::warn!(database = %db.name, path = %path.display(), %error,
                        "Repositório de Consultas ilegível: fica em ERROR até o próximo ALTER DATABASE ... SET QUERY_STORE");
                    stores.insert(id, Store { created_at_ms: db.created_at_ms, failed: true, ..Store::default() });
                }
                // Sobra de um banco que não existe mais.
                _ => remove_file(&path),
            }
        }
        let active = AtomicBool::new(stores.values().any(Store::enabled));
        let shared = Arc::new(Shared { dir, stores: Mutex::new(stores), disk: Mutex::new(()) });
        let (stop, receiver) = mpsc::sync_channel(1);
        let worker = if local {
            let shared = shared.clone();
            std::thread::Builder::new().name("query-store".into()).spawn(move || shared.run(&receiver))
                .inspect_err(|error| tracing::warn!(%error, "Falha ao iniciar a gravação do Repositório de Consultas")).ok()
        } else { None };
        Self { local, active, shared, stop, worker }
    }

    fn refresh(&self, stores: &HashMap<i32, Store>) {
        self.active.store(stores.values().any(Store::enabled), Ordering::Relaxed);
    }

    fn save(&self, id: i32, next: Store) -> CasResult<()> {
        let _disk = self.shared.disk.lock().unwrap();
        let size = self.shared.save(id, &next)?;
        let mut stores = self.shared.stores.lock().unwrap();
        stores.insert(id, Store { size, last_flush_ms: Utc::now().timestamp_millis(), ..next });
        self.refresh(&stores);
        Ok(())
    }

    fn update(&self, id: i32, edit: impl FnOnce(&mut Store) -> CasResult<()>) -> CasResult<()> {
        let _disk = self.shared.disk.lock().unwrap();
        let mut next = {
            let mut stores = self.shared.stores.lock().unwrap();
            match stores.get_mut(&id) {
                Some(current) => { current.changing = true; current.clone() }
                None => Store::default(),
            }
        };
        next.changing = false;
        next.epoch = next.epoch.wrapping_add(1);
        let result = edit(&mut next).and_then(|()| self.shared.save(id, &next));
        let mut stores = self.shared.stores.lock().unwrap();
        match result {
            Ok(size) => {
                stores.insert(id, Store { size, dirty: false, last_flush_ms: Utc::now().timestamp_millis(), ..next });
                self.refresh(&stores);
                Ok(())
            }
            Err(error) => {
                if let Some(current) = stores.get_mut(&id) { current.changing = false; }
                Err(error)
            }
        }
    }

    pub(crate) fn after_drop(&self, id: i32) {
        if !self.local || cassql_core::det::is_active() { return; }
        let _disk = self.shared.disk.lock().unwrap();
        let mut stores = self.shared.stores.lock().unwrap();
        stores.remove(&id);
        self.refresh(&stores);
        drop(stores);
        remove_file(&self.shared.path(id));
    }

    /// Banco criado, importado ou restaurado: começa com as opções do `model`, sem nada do que estava no lugar dele.
    /// ponytail: a cópia de segurança não leva o Query Store; no SQL Server ele vem junto no RESTORE.
    pub(crate) fn after_create(&self, cat: &CatalogManager, name: &str) {
        if !self.local || cassql_core::det::is_active() { return; }
        let Some(db) = cat.get_database(name) else { return };
        self.after_drop(db.database_id);
        let model = cat.get_database("model").and_then(|model| {
            self.shared.stores.lock().unwrap().get(&model.database_id).map(|store| store.options.clone())
        }).unwrap_or_default();
        if model == Options::default() { return; }
        match self.save(db.database_id, Store { created_at_ms: db.created_at_ms, options: model, ..Store::default() }) {
            Ok(()) => {}
            Err(error) => tracing::warn!(database = %name, %error, "Banco criado sem as opções do Repositório de Consultas do model"),
        }
    }
}

impl Drop for QueryStore {
    fn drop(&mut self) {
        let _ = self.stop.try_send(());
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

impl Store {
    fn enabled(&self) -> bool { self.options.enabled && !self.failed }
}

fn read_store(path: &Path, budget: u64) -> CasResult<(OptionsFile, u64)> {
    use std::io::Read;
    if !path.symlink_metadata()?.is_file() {
        return Err(CasError::Storage("Arquivo do Repositório de Consultas não é regular".into()));
    }
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(budget + 1).read_to_end(&mut bytes)?;
    let size = bytes.len() as u64;
    if size > budget { return Err(CasError::Storage("Limite de memória do Repositório de Consultas excedido".into())); }
    let file: OptionsFile = serde_json::from_slice(&bytes)?;
    if file.version != VERSION || file.options.interval_length_minutes <= 0 || file.options.flush_interval_seconds < 60 || !file.data.valid() {
        return Err(CasError::Storage("Formato inválido do Repositório de Consultas".into()));
    }
    Ok((file, size))
}

impl Shared {
    fn path(&self, id: i32) -> PathBuf { self.dir.join(format!("{id}.json")) }

    fn save(&self, id: i32, store: &Store) -> CasResult<u64> {
        private_fs::create_private_dir(&self.dir)?;
        let path = self.path(id);
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec(&OptionsFile { version: VERSION, created_at_ms: store.created_at_ms, options: store.options.clone(), data: store.data.clone() })?;
        let mut file = private_fs::create_secret(&tmp)?;
        let write = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = write.and_then(|()| cassql_core::replace::replace_file_durable(&tmp, &path)) {
            remove_file(&tmp);
            return Err(error.into());
        }
        cassql_catalog::sync_restore_dir(&self.dir)?;
        Ok(bytes.len() as u64)
    }

    fn flush(&self, id: i32, now: i64, all: bool) -> CasResult<()> {
        let _disk = self.disk.lock().unwrap();
        let snapshot = {
            let mut stores = self.stores.lock().unwrap();
            let Some(store) = stores.get_mut(&id) else { return Ok(()); };
            if !all && now - store.last_flush_ms < i64::from(store.options.flush_interval_seconds) * 1000 { return Ok(()); }
            store.dirty |= store.data.cleanup(&store.options, now);
            store.last_flush_ms = now;
            if !store.dirty { return Ok(()); }
            store.dirty = false;
            store.clone()
        };
        let result = self.save(id, &snapshot);
        if let Some(store) = self.stores.lock().unwrap().get_mut(&id) {
            match &result {
                Ok(size) => store.size = *size,
                Err(_) => store.dirty = true,
            }
        }
        result.map(|_| ())
    }

    fn run(&self, stop: &Receiver<()>) {
        loop {
            let closing = stop.recv_timeout(std::time::Duration::from_secs(1)) != Err(mpsc::RecvTimeoutError::Timeout);
            let now = Utc::now().timestamp_millis();
            let ids: Vec<_> = self.stores.lock().unwrap().keys().copied().collect();
            for id in ids {
                if let Err(error) = self.flush(id, now, closing) {
                    tracing::warn!(database_id = id, %error, "Falha ao gravar o Repositório de Consultas");
                }
            }
            if closing { break; }
        }
    }
}

fn remove_file(path: &Path) {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound =>
            tracing::warn!(path = %path.display(), %error, "Falha ao apagar arquivo do Repositório de Consultas"),
        _ => {}
    }
}

fn unavailable_in(name: &str) -> bool { name.eq_ignore_ascii_case("master") || name.eq_ignore_ascii_case("tempdb") }

pub(crate) fn only_query_store(action: &str) -> bool {
    action.split_whitespace().nth(1).is_none_or(|word| word.eq_ignore_ascii_case("WITH"))
}

pub(crate) fn cannot_alter(name: &str, missing: bool) -> CasError {
    let state = if missing { "\u{1}" } else { "" };
    CasError::Sql { number: 5011, message: format!("{state}User does not have permission to alter database '{name}', the database does not exist, or the database is not in a state that allows access checks.") }
}

/// `ALTER DATABASE ... SET QUERY_STORE`; `action` traz as outras opções do comando.
pub(crate) fn alter(engine: &Engine, session: &mut SessionState, name: &str, action: &str, change: &QueryStoreChange, out: &mut ExecResult) -> CasResult<()> {
    if !engine.query_store.local || cassql_core::det::is_active() {
        return Err(CasError::Sql { number: 40510, message: "O Repositório de Consultas não é suportado no cluster Raft.".into() });
    }
    ensure_session_can_write(engine, session)?;
    let target = {
        let cat = engine.catalog.lock().unwrap();
        let db = cat.get_database(name).ok_or_else(|| cannot_alter(name, true))?;
        if unavailable_in(&db.name) {
            return Err(CasError::Sql { number: 12438, message: format!("Cannot perform action because Query Store cannot be enabled on system database {}.", db.name) });
        }
        if db.is_read_only || db.state != DatabaseState::Online {
            let state = if db.state == DatabaseState::Offline { "\u{1}" } else { "" };
            return Err(CasError::Sql { number: 5004, message: format!("{state}To use ALTER DATABASE, the database must be in a writable state in which a checkpoint can be executed.") });
        }
        (db.database_id, db.created_at_ms)
    };
    if !only_query_store(action) { procedural::exec_alter_database_w3(engine, session, name, action, out)?; }
    let cat = engine.catalog.lock().unwrap();
    let db = cat.get_database(name).filter(|db| (db.database_id, db.created_at_ms) == target).ok_or_else(|| cannot_alter(name, true))?;
    engine.query_store.update(db.database_id, |next| {
        next.created_at_ms = db.created_at_ms;
        next.failed = false;
        next.options.apply(change);
        if change.clear { next.data = capture::Data::default(); }
        if change.enabled == Some(true) && db.user_access == "SINGLE_USER" { next.options.read_only = true; }
        next.data.cleanup(&next.options, Utc::now().timestamp_millis());
        Ok(())
    })?;
    out.message = format!("Database '{}' altered.", db.name);
    Ok(())
}

/// `is_query_store_on` de `sys.databases`, que o catálogo não conhece.
pub(crate) fn fill_databases(engine: &Engine, view: &str, cols: &[String], rows: &mut [Vec<SqlValue>]) {
    if !view.eq_ignore_ascii_case("databases") { return; }
    let pos = |name: &str| cols.iter().position(|col| col == name);
    let (Some(id), Some(state), Some(on)) = (pos("database_id"), pos("state"), pos("is_query_store_on")) else { return };
    let stores = engine.query_store.shared.stores.lock().unwrap();
    for row in rows {
        let enabled = row[id].to_i64().ok().and_then(|id| stores.get(&(id as i32))).is_some_and(Store::enabled);
        row[on] = SqlValue::Bool(enabled && row[state].to_i64().is_ok_and(|state| state == 0));
    }
}

pub(crate) fn system_view(engine: &Engine, session: &SessionState, db: &str, name: &str) -> CasResult<Option<ResultSet>> {
    if !name.eq_ignore_ascii_case("database_query_store_options") { return views::system_view(engine, session, db, name); }
    check_database_open(engine, session, db, false)?;
    let text = |len| SqlType::NVarChar { max: Some(len) };
    let columns = [("desired_state", SqlType::SmallInt), ("desired_state_desc", text(60)), ("actual_state", SqlType::SmallInt), ("actual_state_desc", text(60)),
        ("readonly_reason", SqlType::Int), ("current_storage_size_mb", SqlType::BigInt), ("flush_interval_seconds", SqlType::BigInt),
        ("interval_length_minutes", SqlType::BigInt), ("max_storage_size_mb", SqlType::BigInt), ("stale_query_threshold_days", SqlType::BigInt),
        ("max_plans_per_query", SqlType::BigInt), ("query_capture_mode", SqlType::SmallInt), ("query_capture_mode_desc", text(60)),
        ("capture_policy_execution_count", SqlType::Int), ("capture_policy_total_compile_cpu_time_ms", SqlType::BigInt),
        ("capture_policy_total_execution_cpu_time_ms", SqlType::BigInt), ("capture_policy_stale_threshold_hours", SqlType::Int),
        ("size_based_cleanup_mode", SqlType::SmallInt), ("size_based_cleanup_mode_desc", text(60)), ("wait_stats_capture_mode", SqlType::SmallInt),
        ("wait_stats_capture_mode_desc", text(60)), ("actual_state_additional_info", text(4000))];
    let not_null = ["desired_state", "actual_state", "query_capture_mode", "size_based_cleanup_mode", "wait_stats_capture_mode"];
    let columns = columns.into_iter().map(|(name, sql_type)| TypedColumn { name: name.into(), sql_type, nullable: !not_null.contains(&name) }).collect();
    let found = engine.catalog.lock().unwrap().get_database(db).filter(|db| !unavailable_in(&db.name))
        .map(|db| (db.database_id, i32::from(db.is_read_only) | if db.user_access == "SINGLE_USER" { 2 } else { 0 }));
    let rows = found.map(|(id, reason)| {
        let stores = engine.query_store.shared.stores.lock().unwrap();
        let default = Store::default();
        let Store { options: o, failed, size, data, .. } = stores.get(&id).unwrap_or(&default);
        let reason = reason | data.readonly_reason(o);
        let desired = if !o.enabled { 0 } else if o.read_only { 1 } else { 2 };
        let actual = if *failed { 3 } else if desired == 2 && reason != 0 { 1 } else { desired };
        let desc = |names: &[&str], value: i16| SqlValue::String(names[value as usize].into());
        let state = |value| desc(&["OFF", "READ_ONLY", "READ_WRITE", "ERROR"], value);
        let switch = |on: bool, name: &str| (SqlValue::I16(on.into()), SqlValue::String(if on { name } else { "OFF" }.into()));
        let policy = |value| if o.capture_mode == 4 { value } else { SqlValue::Null };
        let big = |value: i32| SqlValue::I64(value.into());
        let (cleanup, wait) = (switch(o.size_based_cleanup, "AUTO"), switch(o.wait_stats, "ON"));
        vec![SqlValue::I16(desired), state(desired), SqlValue::I16(actual), state(actual), SqlValue::I32(reason), SqlValue::I64((*size >> 20) as i64),
            big(o.flush_interval_seconds), big(o.interval_length_minutes), big(o.max_storage_size_mb), big(o.stale_query_threshold_days), big(o.max_plans_per_query),
            SqlValue::I16(o.capture_mode.into()), desc(&["", "ALL", "AUTO", "NONE", "CUSTOM"], o.capture_mode.min(4).into()),
            policy(SqlValue::I32(o.policy_execution_count)), policy(big(o.policy_compile_cpu_ms)), policy(big(o.policy_execution_cpu_ms)),
            policy(SqlValue::I32(o.policy_stale_hours)), cleanup.0, cleanup.1, wait.0, wait.1, SqlValue::String(String::new())]
    }).into_iter().collect();
    Ok(Some(ResultSet { columns, rows }))
}
