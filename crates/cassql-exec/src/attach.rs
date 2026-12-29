//! Imports a real SQL Server database into the engine: `CREATE DATABASE ... FOR ATTACH` (data
//! files) and `RESTORE DATABASE` from a Microsoft SQL Server `.bak`.
//!
//! Tables, columns and rows only (no indexes, constraints, views, procedures, functions or
//! triggers). Rows are streamed in a single pass and appended in batches, so a database of any
//! size is imported with bounded memory.

use crate::{Engine, ExecResult, SessionState};
use cassql_backup::mdf_reader::MdfReader;
use cassql_backup::msbak::MsBackup;
use cassql_catalog::{ColumnMeta, DatabaseState};
use cassql_core::{CasError, CasResult};
use std::path::Path;

const BATCH_ROWS: usize = 5_000;
const BATCH_BYTES: usize = 32 * 1024 * 1024;
const LOG_EVERY_ROWS: u64 = 100_000;
const MAX_NOTES: usize = 20;

fn sql_err(number: i32, message: String) -> CasError {
    CasError::Sql { number, message }
}

pub(crate) fn exec_attach(
    engine: &Engine,
    session: &mut SessionState,
    name: &str,
    files: &[String],
    rebuild_log: bool,
    out: &mut ExecResult,
) -> CasResult<()> {
    // ponytail: the `.ldf` is never read; the engine always builds a fresh log (implicit rebuild).
    let _ = rebuild_log;

    // FILESTREAM and memory-optimized containers are folders: their data is not imported.
    let containers: Vec<&String> = files.iter().filter(|f| Path::new(f.as_str()).is_dir()).collect();
    let data_files: Vec<String> = files
        .iter()
        .filter(|f| !f.to_ascii_lowercase().ends_with(".ldf") && !Path::new(f.as_str()).is_dir())
        .cloned()
        .collect();
    let Some(primary) = data_files.first() else {
        return Err(sql_err(5120, "Unable to open the physical file: no data file specified.".into()));
    };
    for f in &data_files {
        if !Path::new(f).is_file() {
            return Err(sql_err(
                5120,
                format!(
                    "Unable to open the physical file \"{}\". Operating system error 2: \"2(The system cannot find the file specified.)\".",
                    f
                ),
            ));
        }
    }
    if engine.catalog.lock().unwrap().database_exists(name) {
        return Err(sql_err(1801, format!("Database '{}' already exists. Choose a different database name.", name)));
    }

    if Path::new(primary).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("bak")) {
        crate::ledger::local_only()?;
        if data_files.len() != 1 || !containers.is_empty() {
            return Err(sql_err(40517, "ATTACH de cópia nativa requer um único arquivo .bak.".into()));
        }
        let headers = cassql_backup::restore_headeronly(Path::new(primary))?;
        if !headers.first().is_some_and(|header| header.source_format == cassql_backup::engine::BackupSourceFormat::CasSqlMtf
            && header.backup_kind == "D")
        {
            return Err(sql_err(40517, "ATTACH de cópia nativa requer um backup completo do casSQL.".into()));
        }
        return crate::exec_restore(engine, session, cassql_sql_parser::RestoreKind::Database, Some(name), primary, &[], out);
    }

    let mut reader = MdfReader::open(&data_files)?;
    tracing::info!(
        db = name,
        file = %primary,
        internal_name = reader.db_name(),
        version = reader.db_version(),
        tables = reader.tables().len(),
        "attach: opened data file"
    );
    let summary = import_new_database(engine, session, &mut reader, name)?;
    {
        let mut cat = engine.catalog.lock().unwrap();
        cassql_catalog::restore_broker(&mut cat, name, cassql_catalog::BrokerDatabaseOption::Disable)?;
    }
    out.rows_affected = summary.rows as usize;
    let skipped: String = containers.iter().map(|c| format!(" Folder '{c}' (FILESTREAM or memory-optimized data) was not imported.")).collect();
    // sent as an informational message: what was not imported must reach the person attaching
    out.push_info(format!(
        "Database '{}' attached: {} table(s), {} row(s) imported.{}{}",
        name,
        summary.tables,
        summary.rows,
        summary.details(),
        skipped
    ));
    out.push_info("O ATTACH de .mdf não importa filas, serviços nem conversas do Service Broker.".into());
    Ok(())
}

