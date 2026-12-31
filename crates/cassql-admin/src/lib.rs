use cassql_catalog::{CatalogManager, TableMeta};
use cassql_core::{CasError, CasResult};
use cassql_storage::{ColumnDef, RowId, StorageManager};
use cassql_storage::page::{read_page, PAGE_HEADER_SIZE, PAGE_SIZE, SLOT_SIZE};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

const CONFIG_FILE_NAME: &str = "server_config.json";

/// Structured tabular result returned by administrative commands (`sp_configure`, `sp_help*`, `DBCC`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl AdminTable {
    pub fn new(columns: Vec<String>, rows: Vec<Vec<String>>) -> Self {
        Self { columns, rows }
    }

    pub fn into_parts(self) -> (Vec<String>, Vec<Vec<String>>) {
        (self.columns, self.rows)
    }
}

/// Server-level configuration option exposed through `sp_configure` and `RECONFIGURE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOption {
    pub name: String,
    pub minimum: i64,
    pub maximum: i64,
    pub config_value: i64,
    pub run_value: i64,
    pub is_dynamic: bool,
    pub is_advanced: bool,
    pub description: String,
}

/// Individual problem discovered during `DBCC CHECKDB`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDbIssue {
    pub severity: String,
    pub object: String,
    pub page_id: Option<u64>,
    pub message: String,
}

/// Comprehensive result of `DBCC CHECKDB` storage + catalog consistency verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckDbReport {
    pub database: String,
    pub tables_checked: usize,
    pub pages_checked: usize,
    pub rows_verified: usize,
    pub allocation_errors: usize,
    pub consistency_errors: usize,
    pub issues: Vec<CheckDbIssue>,
    pub is_clean: bool,
}

impl CheckDbReport {
    /// Contagem de erros e, em seguida, uma linha por aviso.
    pub fn summary(&self) -> String {
        let warnings: String = self.issues.iter().filter(|i| i.severity == "WARNING").map(|i| format!("\nAviso: {}", i.message)).collect();
        format!(
            "CHECKDB found {} allocation errors and {} consistency errors in database '{}'. ({} tables, {} pages, {} rows checked){warnings}",
            self.allocation_errors,
            self.consistency_errors,
            self.database,
            self.tables_checked,
            self.pages_checked,
            self.rows_verified
        )
    }

    pub fn to_table(&self) -> AdminTable {
        let cols = vec![
            "database".into(),
            "tables_checked".into(),
            "pages_checked".into(),
            "rows_verified".into(),
            "allocation_errors".into(),
            "consistency_errors".into(),
            "status".into(),
        ];
        let rows = vec![vec![
            self.database.clone(),
            self.tables_checked.to_string(),
            self.pages_checked.to_string(),
            self.rows_verified.to_string(),
            self.allocation_errors.to_string(),
            self.consistency_errors.to_string(),
            if self.is_clean {
                "OK".into()
            } else {
                "ERRORS_FOUND".into()
            },
        ]];
        AdminTable::new(cols, rows)
    }
}

/// Storage space accounting for a single table (`sp_spaceused`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSpaceUsage {
    pub table_name: String,
    pub rows: usize,
    pub reserved_kb: u64,
    pub data_kb: u64,
    pub index_kb: u64,
    pub unused_kb: u64,
    pub data_bytes: u64,
}

/// Storage space report for a database or specific table (`sp_spaceused`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceUsedReport {
    pub database_name: String,
    pub total_pages: u64,
    pub database_size_kb: u64,
    pub unallocated_kb: u64,
    pub reserved_kb: u64,
    pub data_kb: u64,
    pub index_kb: u64,
    pub unused_kb: u64,
    pub tables: Vec<TableSpaceUsage>,
}

impl SpaceUsedReport {
    pub fn to_table(&self) -> AdminTable {
        let cols = vec![
            "name".into(),
            "rows".into(),
            "reserved".into(),
            "data".into(),
            "index_size".into(),
            "unused".into(),
        ];
        let rows = self
            .tables
            .iter()
            .map(|t| {
                vec![
                    t.table_name.clone(),
                    t.rows.to_string(),
                    format!("{} KB", t.reserved_kb),
                    format!("{} KB", t.data_kb),
                    format!("{} KB", t.index_kb),
                    format!("{} KB", t.unused_kb),
                ]
            })
            .collect();
        AdminTable::new(cols, rows)
    }
}

/// Optional metadata entry describing an index for `sp_helpindex_with_entries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexHelpEntry {
    pub index_name: String,
    pub index_description: String,
    pub index_keys: String,
}

/// Administrative manager handling `sp_configure`, `RECONFIGURE`, `DBCC CHECKDB`, `sp_spaceused`,
/// and SQL Server `sp_help*` / `sp_rename` helpers.
pub struct AdminManager {
    data_dir: Option<PathBuf>,
    database_name: String,
    options: Vec<ConfigOption>,
    trusted_assemblies: Vec<TrustedAssembly>,
    object_definitions: HashMap<String, String>,
    db_access: HashMap<String, DbAccess>,
    /// ADM: `db_access` já foi carregado do catálogo persistido (feito 1x pelo executor).
    access_synced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedAssembly {
    pub hash: Vec<u8>,
    pub description: Option<String>,
    pub created_at_ms: i64,
    pub created_by: String,
}

/// Per-database access settings set by `ALTER DATABASE ... SET READ_ONLY | SINGLE_USER | COLLATE`.
// ponytail: só em memória (perde-se ao reiniciar); persistir em server_config.json quando o catálogo ganhar campos próprios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbAccess {
    pub read_only: bool,
    /// `MULTI_USER` | `SINGLE_USER` | `RESTRICTED_USER`.
    pub user_access: String,
    pub collation: Option<String>,
}

impl Default for DbAccess {
    fn default() -> Self {
        Self { read_only: false, user_access: "MULTI_USER".into(), collation: None }
    }
}