/// `RESTORE DATABASE` from a backup written by Microsoft SQL Server (full, one file, neither
/// compressed nor encrypted). `allow_fuzzy` = `WITH CONTINUE_AFTER_ERROR`.
pub(crate) fn exec_restore_ms(
    engine: &Engine,
    session: &SessionState,
    ms: &MsBackup,
    opts: &cassql_backup::RestoreOptions,
    allow_fuzzy: bool,
    out: &mut ExecResult,
) -> CasResult<()> {
    let (file_number, replace) = (opts.file_number, opts.replace);
    let set = ms.set(file_number)?;
    if opts.require_checksum && set.flags & 16 == 0 {
        return Err(sql_err(
            3187,
            "RESTORE WITH CHECKSUM cannot be specified because the backup set does not contain checksum information.".into(),
        ));
    }
    let name = opts.target_db_name.clone().unwrap_or_else(|| set.db_name.clone());
    // MOVE only relocates files, which the import does not keep; an unknown logical name is still an error.
    if let Some((logical, _)) = opts.file_moves.iter().find(|(l, _)| !set.files.iter().any(|f| f.logical_name.eq_ignore_ascii_case(l))) {
        return Err(sql_err(
            3234,
            format!("Logical file '{logical}' is not part of database '{name}'. Use RESTORE FILELISTONLY to list the logical file names."),
        ));
    }
    let existing = engine.catalog.lock().unwrap().get_database(&name).cloned();
    if let Some(db) = &existing {
        if db.is_system {
            return Err(sql_err(3708, format!("Cannot restore over the system database '{}'.", db.name)));
        }
        if db.state != DatabaseState::Online || cassql_backup::is_standby(&engine.data_dir, &db.name) {
            return Err(sql_err(
                3101,
                format!("Database '{}' has a restore in progress. Finish it (RESTORE DATABASE ... WITH RECOVERY) or drop the database first.", db.name),
            ));
        }
        if !replace {
            return Err(sql_err(
                3159,
                format!("Database '{}' already exists. Specify WITH REPLACE to overwrite it.", db.name),
            ));
        }
    }
    let (mut reader, fuzzy) = ms.reader(file_number, allow_fuzzy)?;
    tracing::info!(db = %name, source_db = %set.db_name, version = set.db_version, tables = reader.tables().len(), "restore: opened Microsoft backup");

    // An existing database is replaced only after the new one is complete: a restore that fails
    // half way must not destroy it. The unique name keeps the storage keys of the two apart.
    let work = match &existing {
        Some(_) => format!("{}_restore_{}", name, cassql_core::det::uuid_v4().simple()),
        None => name.clone(),
    };
    let summary = import_new_database(engine, session, &mut reader, &work)?;
    {
        let mut cat = engine.catalog.lock().unwrap();
        cassql_catalog::restore_broker(&mut cat, &work, opts.broker.unwrap_or_default())?;
    }
    if let Some(old) = existing {
        let mut cat = engine.catalog.lock().unwrap();
        let in_use = || sql_err(3101, format!("Exclusive access could not be obtained because the database '{}' is in use.", old.name));
        let free = if crate::database_feature_ddl_in_progress(engine, &old.name) || crate::has_open_ddl(engine, &old.name)
            || crate::ledger::has_open_changes(&cat, &engine.txn.lock().unwrap(), &old.name) {
            Err(in_use())
        } else { Ok(()) };
        if let Err(e) = free.and_then(|()| crate::settle_aborts(engine, &mut cat)).and_then(|()| cat.drop_database(&old.name)) {
            let work_id = cat.get_database(&work).map(|db| db.database_id);
            if cat.drop_database(&work).is_ok() {
                if let Some(id) = work_id { engine.query_store.after_drop(id); }
            }
            return Err(e);
        }
        engine.query_store.after_drop(old.database_id);
        // the old database is gone: never throw away the restored one, even if it keeps the work name
        let renamed = cat.rename_database(&work, &name).map_err(|e| {
            sql_err(3013, format!("The backup was restored as database '{work}', but renaming it to '{name}' failed: {e}"))
        })?;
        crate::ledger::after_drop(engine, old.database_id);
        drop(cat);
        let owner = engine.auth.database_owner(&old.name);
        let _ = engine.auth.drop_database_security(&old.name);
        let _ = engine.auth.rename_database_security(&work, &name, renamed.created_at_ms);
        // o dono continua o mesmo, como no RESTORE de um backup do casSQL
        engine.auth.set_database_owner(&name, &owner)?;
        let mut adm = engine.admin.lock().unwrap();
        let mut acc = adm.db_access(&name);
        if acc.read_only {
            acc.read_only = false;
            adm.set_db_access(&name, acc);
        }
    }
    let _ = cassql_backup::history::append_restore(
        &engine.data_dir,
        cassql_backup::history::RestoreRecord {
            restore_history_id: 0,
            restore_date: cassql_core::det::now_utc().to_rfc3339(),
            destination_database_name: name.clone(),
            user_name: session.login_name.clone(),
            backup_set_uuid: set.guid.clone(),
            restore_type: "D".to_string(),
            replace,
            recovery: true,
            stop_at: None,
            files: Vec::new(),
        },
    );
    let fuzzy_note = if fuzzy {
        " The backup was taken while the database was being changed and its log was not replayed: rows of unfinished transactions may be present."
    } else {
        ""
    };
    // ponytail: memory-optimized tables live in the container, not in data pages, and no sample
    // table could be made (LocalDB has no In-Memory OLTP compiler); read the container to import them.
    let mem_note = if set.files.iter().any(|f| f.file_type == cassql_backup::msbak::FILE_MEMORY_OPTIMIZED) {
        " The backup has a memory-optimized filegroup: memory-optimized tables are not imported."
    } else {
        ""
    };
    out.push_info(format!(
        "RESTORE DATABASE successfully processed database '{}' from a Microsoft SQL Server backup ('{}', FILE = {}): {} table(s), {} row(s).{}{}{}",
        name,
        set.db_name,
        file_number.max(1),
        summary.tables,
        summary.rows,
        fuzzy_note,
        mem_note,
        summary.details()
    ));
    Ok(())
}

/// Creates database `name` owned by the session login and fills it from `reader`; on failure
/// nothing of it is left behind.
fn import_new_database(
    engine: &Engine,
    session: &SessionState,
    reader: &mut MdfReader,
    name: &str,
) -> CasResult<Summary> {
    {
        let mut cat = engine.catalog.lock().unwrap();
        crate::sec::check_new_name(engine, &cat, name)?;
        cat.create_database(name)?;
    }
    crate::claim_database_name(engine, session, name)?;
    let summary = import(engine, reader, name, session.session_id).inspect_err(|_| {
        let _ = engine.catalog.lock().unwrap().drop_database(name);
        let _ = engine.auth.drop_database_security(name);
    })?;
    engine.query_store.after_create(&engine.catalog.lock().unwrap(), name);
    Ok(summary)
}

struct Summary {
    tables: usize,
    rows: u64,
    /// Everything that was not imported exactly as it is in the source.
    notes: Vec<String>,
}

impl Summary {
    fn details(&self) -> String {
        let mut m = String::from(
            " Only tables, columns and rows are imported: indexes, constraints, views, procedures, functions and triggers are not.",
        );
        for n in self.notes.iter().take(MAX_NOTES) {
            m.push_str(&format!(" {n}."));
        }
        if self.notes.len() > MAX_NOTES {
            m.push_str(&format!(" ... and {} more note(s).", self.notes.len() - MAX_NOTES));
        }
        m
    }
}
fn check_canceled(spid: u16) -> CasResult<()> {
    if cassql_types::cancel::requested(spid) {
        return Err(CasError::Sql {
            number: 3617,
            message: "The query has been canceled by the client.".into(),
        });
    }
    Ok(())
}