impl Default for AdminManager {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl AdminManager {
    /// Opens an `AdminManager` backed by `<data_dir>/server_config.json`.
    pub fn open(data_dir: PathBuf) -> CasResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let path = data_dir.join(CONFIG_FILE_NAME);
        let mut options = default_config_options();
        if path.try_exists()? {
            let raw = std::fs::read_to_string(&path)?;
            let persisted: Vec<ConfigOption> = serde_json::from_str(&raw)?;
            for saved in persisted {
                if let Some(opt) = options
                    .iter_mut()
                    .find(|o| o.name.eq_ignore_ascii_case(&saved.name))
                {
                    opt.config_value = saved.config_value.clamp(opt.minimum, opt.maximum);
                    opt.run_value = saved.run_value.clamp(opt.minimum, opt.maximum);
                }
            }
        }
        Ok(Self {
            trusted_assemblies: match std::fs::read(data_dir.join("trusted_assemblies.json")) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error.into()),
            },
            data_dir: Some(data_dir),
            database_name: "master".to_string(),
            options,
            object_definitions: HashMap::new(),
            db_access: HashMap::new(),
            access_synced: false,
        })
    }

    /// Creates an in-memory `AdminManager` with default SQL Server configuration options.
    pub fn in_memory() -> Self {
        Self {
            data_dir: None,
            database_name: "master".to_string(),
            options: default_config_options(),
            trusted_assemblies: Vec::new(),
            object_definitions: HashMap::new(),
            db_access: HashMap::new(),
            access_synced: false,
        }
    }

    pub fn access_synced(&self) -> bool {
        self.access_synced
    }

    pub fn trusted_assemblies(&self) -> &[TrustedAssembly] {
        &self.trusted_assemblies
    }

    pub fn update_trusted_assemblies(&mut self, update: impl FnOnce(&mut Vec<TrustedAssembly>) -> CasResult<()>) -> CasResult<()> {
        let mut next = self.trusted_assemblies.clone();
        update(&mut next)?;
        let Some(dir) = &self.data_dir else {
            self.trusted_assemblies = next;
            return Ok(());
        };
        use std::io::Write;
        let target = dir.join("trusted_assemblies.json");
        let tmp = target.with_extension(format!("json.tmp.{}.{}", std::process::id(), cassql_core::det::uuid_v4().simple()));
        let data = serde_json::to_vec(&next)?;
        let mut file = cassql_core::private_fs::create_secret(&tmp)?;
        let written = (|| {
            file.write_all(&data)?;
            file.sync_all()?;
            drop(file);
            cassql_core::replace::replace_file_durable(&tmp, &target)
        })();
        written.inspect_err(|_| { let _ = std::fs::remove_file(&tmp); })?;
        self.trusted_assemblies = next;
        #[cfg(not(windows))]
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// Carrega (uma vez) o estado persistido no catálogo: `(banco, DbAccess)`.
    pub fn load_db_access(&mut self, entries: Vec<(String, DbAccess)>) {
        for (db, a) in entries {
            self.db_access.insert(db.to_ascii_lowercase(), a);
        }
        self.access_synced = true;
    }

    /// Move o estado de acesso de `old` para `new` (rename de banco).
    pub fn rename_db_access(&mut self, old: &str, new: &str) {
        if let Some(a) = self.db_access.remove(&old.to_ascii_lowercase()) {
            self.db_access.insert(new.to_ascii_lowercase(), a);
        }
    }

    /// Esquece o estado de acesso de um banco apagado: outro com o mesmo nome começa do zero.
    pub fn drop_db_access(&mut self, db: &str) {
        self.db_access.remove(&db.trim().to_ascii_lowercase());
    }

    /// Access settings of `db` (defaults: read-write, MULTI_USER).
    pub fn db_access(&self, db: &str) -> DbAccess {
        self.db_access.get(&db.to_ascii_lowercase()).cloned().unwrap_or_default()
    }

    pub fn set_db_access(&mut self, db: &str, access: DbAccess) {
        self.db_access.insert(db.to_ascii_lowercase(), access);
    }

    pub fn is_db_read_only(&self, db: &str) -> bool {
        self.db_access.get(&db.to_ascii_lowercase()).map(|a| a.read_only).unwrap_or(false)
    }

    pub fn with_database_name(mut self, db_name: impl Into<String>) -> Self {
        self.database_name = db_name.into();
        self
    }

    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    fn persist_config(&self) -> CasResult<()> {
        cassql_core::det::ensure_writable()?;
        let Some(dir) = &self.data_dir else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let target = dir.join(CONFIG_FILE_NAME);
        let tmp = dir.join(format!("{}.tmp", CONFIG_FILE_NAME));
        let json = serde_json::to_string_pretty(&self.options)?;
        {
            use std::io::Write;
            let mut f = File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        cassql_core::replace::replace_file(&tmp, &target)?;
        Ok(())
    }

    fn show_advanced_enabled(&self) -> bool {
        self.options
            .iter()
            .find(|o| o.name.eq_ignore_ascii_case("show advanced options"))
            .map(|o| o.run_value != 0)
            .unwrap_or(false)
    }

    /// Returns a reference to a configuration option by exact or unique prefix match (case-insensitive).
    pub fn get_option(&self, name: &str) -> Option<&ConfigOption> {
        let idx = self.resolve_option_index(name).ok()?;
        self.options.get(idx)
    }

    fn resolve_option_index(&self, name: &str) -> CasResult<usize> {
        let needle = name.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Err(CasError::Invalid("option name cannot be empty".into()));
        }
        if let Some(idx) = self
            .options
            .iter()
            .position(|o| o.name.to_ascii_lowercase() == needle)
        {
            return Ok(idx);
        }
        let matches: Vec<usize> = self
            .options
            .iter()
            .enumerate()
            .filter(|(_, o)| o.name.to_ascii_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect();
        match matches.len() {
            1 => Ok(matches[0]),
            0 => Err(CasError::Sql {
                number: 15123,
                message: format!(
                    "The configuration option '{}' does not exist, or it may be an advanced option.",
                    name
                ),
            }),
            _ => Err(CasError::Sql {
                number: 15124,
                message: format!(
                    "The configuration option '{}' is ambiguous; please specify a more complete name.",
                    name
                ),
            }),
        }
    }

    /// ADM: todas as opções (inclui avançadas), como `sys.configurations` (não depende de 'show advanced options').
    pub fn all_options_table(&self) -> AdminTable {
        let cols = vec![
            "name".into(),
            "minimum".into(),
            "maximum".into(),
            "config_value".into(),
            "run_value".into(),
        ];
        AdminTable::new(cols, self.options.iter().map(option_to_row).collect())
    }

    /// Todas as opções com os flags reais (`sys.configurations.is_dynamic` / `is_advanced`): o SMO
    /// só liga 'show advanced options' antes do `sp_configure` quando lê `is_advanced = 1`.
    pub fn options(&self) -> &[ConfigOption] {
        &self.options
    }

    /// Implements `EXEC sp_configure [@configname], [@configvalue]`.
    pub fn sp_configure(
        &mut self,
        option_name: Option<&str>,
        value: Option<i64>,
    ) -> CasResult<AdminTable> {
        let cols = vec![
            "name".into(),
            "minimum".into(),
            "maximum".into(),
            "config_value".into(),
            "run_value".into(),
        ];
        let show_adv = self.show_advanced_enabled();

        match (option_name, value) {
            (None, None) => {
                let rows = self
                    .options
                    .iter()
                    .filter(|o| show_adv || !o.is_advanced)
                    .map(option_to_row)
                    .collect();
                Ok(AdminTable::new(cols, rows))
            }
            (None, Some(_)) => Err(CasError::Invalid(
                "sp_configure value requires an option name".into(),
            )),
            (Some(name), None) => {
                let idx = self.resolve_option_index(name)?;
                let opt = &self.options[idx];
                if opt.is_advanced && !show_adv {
                    return Err(CasError::Sql {
                        number: 15123,
                        message: format!(
                            "The configuration option '{}' does not exist, or it may be an advanced option.",
                            name
                        ),
                    });
                }
                Ok(AdminTable::new(cols, vec![option_to_row(opt)]))
            }
            (Some(name), Some(val)) => {
                cassql_core::det::ensure_writable()?;
                let idx = self.resolve_option_index(name)?;
                let opt = &self.options[idx];
                if opt.name == "clr strict security" && val != 1 {
                    return Err(CasError::Sql { number: 15129, message: "clr strict security permanece ligado: todo assembly executado deve ser confiável.".into() });
                }
                if opt.is_advanced && !show_adv {
                    return Err(CasError::Sql {
                        number: 15123,
                        message: format!(
                            "The configuration option '{}' does not exist, or it may be an advanced option.",
                            name
                        ),
                    });
                }
                if val < opt.minimum || val > opt.maximum {
                    return Err(CasError::Sql {
                        number: 15129,
                        message: format!(
                            "'{}' is not a valid value for configuration option '{}'. Valid range is {} to {}.",
                            val, opt.name, opt.minimum, opt.maximum
                        ),
                    });
                }
                let previous = std::mem::replace(&mut self.options[idx].config_value, val);
                let row = option_to_row(&self.options[idx]);
                if let Err(error) = self.persist_config() {
                    self.options[idx].config_value = previous;
                    return Err(error);
                }
                Ok(AdminTable::new(cols, vec![row]))
            }
        }
    }

    /// Implements `RECONFIGURE` / `RECONFIGURE WITH OVERRIDE`: applies pending `config_value`
    /// changes to `run_value` for dynamic options (returns count of applied options).
    pub fn reconfigure(&mut self, with_override: bool) -> CasResult<usize> {
        cassql_core::det::ensure_writable()?;
        // Sanity-check cross-option constraints unless WITH OVERRIDE is set
        if !with_override {
            let min_mem = self
                .options
                .iter()
                .find(|o| o.name == "min server memory (MB)")
                .map(|o| o.config_value)
                .unwrap_or(0);
            let max_mem = self
                .options
                .iter()
                .find(|o| o.name == "max server memory (MB)")
                .map(|o| o.config_value)
                .unwrap_or(i64::MAX);
            if min_mem > max_mem {
                return Err(CasError::Sql {
                    number: 5808,
                    message: format!(
                        "min server memory ({}) cannot exceed max server memory ({}).",
                        min_mem, max_mem
                    ),
                });
            }
        }

        let mut applied = Vec::new();
        for (index, opt) in self.options.iter_mut().enumerate() {
            if opt.is_dynamic && opt.run_value != opt.config_value {
                applied.push((index, std::mem::replace(&mut opt.run_value, opt.config_value)));
            }
        }
        if let Err(error) = self.persist_config() {
            for (index, previous) in applied { self.options[index].run_value = previous; }
            return Err(error);
        }
        Ok(applied.len())
    }

    /// `ALTER SERVER CONFIGURATION SET PROCESS AFFINITY`: grava as CPUs em 'affinity mask' /
    /// 'affinity64 mask' (config e run, como no SQL Server). `None` = AUTO (mascaras zeradas).
    pub fn set_process_affinity(&mut self, cpus: Option<&[u32]>) -> CasResult<()> {
        cassql_core::det::ensure_writable()?;
        let mut mask = 0u128;
        for &c in cpus.unwrap_or(&[]) {
            if c < 128 {
                mask |= 1u128 << c;
            }
        }
        for (name, v) in [("affinity mask", mask as u32 as i32), ("affinity64 mask", (mask >> 32) as u32 as i32)] {
            if let Some(o) = self.options.iter_mut().find(|o| o.name == name) {
                o.config_value = v as i64;
                o.run_value = v as i64;
            }
        }
        self.persist_config()
    }

    /// Afinidade manual = alguma CPU fixada em 'affinity mask' / 'affinity64 mask'.
    pub fn process_affinity_manual(&self) -> bool {
        self.options
            .iter()
            .any(|o| (o.name == "affinity mask" || o.name == "affinity64 mask") && o.run_value != 0)
    }

    /// CPUs fixadas (bit n = CPU n), na ordem 'affinity mask' (0..31) + 'affinity64 mask' (32..63).
    pub fn process_affinity_mask(&self) -> u64 {
        let get = |n: &str| self.options.iter().find(|o| o.name == n).map_or(0, |o| o.run_value as u32 as u64);
        get("affinity mask") | (get("affinity64 mask") << 32)
    }

    /// Runs real storage page integrity verification + catalog consistency checks (`DBCC CHECKDB`).
    pub fn check_db(&self, catalog: &CatalogManager) -> CasResult<CheckDbReport> {
        self.check_db_at(catalog, self.data_dir.as_deref())
    }

    /// Runs `DBCC CHECKDB` using an explicit `data_dir` to locate `casdata.db` for raw 8KB page
    /// CRC32 checksum and slot-directory validation in addition to catalog/storage checks.
    /// Para a pasta sem o servidor aberto: o índice ainda não construído é aviso, porque a próxima abertura o refaz.
    pub fn check_db_at(
        &self,
        catalog: &CatalogManager,
        data_dir: Option<&Path>,
    ) -> CasResult<CheckDbReport> {
        self.run_check_db(catalog, data_dir, None, true)
    }

    /// Like `check_db_at` but verifies the explicit database `db` (error 911 if it does not exist).
    pub fn check_db_in(
        &self,
        catalog: &CatalogManager,
        data_dir: Option<&Path>,
        db: Option<&str>,
    ) -> CasResult<CheckDbReport> {
        self.run_check_db(catalog, data_dir, db, false)
    }

    fn run_check_db(&self, catalog: &CatalogManager, data_dir: Option<&Path>, db: Option<&str>, offline: bool) -> CasResult<CheckDbReport> {
        let mut issues = Vec::new();
        let mut tables_checked = 0usize;
        let mut pages_checked = 0usize;
        let mut rows_verified = 0usize;
        let mut allocation_errors = 0usize;
        let mut consistency_errors = 0usize;

        let target_db = resolve_db_override(catalog, &self.database_name, db)?;
        let catalog_tables = catalog.all_tables_in_db(target_db);
        let storage = catalog.storage_ref();
        for (page_id, owner, other) in storage.page_ownership_conflicts()? {
            allocation_errors += 1;
            issues.push(CheckDbIssue {
                severity: "ERROR".into(),
                object: owner.clone(),
                page_id: Some(page_id),
                message: format!("Página {page_id} tem dois usos no catálogo: {owner}; {other}."),
            });
        }
        let storage_table_names: HashSet<String> = storage.list_tables().into_iter().collect();

        // Collect all valid storage keys across every registered database so tables in other
        // databases sharing the same catalog/storage instance are never falsely flagged as orphans.
        let mut all_catalog_keys: HashSet<String> = HashSet::new();
        for db in catalog.list_databases() {
            for tbl in catalog.all_tables_in_db(&db.name) {
                let key = resolve_storage_key(catalog, &db.name, &tbl.schema, &tbl.name);
                all_catalog_keys.insert(key);
            }
        }

        // 1. Verify every catalog table in target_db exists in storage, columns match, and rows scan cleanly.
        for tbl in catalog_tables {
            tables_checked += 1;
            let key = resolve_storage_key(catalog, target_db, &tbl.schema, &tbl.name);
            all_catalog_keys.insert(key.clone());

            if !storage_table_names.contains(&key) {
                consistency_errors += 1;
                issues.push(CheckDbIssue {
                    severity: "ERROR".into(),
                    object: key.clone(),
                    page_id: None,
                    message: format!("Table '{}' exists in catalog but is missing in storage.", key),
                });
                continue;
            }

            match storage.table_columns(&key) {
                Ok(storage_cols) => {
                    if storage_cols.len() != tbl.columns.len() {
                        consistency_errors += 1;
                        issues.push(CheckDbIssue {
                            severity: "ERROR".into(),
                            object: key.clone(),
                            page_id: None,
                            message: format!(
                                "Column count mismatch for '{}': catalog has {}, storage has {}.",
                                key,
                                tbl.columns.len(),
                                storage_cols.len()
                            ),
                        });
                    } else if let Some(message) = column_name_warning(tbl, &storage_cols) {
                        tracing::warn!("DBCC CHECKDB: {message}");
                        issues.push(CheckDbIssue { severity: "WARNING".into(), object: key.clone(), page_id: None, message });
                    }
                }
                Err(e) => {
                    consistency_errors += 1;
                    issues.push(CheckDbIssue {
                        severity: "ERROR".into(),
                        object: key.clone(),
                        page_id: None,
                        message: format!("Failed to read storage columns for '{}': {}", key, e),
                    });
                }
            }

            match storage.scan_rows_with_ids(&key) {
                Ok(rows) => {
                    rows_verified += rows.len();
                    let (errors, warnings) = index_issues(storage, tbl, &rows, offline)?;
                    consistency_errors += errors.len();
                    for (severity, messages) in [("ERROR", errors), ("WARNING", warnings)] {
                        issues.extend(messages.into_iter().map(|message| CheckDbIssue { severity: severity.into(), object: key.clone(), page_id: None, message }));
                    }
                }
                Err(e) => {
                    consistency_errors += 1;
                    issues.push(CheckDbIssue {
                        severity: "ERROR".into(),
                        object: key.clone(),
                        page_id: None,
                        message: format!("Storage scan failed for '{}': {}", key, e),
                    });
                }
            }
        }

        // 2. Detect orphan tables present in storage but missing from every database in catalog.
        for s_name in &storage_table_names {
            if !all_catalog_keys.contains(s_name) {
                consistency_errors += 1;
                issues.push(CheckDbIssue {
                    severity: "ERROR".into(),
                    object: s_name.clone(),
                    page_id: None,
                    message: format!(
                        "Orphan table '{}' exists in storage without a catalog entry.",
                        s_name
                    ),
                });
            }
        }

        for index in storage.list_indexes().iter().filter(|index| !all_catalog_keys.contains(&index.table)) {
            consistency_errors += 1;
            issues.push(CheckDbIssue {
                severity: "ERROR".into(),
                object: index.table.clone(),
                page_id: None,
                message: format!("Orphan index '{}' exists in storage without a catalog table.", index.name),
            });
        }

        // 3. Raw 8KB page CRC32 checksum + slot-directory integrity verification on `casdata.db`.
        let effective_dir = data_dir
            .or(self.data_dir.as_deref())
            .or(Some(catalog.data_dir().as_path()));
        if let Some(dir) = effective_dir {
            let db_file = dir.join("casdata.db");
            if db_file.exists() {
                let meta = std::fs::metadata(&db_file)?;
                let len = meta.len() as usize;
                if !len.is_multiple_of(PAGE_SIZE) {
                    allocation_errors += 1;
                    issues.push(CheckDbIssue {
                        severity: "ERROR".into(),
                        object: "casdata.db".into(),
                        page_id: None,
                        message: format!(
                            "Data file size ({} bytes) is not a multiple of PAGE_SIZE ({}).",
                            len, PAGE_SIZE
                        ),
                    });
                }
                let page_count = len / PAGE_SIZE;
                let file = File::open(&db_file)?;
                let mut reader = BufReader::new(file);
                for pid in 0..page_count as u64 {
                    pages_checked += 1;
                    match read_page(&mut reader, pid) {
                        Ok(page) => {
                            let expected = page.checksum();
                            if page.header.checksum != expected {
                                consistency_errors += 1;
                                issues.push(CheckDbIssue {
                                    severity: "ERROR".into(),
                                    object: "casdata.db".into(),
                                    page_id: Some(pid),
                                    message: format!(
                                        "Page {} checksum mismatch: header=0x{:08x}, computed=0x{:08x}.",
                                        pid, page.header.checksum, expected
                                    ),
                                });
                            }
                            let free_off = page.header.free_offset as usize;
                            let slot_end =
                                PAGE_HEADER_SIZE + (page.header.num_slots as usize) * SLOT_SIZE;
                            if free_off > PAGE_SIZE || slot_end > free_off {
                                allocation_errors += 1;
                                issues.push(CheckDbIssue {
                                    severity: "ERROR".into(),
                                    object: "casdata.db".into(),
                                    page_id: Some(pid),
                                    message: format!(
                                        "Page {} invalid slot/free-space bounds: slot_end={}, free_offset={}, PAGE_SIZE={}.",
                                        pid, slot_end, free_off, PAGE_SIZE
                                    ),
                                });
                            } else {
                                for (sidx, slot) in page.slots().into_iter().enumerate() {
                                    if slot.flags & 1 != 0 {
                                        continue;
                                    }
                                    let start = slot.offset as usize;
                                    let end = start.saturating_add(slot.len as usize);
                                    if start < PAGE_HEADER_SIZE || end > PAGE_SIZE {
                                        consistency_errors += 1;
                                        issues.push(CheckDbIssue {
                                            severity: "ERROR".into(),
                                            object: "casdata.db".into(),
                                            page_id: Some(pid),
                                            message: format!(
                                                "Page {} slot {} out of bounds: offset={}, len={}.",
                                                pid, sidx, slot.offset, slot.len
                                            ),
                                        });
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            allocation_errors += 1;
                            issues.push(CheckDbIssue {
                                severity: "ERROR".into(),
                                object: "casdata.db".into(),
                                page_id: Some(pid),
                                message: format!("Failed to read page {}: {}", pid, e),
                            });
                        }
                    }
                }
            }
        }

        let is_clean = allocation_errors == 0 && consistency_errors == 0 && issues.iter().all(|i| i.severity == "WARNING");
        Ok(CheckDbReport {
            database: target_db.to_string(),
            tables_checked,
            pages_checked,
            rows_verified,
            allocation_errors,
            consistency_errors,
            issues,
            is_clean,
        })
    }

    /// Computes real row counts and byte/page space usage from storage (`sp_spaceused`).
    pub fn space_used(
        &self,
        catalog: &CatalogManager,
        table: Option<&str>,
    ) -> CasResult<SpaceUsedReport> {
        self.space_used_at(catalog, table, self.data_dir.as_deref())
    }

    /// Computes `sp_spaceused` with an explicit `data_dir` to inspect `casdata.db` total file pages.
    pub fn space_used_at(
        &self,
        catalog: &CatalogManager,
        table: Option<&str>,
        data_dir: Option<&Path>,
    ) -> CasResult<SpaceUsedReport> {
        self.space_used_in(catalog, table, data_dir, None, |key| catalog.storage_ref().scan_rows(key))
    }

    /// Like `space_used_at` but for the explicit database `db` (the session's current database) and the rows the caller may see.
    pub fn space_used_in(
        &self,
        catalog: &CatalogManager,
        table: Option<&str>,
        data_dir: Option<&Path>,
        db: Option<&str>,
        rows_of: impl Fn(&str) -> CasResult<Vec<Vec<u8>>>,
    ) -> CasResult<SpaceUsedReport> {
        let target_db = resolve_db_override(catalog, &self.database_name, db)?;
        let all_tables = catalog.list_tables_in_db(target_db, None);
        let selected: Vec<TableMeta> = if let Some(filter) = table {
            let found = find_table(&all_tables, filter).ok_or_else(|| {
                CasError::NotFound(format!("object '{}' does not exist in database", filter))
            })?;
            vec![found.clone()]
        } else {
            let mut sorted = all_tables;
            sorted.sort_by(|a, b| {
                a.schema
                    .to_lowercase()
                    .cmp(&b.schema.to_lowercase())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            sorted
        };

        let payload_per_page = (PAGE_SIZE - PAGE_HEADER_SIZE) as u64;
        let mut usages = Vec::with_capacity(selected.len());
        let mut total_reserved_kb = 0u64;
        let mut total_data_kb = 0u64;
        let mut total_index_kb = 0u64;
        let mut total_unused_kb = 0u64;
        let mut estimated_pages = 0u64;

        for tbl in selected {
            let display_name = format!("{}.{}", tbl.schema, tbl.name);
            let storage_key = resolve_storage_key(catalog, target_db, &tbl.schema, &tbl.name);
            let rows = rows_of(&storage_key)?;
            let row_count = rows.len();
            let raw_data_bytes: u64 = rows.iter().map(|r| r.len() as u64).sum();
            let slot_overhead: u64 = (row_count as u64) * (SLOT_SIZE as u64);
            let total_used_bytes = raw_data_bytes + slot_overhead;

            // Every table allocates at least 1 page on creation.
            let pages_for_table = if total_used_bytes == 0 {
                1
            } else {
                total_used_bytes.div_ceil(payload_per_page).max(1)
            };
            estimated_pages += pages_for_table;

            let reserved_kb = pages_for_table * (PAGE_SIZE as u64 / 1024);
            let data_kb = total_used_bytes.div_ceil(1024);
            let index_kb = 0u64;
            let unused_kb = reserved_kb.saturating_sub(data_kb + index_kb);

            total_reserved_kb += reserved_kb;
            total_data_kb += data_kb;
            total_index_kb += index_kb;
            total_unused_kb += unused_kb;

            usages.push(TableSpaceUsage {
                table_name: display_name,
                rows: row_count,
                reserved_kb,
                data_kb,
                index_kb,
                unused_kb,
                data_bytes: raw_data_bytes,
            });
        }

        let effective_dir = data_dir
            .or(self.data_dir.as_deref())
            .or(Some(catalog.data_dir().as_path()));
        let file_pages = effective_dir
            .map(|d| d.join("casdata.db"))
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len() / PAGE_SIZE as u64)
            .unwrap_or(estimated_pages);

        let total_pages = file_pages.max(estimated_pages);
        let database_size_kb = total_pages * (PAGE_SIZE as u64 / 1024);
        let unallocated_kb = database_size_kb.saturating_sub(total_reserved_kb);

        Ok(SpaceUsedReport {
            database_name: target_db.to_string(),
            total_pages,
            database_size_kb,
            unallocated_kb,
            reserved_kb: total_reserved_kb,
            data_kb: total_data_kb,
            index_kb: total_index_kb,
            unused_kb: total_unused_kb,
            tables: usages,
        })
    }

    /// Registers a SQL definition text (for views/procedures/functions/triggers) so `sp_helptext`
    /// can retrieve it by object name.
    pub fn register_object_definition(
        &mut self,
        object_name: impl Into<String>,
        definition: impl Into<String>,
    ) {
        self.object_definitions
            .insert(object_name.into().to_ascii_lowercase(), definition.into());
    }

    /// Implements `sp_helptext`: splits the SQL definition into lines formatted as a `Text` table.
    pub fn sp_helptext(
        &self,
        object_name: &str,
        explicit_definition: Option<&str>,
    ) -> CasResult<AdminTable> {
        let def = if let Some(text) = explicit_definition {
            text.to_string()
        } else {
            let key = object_name.trim().to_ascii_lowercase();
            let unqualified = key.strip_prefix("dbo.").unwrap_or(&key).to_string();
            self.object_definitions
                .get(&key)
                .or_else(|| self.object_definitions.get(&unqualified))
                .or_else(|| self.object_definitions.get(&format!("dbo.{}", unqualified)))
                .cloned()
                .ok_or_else(|| {
                    CasError::NotFound(format!(
                        "The object '{}' does not exist or has no text definition.",
                        object_name
                    ))
                })?
        };
        Ok(format_helptext(&def))
    }

    /// Implements `sp_helpdb`: returns database size and status summary table.
    pub fn sp_helpdb(
        &self,
        catalog: &CatalogManager,
        db_name: Option<&str>,
    ) -> CasResult<AdminTable> {
        let space = self.space_used(catalog, None)?;
        let cl = |n: &str| catalog.get_database(n).map_or(cassql_catalog::DEFAULT_COMPATIBILITY_LEVEL, |d| d.compatibility_level);
        let default_dbs = vec![
            (
                "master",
                format!("{:.2} MB", space.database_size_kb as f64 / 1024.0),
                "sa",
                1,
                "Status=ONLINE, Recovery=SIMPLE",
                cl("master"),
            ),
            (
                "tempdb",
                "8.00 MB".to_string(),
                "sa",
                2,
                "Status=ONLINE, Recovery=SIMPLE",
                cl("tempdb"),
            ),
            (
                "model",
                "8.00 MB".to_string(),
                "sa",
                3,
                "Status=ONLINE, Recovery=FULL",
                cl("model"),
            ),
            (
                "msdb",
                "8.00 MB".to_string(),
                "sa",
                4,
                "Status=ONLINE, Recovery=SIMPLE",
                cl("msdb"),
            ),
        ];

        let cols = vec![
            "name".into(),
            "db_size".into(),
            "owner".into(),
            "dbid".into(),
            "status".into(),
            "compatibility_level".into(),
        ];

        let mut rows = Vec::new();
        for (name, size, owner, dbid, status, compat) in default_dbs {
            if let Some(filter) = db_name {
                if !name.eq_ignore_ascii_case(filter) {
                    continue;
                }
            }
            rows.push(vec![
                name.to_string(),
                size,
                owner.to_string(),
                dbid.to_string(),
                status.to_string(),
                compat.to_string(),
            ]);
        }

        if let Some(filter) = db_name {
            if rows.is_empty() {
                if self.database_name.eq_ignore_ascii_case(filter) {
                    rows.push(vec![
                        self.database_name.clone(),
                        format!("{:.2} MB", space.database_size_kb as f64 / 1024.0),
                        "sa".to_string(),
                        "5".to_string(),
                        "Status=ONLINE, Recovery=FULL".to_string(),
                        cl(&self.database_name).to_string(),
                    ]);
                } else {
                    return Err(CasError::NotFound(format!(
                        "Database '{}' does not exist.",
                        filter
                    )));
                }
            }
        }

        Ok(AdminTable::new(cols, rows))
    }
}

/// Formats a SQL definition into an `sp_helptext` single-column `Text` table.
pub fn format_helptext(definition: &str) -> AdminTable {
    let rows: Vec<Vec<String>> = definition
        .lines()
        .map(|line| vec![format!("{}\n", line)])
        .collect();
    AdminTable::new(vec!["Text".into()], rows)
}

/// Implements `sp_help [object_name]`: lists all tables or detailed column metadata for one table.
pub fn sp_help(catalog: &CatalogManager, object_name: Option<&str>) -> CasResult<Vec<AdminTable>> {
    let all_tables = catalog.list_tables(None);
    match object_name {
        None => {
            let mut sorted = all_tables;
            sorted.sort_by(|a, b| {
                a.schema
                    .to_lowercase()
                    .cmp(&b.schema.to_lowercase())
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            let cols = vec!["Name".into(), "Owner".into(), "Object_type".into()];
            let rows = sorted
                .into_iter()
                .map(|t| vec![t.name, t.schema, "user table".into()])
                .collect();
            Ok(vec![AdminTable::new(cols, rows)])
        }
        Some(obj) => {
            let tbl = find_table(&all_tables, obj).ok_or_else(|| {
                CasError::NotFound(format!("The object '{}' does not exist in database.", obj))
            })?;

            let summary = AdminTable::new(
                vec!["Name".into(), "Owner".into(), "Type".into()],
                vec![vec![
                    tbl.name.clone(),
                    tbl.schema.clone(),
                    "user table".into(),
                ]],
            );

            let columns_tbl = AdminTable::new(
                vec![
                    "Column_name".into(),
                    "Type".into(),
                    "Nullable".into(),
                    "Primary_Key".into(),
                ],
                tbl.columns
                    .iter()
                    .map(|c| {
                        vec![
                            c.name.clone(),
                            c.type_name.clone(),
                            if c.nullable { "yes".into() } else { "no".into() },
                            if c.is_pk { "yes".into() } else { "no".into() },
                        ]
                    })
                    .collect(),
            );

            Ok(vec![summary, columns_tbl])
        }
    }
}

/// Implements `sp_helpindex <table_name>` using primary key metadata from the catalog.
pub fn sp_helpindex(catalog: &CatalogManager, table_name: &str) -> CasResult<AdminTable> {
    let all_tables = catalog.list_tables(None);
    let tbl = find_table(&all_tables, table_name).ok_or_else(|| {
        CasError::NotFound(format!("The object '{}' does not exist.", table_name))
    })?;

    let mut entries = Vec::new();
    let pk_cols: Vec<String> = tbl
        .columns
        .iter()
        .filter(|c| c.is_pk)
        .map(|c| c.name.clone())
        .collect();
    if !pk_cols.is_empty() {
        entries.push(IndexHelpEntry {
            index_name: format!("PK_{}", tbl.name),
            index_description: "clustered, unique, primary key located on PRIMARY".into(),
            index_keys: pk_cols.join(", "),
        });
    }
    Ok(sp_helpindex_from_entries(&entries))
}

/// Formats explicit index entries as an `sp_helpindex` result table.
pub fn sp_helpindex_from_entries(entries: &[IndexHelpEntry]) -> AdminTable {
    let cols = vec![
        "index_name".into(),
        "index_description".into(),
        "index_keys".into(),
    ];
    let rows = entries
        .iter()
        .map(|e| {
            vec![
                e.index_name.clone(),
                e.index_description.clone(),
                e.index_keys.clone(),
            ]
        })
        .collect();
    AdminTable::new(cols, rows)
}

/// Implements `sp_rename @objname, @newname [, @objtype]` for tables (`OBJECT`) and columns (`COLUMN`).
pub fn sp_rename(
    catalog: &mut CatalogManager,
    old_name: &str,
    new_name: &str,
    object_type: Option<&str>,
) -> CasResult<AdminTable> {
    let new_trimmed = new_name.trim();
    if new_trimmed.is_empty() {
        return Err(CasError::Invalid("new name cannot be empty".into()));
    }
    let kind = object_type
        .unwrap_or("OBJECT")
        .trim()
        .to_ascii_uppercase();

    match kind.as_str() {
        "OBJECT" | "TABLE" => {
            let all_tables = catalog.list_tables(None);
            let old_tbl = find_table(&all_tables, old_name)
                .ok_or_else(|| CasError::NotFound(format!("object '{}' not found", old_name)))?
                .clone();

            let (target_schema, target_name) = split_schema_object(new_trimmed, &old_tbl.schema);
            if catalog.table_exists(&target_schema, &target_name) {
                return Err(CasError::Invalid(format!(
                    "target table '{}.{}' already exists",
                    target_schema, target_name
                )));
            }

            let current_db = catalog.current_database().to_string();
            let old_key = resolve_storage_key(catalog, &current_db, &old_tbl.schema, &old_tbl.name);
            let rows = catalog.storage_ref().scan_rows(&old_key)?;

            catalog.create_table(&target_schema, &target_name, old_tbl.columns.clone())?;
            let new_key = resolve_storage_key(catalog, &current_db, &target_schema, &target_name);
            for row in rows {
                catalog.storage().insert_row(&new_key, row)?;
            }
            catalog.drop_table(&old_tbl.schema, &old_tbl.name)?;

            Ok(AdminTable::new(
                vec!["Message".into()],
                vec![vec![format!(
                    "Caution: Changing any part of an object name could break scripts and stored procedures. Renamed '{}.{}' to '{}.{}'.",
                    old_tbl.schema, old_tbl.name, target_schema, target_name
                )]],
            ))
        }
        "COLUMN" => {
            // Expected format: "table.column" or "schema.table.column"
            let parts: Vec<&str> = old_name.split('.').collect();
            let (table_ref, old_col) = match parts.as_slice() {
                [tbl, col] => ((*tbl).to_string(), (*col).to_string()),
                [schema, tbl, col] => (format!("{}.{}", schema, tbl), (*col).to_string()),
                _ => {
                    return Err(CasError::Invalid(format!(
                        "sp_rename COLUMN expects 'table.column' or 'schema.table.column', got '{}'",
                        old_name
                    )));
                }
            };

            let all_tables = catalog.list_tables(None);
            let tbl = find_table(&all_tables, &table_ref)
                .ok_or_else(|| CasError::NotFound(format!("table '{}' not found", table_ref)))?
                .clone();

            let mut updated_cols = tbl.columns.clone();
            let mut found = false;
            for col in &mut updated_cols {
                if col.name.eq_ignore_ascii_case(new_trimmed) {
                    return Err(CasError::Invalid(format!(
                        "column '{}' already exists on '{}.{}'",
                        new_trimmed, tbl.schema, tbl.name
                    )));
                }
            }
            for col in &mut updated_cols {
                if col.name.eq_ignore_ascii_case(&old_col) {
                    col.name = new_trimmed.to_string();
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(CasError::NotFound(format!(
                    "column '{}' not found on '{}.{}'",
                    old_col, tbl.schema, tbl.name
                )));
            }

            let current_db = catalog.current_database().to_string();
            let storage_key = resolve_storage_key(catalog, &current_db, &tbl.schema, &tbl.name);
            let rows = catalog.storage_ref().scan_rows(&storage_key)?;
            catalog.drop_table(&tbl.schema, &tbl.name)?;
            catalog.create_table(&tbl.schema, &tbl.name, updated_cols)?;
            let new_storage_key = resolve_storage_key(catalog, &current_db, &tbl.schema, &tbl.name);
            for row in rows {
                catalog.storage().insert_row(&new_storage_key, row)?;
            }

            Ok(AdminTable::new(
                vec!["Message".into()],
                vec![vec![format!(
                    "Caution: Changing any part of an object name could break scripts and stored procedures. Renamed column '{}' to '{}' on '{}.{}'.",
                    old_col, new_trimmed, tbl.schema, tbl.name
                )]],
            ))
        }
        other => Err(CasError::Invalid(format!(
            "unsupported sp_rename object_type '{}'",
            other
        ))),
    }
}

fn resolve_target_db<'a>(catalog: &'a CatalogManager, configured: &'a str) -> &'a str {
    if !configured.eq_ignore_ascii_case("master") && catalog.database_exists(configured) {
        configured
    } else {
        catalog.current_database()
    }
}

fn resolve_db_override<'a>(
    catalog: &'a CatalogManager,
    configured: &'a str,
    db: Option<&str>,
) -> CasResult<&'a str> {
    match db {
        Some(d) => catalog
            .get_database(d)
            .map(|m| m.name.as_str())
            .ok_or_else(|| CasError::Sql {
                number: 911,
                message: format!(
                    "Database '{}' does not exist. Make sure that the name is entered correctly.",
                    d
                ),
            }),
        None => Ok(resolve_target_db(catalog, configured)),
    }
}

/// Colunas com nome diferente do guardado no armazenamento. O rename não o troca, e a 0.2.0 não regravava as linhas no DROP COLUMN:
/// os dois casos são iguais aqui.
pub fn column_name_warning(table: &TableMeta, stored: &[ColumnDef]) -> Option<String> {
    let renamed: Vec<String> = table.columns.iter().zip(stored).filter(|(c, s)| !c.name.eq_ignore_ascii_case(&s.name))
        .map(|(c, s)| format!("'{}' no catálogo e '{}' no armazenamento", c.name, s.name)).collect();
    (!renamed.is_empty()).then(|| format!(
        "Tabela '{}.{}.{}' com nome de coluna diferente: {}. É normal depois de renomear uma coluna. Se houve DROP COLUMN na versão \
         0.2.0, os valores podem estar na coluna errada: confira os dados.",
        table.database, table.schema, table.name, renamed.join(", ")
    ))
}

/// Erros e avisos dos índices da tabela: os que faltam, sobram ou não correspondem ao catálogo e às linhas. Com `offline`, o que falta
/// ou está vazio é aviso: a abertura do servidor (`reconcile_indexes`) refaz os dois casos.
fn index_issues(storage: &StorageManager, table: &TableMeta, rows: &[(RowId, Vec<u8>)], offline: bool) -> CasResult<(Vec<String>, Vec<String>)> {
    let (mut issues, mut warnings) = (Vec::new(), Vec::new());
    let not_built = |name: &str| format!("Índice '{name}' ainda não construído: será refeito na próxima abertura do servidor. As chaves repetidas só são conferidas depois disso.");
    let stored = storage.list_table_indexes(&table.storage_key);
    let wanted: Vec<_> = table.indexes.iter().filter_map(|idx| Some((table.storage_index(idx)?, idx.filter_expr.is_some()))).collect();
    for index in stored.iter().filter(|s| !wanted.iter().any(|(w, _)| w.name == s.name)) {
        issues.push(format!("Index '{}' exists in storage but is missing in catalog.", index.name));
    }
    for (index, filtered) in &wanted {
        let Some(found) = stored.iter().find(|s| s.name == index.name) else {
            if offline {
                warnings.push(not_built(&index.name));
                continue;
            }
            issues.push(format!("Index '{}' exists in catalog but is missing in storage.", index.name));
            continue;
        };
        if !found.same_definition(index) {
            issues.push(format!("Index '{}' has a different definition in storage.", index.name));
            continue;
        }
        let (missing, extra) = storage.index_mismatches(&index.name, rows)?;
        if offline && missing > 0 && storage.get_index(&index.name).is_some_and(|i| i.is_empty()) {
            warnings.push(not_built(&index.name));
        } else if missing + extra > 0 {
            issues.push(format!("Index '{}' does not match the table rows: {missing} rows missing, {extra} extra entries.", index.name));
        }
        // Fora do filtro as linhas podem repetir a chave, e o índice guarda todas.
        let repeated = storage.get_index(&index.name).filter(|_| index.is_unique() && !filtered).map_or(0, |i| i.repeated_keys());
        if repeated > 0 {
            issues.push(format!("Unique index '{}' has {repeated} duplicate keys.", index.name));
        }
    }
    Ok((issues, warnings))
}

fn resolve_storage_key(catalog: &CatalogManager, db: &str, schema: &str, table: &str) -> String {
    catalog
        .storage_key_for(db, schema, table)
        .unwrap_or_else(|| format!("{}.{}", schema, table))
}

fn find_table<'a>(tables: &'a [TableMeta], name: &str) -> Option<&'a TableMeta> {
    let trimmed = name.trim();
    if let Some((schema, tbl)) = trimmed.split_once('.') {
        tables
            .iter()
            .find(|t| t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(tbl))
    } else {
        tables
            .iter()
            .find(|t| t.schema.eq_ignore_ascii_case("dbo") && t.name.eq_ignore_ascii_case(trimmed))
            .or_else(|| {
                tables
                    .iter()
                    .find(|t| t.name.eq_ignore_ascii_case(trimmed))
            })
    }
}

fn split_schema_object(name: &str, default_schema: &str) -> (String, String) {
    if let Some((s, o)) = name.split_once('.') {
        (s.trim().to_string(), o.trim().to_string())
    } else {
        (default_schema.to_string(), name.trim().to_string())
    }
}

fn option_to_row(o: &ConfigOption) -> Vec<String> {
    vec![
        o.name.clone(),
        o.minimum.to_string(),
        o.maximum.to_string(),
        o.config_value.to_string(),
        o.run_value.to_string(),
    ]
}

fn default_config_options() -> Vec<ConfigOption> {
    let mut opts = vec![
        ConfigOption {
            name: "backup compression default".into(),
            minimum: 0,
            maximum: 1,
            config_value: 0,
            run_value: 0,
            is_dynamic: true,
            is_advanced: false,
            description: "Enable compression of backups by default".into(),
        },
        ConfigOption {
            name: "cost threshold for parallelism".into(),
            minimum: 0,
            maximum: 32767,
            config_value: 5,
            run_value: 5,
            is_dynamic: true,
            is_advanced: true,
            description: "Cost threshold for parallel query plans".into(),
        },
        ConfigOption {
            name: "default language".into(),
            minimum: 0,
            maximum: 9999,
            config_value: 0,
            run_value: 0,
            is_dynamic: true,
            is_advanced: false,
            description: "Default language ID".into(),
        },
        ConfigOption {
            name: "fill factor (%)".into(),
            minimum: 0,
            maximum: 100,
            config_value: 0,
            run_value: 0,
            is_dynamic: false,
            is_advanced: true,
            description: "Default fill factor percentage for index pages".into(),
        },
        ConfigOption {
            name: "locks".into(),
            minimum: 0,
            maximum: 2147483647,
            config_value: 0,
            run_value: 0,
            is_dynamic: false,
            is_advanced: true,
            description: "Maximum number of locks (0 = dynamic)".into(),
        },
        ConfigOption {
            name: "max degree of parallelism".into(),
            minimum: 0,
            maximum: 32767,
            config_value: 0,
            run_value: 0,
            is_dynamic: true,
            is_advanced: true,
            description: "Maximum number of processors used for parallel plan execution".into(),
        },
        ConfigOption {
            name: "max server memory (MB)".into(),
            minimum: 128,
            maximum: 2147483647,
            config_value: 2147483647,
            run_value: 2147483647,
            is_dynamic: true,
            is_advanced: true,
            description: "Maximum size of server memory (MB)".into(),
        },
        ConfigOption {
            name: "min server memory (MB)".into(),
            minimum: 0,
            maximum: 2147483647,
            config_value: 0,
            run_value: 0,
            is_dynamic: true,
            is_advanced: true,
            description: "Minimum size of server memory (MB)".into(),
        },
        ConfigOption {
            name: "recovery interval (min)".into(),
            minimum: 0,
            maximum: 32767,
            config_value: 0,
            run_value: 0,
            is_dynamic: true,
            is_advanced: true,
            description: "Maximum recovery interval in minutes".into(),
        },
        ConfigOption {
            name: "remote query timeout (s)".into(),
            minimum: 0,
            maximum: 2147483647,
            config_value: 600,
            run_value: 600,
            is_dynamic: true,
            is_advanced: false,
            description: "Remote query timeout in seconds".into(),
        },
        ConfigOption {
            name: "show advanced options".into(),
            minimum: 0,
            maximum: 1,
            config_value: 0,
            run_value: 0,
            is_dynamic: true,
            is_advanced: false,
            description: "Show advanced options in sp_configure".into(),
        },
        ConfigOption {
            name: "user connections".into(),
            minimum: 0,
            maximum: 32767,
            config_value: 0,
            run_value: 0,
            is_dynamic: false,
            is_advanced: true,
            description: "Number of user connections allowed (0 = unlimited)".into(),
        },
    ];
    // (name, min, max, default, is_dynamic, is_advanced)
    const EXTRA: &[(&str, i64, i64, i64, bool, bool)] = &[
        ("access check cache bucket count", 0, 65536, 0, true, true),
        // ponytail: afinidade so e registrada (o motor nao fixa threads em CPUs).
        ("affinity I/O mask", -2147483648, 2147483647, 0, false, true),
        ("affinity mask", -2147483648, 2147483647, 0, true, true),
        ("affinity64 I/O mask", -2147483648, 2147483647, 0, false, true),
        ("affinity64 mask", -2147483648, 2147483647, 0, true, true),
        ("access check cache quota", 0, 2147483647, 0, true, true),
        ("Ad Hoc Distributed Queries", 0, 1, 0, true, true),
        ("Agent XPs", 0, 1, 1, true, true),
        ("allow updates", 0, 1, 0, true, false),
        ("backup checksum default", 0, 1, 0, true, false),
        ("blocked process threshold (s)", 0, 86400, 0, true, true),
        ("c2 audit mode", 0, 1, 0, false, true),
        ("clr enabled", 0, 1, 0, true, false),
        ("clr strict security", 1, 1, 1, true, true),
        ("common criteria compliance enabled", 0, 1, 0, false, true),
        ("contained database authentication", 0, 1, 0, true, false),
        ("cross db ownership chaining", 0, 1, 0, true, false),
        ("cursor threshold", -1, 2147483647, -1, true, true),
        ("Database Mail XPs", 0, 1, 0, true, true),
        ("default full-text language", 0, 2147483647, 1033, true, true),
        ("default trace enabled", 0, 1, 1, true, true),
        ("disallow results from triggers", 0, 1, 0, true, true),
        ("filestream access level", 0, 2, 0, true, false),
        ("in-doubt xact resolution", 0, 2, 0, true, true),
        ("index create memory (KB)", 0, 2147483647, 0, true, true),
        ("lightweight pooling", 0, 1, 0, false, true),
        ("max text repl size (B)", -1, 2147483647, 65536, true, false),
        ("max worker threads", 0, 65535, 0, true, true),
        ("media retention", 0, 365, 0, false, true),
        ("min memory per query (KB)", 512, 2147483647, 1024, true, true),
        ("nested triggers", 0, 1, 1, true, true),
        ("network packet size (B)", 512, 32767, 4096, true, true),
        ("Ole Automation Procedures", 0, 1, 0, true, true),
        ("open objects", 0, 2147483647, 0, false, true),
        ("optimize for ad hoc workloads", 0, 1, 0, true, true),
        ("PH timeout (s)", 1, 3600, 60, true, true),
        ("precompute rank", 0, 1, 0, true, true),
        ("priority boost", 0, 1, 0, false, true),
        ("query governor cost limit", 0, 2147483647, 0, true, true),
        ("query wait (s)", -1, 2147483647, -1, true, true),
        ("remote access", 0, 1, 1, false, false),
        ("remote admin connections", 0, 1, 0, true, false),
        ("remote login timeout (s)", 0, 2147483647, 10, true, false),
        ("remote proc trans", 0, 1, 0, true, false),
        ("scan for startup procs", 0, 1, 0, false, true),
        ("server trigger recursion", 0, 1, 1, true, false),
        ("set working set size", 0, 1, 0, false, true),
        ("SMO and DMO XPs", 0, 1, 1, true, true),
        ("transform noise words", 0, 1, 0, true, true),
        ("two digit year cutoff", 1753, 9999, 2049, true, true),
        ("user options", 0, 32767, 0, true, false),
        ("xp_cmdshell", 0, 1, 0, true, true),
    ];
    for &(name, minimum, maximum, v, is_dynamic, is_advanced) in EXTRA {
        opts.push(ConfigOption {
            name: name.into(),
            minimum,
            maximum,
            config_value: v,
            run_value: v,
            is_dynamic,
            is_advanced,
            description: name.into(),
        });
    }
    opts.sort_by_key(|o| o.name.to_ascii_lowercase());
    opts
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_catalog::ColumnMeta;
    use std::io::{Seek, SeekFrom, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cassql_admin_{}_{}_{}",
            tag,
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_col(name: &str, type_name: &str, nullable: bool, is_pk: bool) -> ColumnMeta {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "type_name": type_name,
            "nullable": nullable,
            "is_pk": is_pk,
        }))
        .unwrap()
    }

    #[test]
    fn test_sp_configure_bounds_advanced_and_reconfigure() {
        let dir = temp_dir("sp_configure");
        let mut admin = AdminManager::open(dir.clone()).unwrap();

        // Advanced option should be hidden before enabling `show advanced options`
        assert!(admin
            .sp_configure(Some("max server memory (MB)"), Some(4096))
            .is_err());

        // Enable show advanced options + RECONFIGURE
        admin
            .sp_configure(Some("show advanced options"), Some(1))
            .unwrap();
        assert_eq!(admin.reconfigure(false).unwrap(), 1);

        // Out-of-bounds value must be rejected
        let err = admin
            .sp_configure(Some("max server memory (MB)"), Some(64))
            .unwrap_err();
        assert!(matches!(err, CasError::Sql { number: 15129, .. }));

        // Valid update + RECONFIGURE
        admin
            .sp_configure(Some("max server memory (MB)"), Some(4096))
            .unwrap();
        admin
            .sp_configure(Some("max degree of parallelism"), Some(4))
            .unwrap();
        admin
            .sp_configure(Some("backup compression default"), Some(1))
            .unwrap();
        assert_eq!(admin.reconfigure(false).unwrap(), 3);

        // Verify persistence across reopen
        let reopened = AdminManager::open(dir.clone()).unwrap();
        assert_eq!(
            reopened
                .get_option("max server memory (MB)")
                .unwrap()
                .run_value,
            4096
        );
        assert_eq!(
            reopened
                .get_option("max degree of parallelism")
                .unwrap()
                .run_value,
            4
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_check_db_clean_and_corrupted_page_detection() {
        let dir = temp_dir("checkdb");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();
        catalog
            .create_table(
                "dbo",
                "Accounts",
                vec![
                    make_col("Id", "INT", false, false),
                    make_col("Balance", "BIGINT", false, false),
                ],
            )
            .unwrap();
        let key = catalog.storage_key_for("master", "dbo", "Accounts").unwrap();
        catalog
            .storage()
            .insert_row(&key, b"1|1000".to_vec())
            .unwrap();
        catalog
            .storage()
            .insert_row(&key, b"2|2500".to_vec())
            .unwrap();
        catalog.storage().checkpoint().unwrap();

        let admin = AdminManager::open(dir.clone()).unwrap();
        let report = admin.check_db(&catalog).unwrap();
        assert!(report.is_clean, "expected clean report, got {:?}", report);
        assert_eq!(report.tables_checked, 1);
        assert!(report.pages_checked >= 1);
        assert_eq!(report.rows_verified, 2);

        // Corrupt a byte in page 0 payload inside casdata.db without updating checksum
        {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join("casdata.db"))
                .unwrap();
            f.seek(SeekFrom::Start((PAGE_SIZE - 1) as u64)).unwrap();
            f.write_all(&[0xFF]).unwrap();
            f.sync_all().unwrap();
        }

        let bad_report = admin.check_db(&catalog).unwrap();
        assert!(!bad_report.is_clean);
        assert!(bad_report.consistency_errors >= 1);
        assert!(bad_report
            .issues
            .iter()
            .any(|i| i.message.contains("checksum mismatch")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// O nome da coluna difere do guardado no armazenamento depois de um rename, e também quando a 0.2.0 fez ADD e DROP COLUMN sem
    /// regravar as linhas: os dois casos são iguais aqui, e por isso é aviso. Contagem diferente continua erro.
    #[test]
    fn checkdb_avisa_nome_de_coluna_diferente_do_armazenamento() {
        let add = |c: &mut CatalogManager| c.alter_table_add_column_in_db("master", "dbo", "t", make_col("c", "INT", true, false)).unwrap();
        let drop = |c: &mut CatalogManager, name: &str| c.alter_table_drop_column_in_db("master", "dbo", "t", name).unwrap();
        let insert = |c: &mut CatalogManager, row: &str| {
            let key = c.storage_key_for("master", "dbo", "t").unwrap();
            c.storage().insert_row(&key, row.as_bytes().to_vec()).unwrap();
        };
        type Case<'a> = (&'a str, Box<dyn Fn(&mut CatalogManager) + 'a>, Option<&'a str>, usize);
        let cases: Vec<Case> = vec![
            ("igual", Box::new(|_| {}), None, 0),
            ("rename", Box::new(|c| { c.rename_column_in_db("master", "dbo", "t", "v", "x").unwrap(); }), Some("'x' no catálogo e 'v' no armazenamento"), 0),
            ("rename só de caixa", Box::new(|c| { c.rename_column_in_db("master", "dbo", "t", "v", "V").unwrap(); }), None, 0),
            ("ADD c, DROP v", Box::new(|c| { add(c); drop(c, "v"); }), Some("'c' no catálogo e 'v' no armazenamento"), 0),
            ("ADD c, INSERT, DROP v", Box::new(|c| { add(c); insert(c, "[3,30,8]"); drop(c, "v"); }), Some("'c' no catálogo e 'v' no armazenamento"), 0),
            // A linha fica mais larga do que o catálogo com todos os valores certos: a largura não prova dano.
            ("ADD c, INSERT, DROP c", Box::new(|c| { add(c); insert(c, "[3,30,8]"); drop(c, "c"); }), None, 0),
            ("DROP v", Box::new(|c| drop(c, "v")), None, 1),
        ];
        for (case, change, warning, errors) in cases {
            let dir = temp_dir("nome_de_coluna");
            let mut catalog = CatalogManager::open(dir.clone()).unwrap();
            catalog.create_table("dbo", "t", vec![make_col("id", "INT", false, false), make_col("v", "INT", true, false)]).unwrap();
            insert(&mut catalog, "[1,10]");
            change(&mut catalog);
            let report = AdminManager::open(dir.clone()).unwrap().check_db(&catalog).unwrap();
            assert_eq!((report.consistency_errors, report.is_clean), (errors, errors == 0), "{case}: {report:?}");
            assert_eq!(report.to_table().rows[0][6], if errors == 0 { "OK" } else { "ERRORS_FOUND" }, "{case}");
            let warnings: Vec<_> = report.issues.iter().filter(|i| i.severity == "WARNING").map(|i| i.message.as_str()).collect();
            assert_eq!(warnings.len(), usize::from(warning.is_some()), "{case}: {report:?}");
            if let Some(text) = warning {
                assert!(warnings[0].contains("'master.dbo.t'") && warnings[0].contains(text) && warnings[0].contains("DROP COLUMN"), "{case}: {warnings:?}");
                assert!(report.summary().contains(warnings[0]), "{case}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Sem o servidor, o índice que falta ou está vazio é aviso, porque a abertura o refaz. Com ele aberto, e quando há entradas que
    /// não batem com as linhas, é erro.
    #[test]
    fn checkdb_sem_o_servidor_separa_indice_nao_construido_de_indice_errado() {
        let dir = temp_dir("indice_nao_construido");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();
        catalog.create_table("dbo", "t", vec![make_col("id", "INT", false, true), make_col("v", "INT", true, false)]).unwrap();
        let table = catalog.get_table("dbo", "t").unwrap().clone();
        let index = table.storage_index(&table.indexes[0]).unwrap();
        let admin = AdminManager::open(dir.clone()).unwrap();
        let check = |catalog: &CatalogManager, case: &str, offline: (usize, usize), open: usize| {
            let report = admin.check_db_at(catalog, Some(&dir)).unwrap();
            let warnings = report.issues.iter().filter(|i| i.severity == "WARNING" && i.message.contains("próxima abertura do servidor")).count();
            assert_eq!((report.consistency_errors, warnings, report.is_clean), (offline.0, offline.1, offline.0 == 0), "{case}: {report:?}");
            let report = admin.check_db_in(catalog, Some(&dir), None).unwrap();
            assert_eq!((report.consistency_errors, report.is_clean), (open, open == 0), "{case}: {report:?}");
        };
        catalog.storage().insert_row(&table.storage_key, br#"[{"I32":1},{"I32":10}]"#.to_vec()).unwrap();
        check(&catalog, "ausente", (0, 1), 1);
        catalog.storage().create_index(index).unwrap();
        check(&catalog, "vazio", (0, 1), 1);
        catalog.storage().rebuild_indexes_from_heap(None).unwrap();
        check(&catalog, "completo", (0, 0), 0);
        catalog.storage().insert_row(&table.storage_key, br#"[{"I32":2},{"I32":20}]"#.to_vec()).unwrap();
        check(&catalog, "falta uma linha", (1, 0), 1);
        drop(catalog);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_space_used_and_sp_help_helpers_and_sp_rename() {
        let dir = temp_dir("space_help");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();
        catalog
            .create_table(
                "dbo",
                "Orders",
                vec![
                    make_col("OrderId", "INT", false, true),
                    make_col("Customer", "NVARCHAR(100)", false, false),
                ],
            )
            .unwrap();
        let key = catalog.storage_key_for("master", "dbo", "Orders").unwrap();
        for i in 0..10 {
            let row = format!("{}|Customer_{}", i, i).into_bytes();
            catalog.storage().insert_row(&key, row).unwrap();
        }

        let mut admin = AdminManager::open(dir.clone()).unwrap();
        let space = admin.space_used(&catalog, Some("Orders")).unwrap();
        assert_eq!(space.tables.len(), 1);
        assert_eq!(space.tables[0].rows, 10);
        assert!(space.tables[0].data_bytes > 0);
        assert!(space.tables[0].reserved_kb >= 8);

        let help_all = sp_help(&catalog, None).unwrap();
        assert_eq!(help_all.len(), 1);
        assert_eq!(help_all[0].rows.len(), 1);

        let help_orders = sp_help(&catalog, Some("dbo.Orders")).unwrap();
        assert_eq!(help_orders.len(), 2);
        assert_eq!(help_orders[1].rows.len(), 2);

        let idx_tbl = sp_helpindex(&catalog, "Orders").unwrap();
        assert_eq!(idx_tbl.rows.len(), 1);
        assert_eq!(idx_tbl.rows[0][0], "PK_Orders");
        assert_eq!(idx_tbl.rows[0][2], "OrderId");

        let helpdb = admin.sp_helpdb(&catalog, Some("master")).unwrap();
        assert_eq!(helpdb.rows.len(), 1);
        assert_eq!(helpdb.rows[0][0], "master");

        admin.register_object_definition(
            "dbo.v_Orders",
            "CREATE VIEW dbo.v_Orders AS\nSELECT OrderId, Customer FROM dbo.Orders;",
        );
        let helptext = admin.sp_helptext("dbo.v_Orders", None).unwrap();
        assert_eq!(helptext.rows.len(), 2);

        // Rename table and verify all 10 rows survive
        sp_rename(&mut catalog, "dbo.Orders", "OrdersArchive", Some("OBJECT")).unwrap();
        assert!(!catalog.table_exists("dbo", "Orders"));
        assert!(catalog.table_exists("dbo", "OrdersArchive"));
        assert_eq!(
            catalog
                .storage_ref()
                .scan_rows(&catalog.storage_key_for("master", "dbo", "OrdersArchive").unwrap())
                .unwrap()
                .len(),
            10
        );

        // Rename column
        sp_rename(
            &mut catalog,
            "dbo.OrdersArchive.Customer",
            "CustomerName",
            Some("COLUMN"),
        )
        .unwrap();
        let renamed_tbl = catalog.get_table("dbo", "OrdersArchive").unwrap();
        assert!(renamed_tbl.columns.iter().any(|c| c.name == "CustomerName"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sp_configure_visibility_and_reconfigure_override() {
        let mut admin = AdminManager::in_memory();
        let basic_tbl = admin.sp_configure(None, None).unwrap();
        // Advanced options are hidden initially
        assert!(!basic_tbl
            .rows
            .iter()
            .any(|r| r[0] == "max server memory (MB)"));

        admin
            .sp_configure(Some("show advanced options"), Some(1))
            .unwrap();
        admin.reconfigure(false).unwrap();
        let full_tbl = admin.sp_configure(None, None).unwrap();
        assert!(full_tbl
            .rows
            .iter()
            .any(|r| r[0] == "max server memory (MB)"));

        // min > max rejected without override, accepted with override
        admin
            .sp_configure(Some("max server memory (MB)"), Some(512))
            .unwrap();
        admin
            .sp_configure(Some("min server memory (MB)"), Some(1024))
            .unwrap();
        assert!(admin.reconfigure(false).is_err());
        assert!(admin.reconfigure(true).unwrap() >= 2);
    }

    #[test]
    fn test_check_db_detects_orphan_storage_table_and_full_space_used() {
        let dir = temp_dir("orphan");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();
        catalog
            .create_table("dbo", "ValidTable", vec![make_col("Id", "INT", false, true)])
            .unwrap();
        // Inject orphan directly into storage without catalog entry
        catalog
            .storage()
            .create_table(cassql_storage::TableDef {
                name: "dbo.OrphanTable".into(),
                columns: vec![cassql_storage::ColumnDef {
                    name: "X".into(),
                    type_name: "INT".into(),
                    nullable: false,
                }],
                pages: vec![],
            })
            .unwrap();

        let admin = AdminManager::open(dir.clone()).unwrap();
        let report = admin.check_db(&catalog).unwrap();
        assert!(!report.is_clean);
        assert!(report
            .issues
            .iter()
            .any(|i| i.object == "dbo.OrphanTable" && i.message.contains("Orphan")));

        let full_space = admin.space_used(&catalog, None).unwrap();
        assert_eq!(full_space.tables.len(), 1);
        assert!(full_space.database_size_kb >= 8);
        assert_eq!(full_space.to_table().rows.len(), 1);
        assert!(report.summary().contains("CHECKDB found"));
        assert_eq!(report.to_table().rows[0][6], "ERRORS_FOUND");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_check_db_space_used_and_sp_rename_on_user_database() {
        let dir = temp_dir("user_db_multi");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();

        // Table in `master`
        catalog
            .create_table(
                "dbo",
                "MasterAudit",
                vec![make_col("Id", "INT", false, false)],
            )
            .unwrap();
        let master_sk = catalog
            .storage_key_for("master", "dbo", "MasterAudit")
            .unwrap();
        catalog
            .storage()
            .insert_row(&master_sk, b"1".to_vec())
            .unwrap();

        // Table in non-`master` user database `SalesDB`
        catalog.create_database("SalesDB").unwrap();
        catalog.set_current_database("SalesDB").unwrap();
        catalog
            .create_table(
                "dbo",
                "Invoices",
                vec![
                    make_col("InvoiceId", "INT", false, false),
                    make_col("Total", "DECIMAL(10,2)", false, false),
                ],
            )
            .unwrap();
        let sales_sk = catalog
            .storage_key_for("SalesDB", "dbo", "Invoices")
            .unwrap();
        catalog
            .storage()
            .insert_row(&sales_sk, b"100|49.95".to_vec())
            .unwrap();
        catalog
            .storage()
            .insert_row(&sales_sk, b"101|120.00".to_vec())
            .unwrap();
        catalog.storage().checkpoint().unwrap();

        // CHECKDB on SalesDB must be clean and must NOT flag master.dbo.MasterAudit as an orphan
        let admin_sales = AdminManager::open(dir.clone())
            .unwrap()
            .with_database_name("SalesDB");
        let rep_sales = admin_sales.check_db_at(&catalog, Some(&dir)).unwrap();
        assert!(
            rep_sales.is_clean,
            "expected clean SalesDB checkdb, got {:?}",
            rep_sales
        );
        assert_eq!(rep_sales.database, "SalesDB");
        assert_eq!(rep_sales.tables_checked, 1);
        assert_eq!(rep_sales.rows_verified, 2);
        assert!(rep_sales.pages_checked >= 2);

        // CHECKDB on master must also be clean and must NOT flag SalesDB.dbo.Invoices as an orphan
        catalog.set_current_database("master").unwrap();
        let admin_master = AdminManager::open(dir.clone()).unwrap();
        let rep_master = admin_master.check_db_at(&catalog, Some(&dir)).unwrap();
        assert!(
            rep_master.is_clean,
            "expected clean master checkdb, got {:?}",
            rep_master
        );
        assert_eq!(rep_master.database, "master");
        assert_eq!(rep_master.tables_checked, 1);
        assert_eq!(rep_master.rows_verified, 1);

        // space_used on SalesDB resolves storage_key_for properly
        let space_sales = admin_sales
            .space_used_at(&catalog, Some("Invoices"), Some(&dir))
            .unwrap();
        assert_eq!(space_sales.database_name, "SalesDB");
        assert_eq!(space_sales.tables.len(), 1);
        assert_eq!(space_sales.tables[0].rows, 2);
        assert!(space_sales.tables[0].data_bytes > 0);

        // sp_rename on SalesDB preserves rows using multi-DB storage keys
        catalog.set_current_database("SalesDB").unwrap();
        sp_rename(&mut catalog, "dbo.Invoices", "InvoicesArchive", Some("OBJECT")).unwrap();
        assert!(catalog.table_exists("dbo", "InvoicesArchive"));
        let renamed_sk = catalog
            .storage_key_for("SalesDB", "dbo", "InvoicesArchive")
            .unwrap();
        assert_eq!(
            catalog.storage_ref().scan_rows(&renamed_sk).unwrap().len(),
            2
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