/// Buffered rows of one table, flushed to storage when either limit is reached.
struct Sink {
    storage_key: String,
    table: String,
    rows: Vec<Vec<u8>>,
    bytes: usize,
    total: u64,
    logged: u64,
}

impl Sink {
    fn flush(&mut self, engine: &Engine) -> CasResult<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.rows);
        self.bytes = 0;
        engine
            .catalog
            .lock()
            .unwrap()
            .storage()
            .insert_rows_append(&self.storage_key, batch)
    }
}

fn import(engine: &Engine, reader: &mut MdfReader, db: &str, spid: u16) -> CasResult<Summary> {
    let tables = reader.tables().to_vec();
    let mut notes = reader.notes().to_vec();
    let mut sinks: Vec<Option<Sink>> = Vec::with_capacity(tables.len());

    for t in &tables {
        check_canceled(spid)?;
        let columns: Vec<ColumnMeta> = t
            .columns
            .iter()
            .map(|c| {
                let mut m = ColumnMeta::new(c.name.clone(), c.type_name.clone(), c.nullable, false);
                if let Some(id) = c.identity {
                    m = m.with_identity(id.seed, id.increment);
                    m.identity_current = id.last;
                    m.identity_has_generated = id.generated;
                }
                m
            })
            .collect();
        let mut cat = engine.catalog.lock().unwrap();
        if !cat.schema_exists(db, &t.schema) {
            cat.create_schema_in_db(db, &t.schema)?;
        }
        match cat.create_table_in_db(db, &t.schema, &t.name, columns) {
            Ok(_) => {
                let storage_key = cat
                    .storage_key_for(db, &t.schema, &t.name)
                    .unwrap_or_else(|| format!("{}.{}", t.schema, t.name));
                sinks.push(Some(Sink {
                    storage_key,
                    table: t.name.clone(),
                    rows: Vec::with_capacity(BATCH_ROWS),
                    bytes: 0,
                    total: 0,
                    logged: 0,
                }));
            }
            Err(e) => {
                notes.push(format!("table {}.{} not imported ({})", t.schema, t.name, e));
                sinks.push(None);
            }
        }
    }

    let started = std::time::Instant::now();
    let mut pending = 0u64;
    let report = reader.scan_all(&mut |idx, row| {
        let Some(sink) = sinks.get_mut(idx).and_then(|s| s.as_mut()) else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&row)?;
        sink.bytes += bytes.len();
        sink.rows.push(bytes);
        sink.total += 1;
        pending += 1;
        if sink.rows.len() >= BATCH_ROWS || sink.bytes >= BATCH_BYTES {
            sink.flush(engine)?;
            check_canceled(spid)?;
        }
        if sink.total - sink.logged >= LOG_EVERY_ROWS {
            sink.logged = sink.total;
            tracing::info!(
                db,
                table = %sink.table,
                rows = sink.total,
                total_rows = pending,
                rows_per_s = (pending as f64 / started.elapsed().as_secs_f64().max(0.001)) as u64,
                "import: progress"
            );
        }
        Ok(())
    })?;

    let (mut imported, mut rows) = (0usize, 0u64);
    for (t, sink) in tables.iter().zip(sinks.iter_mut()) {
        let Some(sink) = sink else { continue };
        sink.flush(engine)?;
        imported += 1;
        rows += sink.total;
        // The source keeps its own row count per table: a difference means rows this reader missed.
        if sink.total as i64 != t.rows {
            notes.push(format!(
                "table {}.{}: {} row(s) imported, but the source catalog counts {}",
                t.schema, t.name, sink.total, t.rows
            ));
        }
        tracing::info!(db, table = %sink.table, rows = sink.total, "import: table imported");
    }
    notes.extend(report.notes);
    engine.catalog.lock().unwrap().storage().checkpoint()?;
    tracing::info!(db, tables = imported, rows, secs = started.elapsed().as_secs(), "import: finished");

    Ok(Summary { tables: imported, rows, notes })
}
