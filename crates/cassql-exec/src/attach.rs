//! Imports a real SQL Server database into the engine: `CREATE DATABASE ... FOR ATTACH` (data
//! files) and `RESTORE DATABASE` from a Microsoft SQL Server `.bak`.
//!
//! Tables, columns, rows, indexes, constraints, sequences, alias types, views, procedures, functions,
//! triggers and synonyms. Rows are streamed in a single pass and appended in batches; indexes and
//! constraints are added after them, and one the data or the engine refuses is left out with a
//! note, never a row. The file is not trusted: the text of a module is only parsed and stored,
//! and what has to be evaluated (computed columns, defaults, checks) runs as `dbo` of the new
//! database, not as the login that restores.

use crate::eval::RowContext;
use crate::{Engine, ExecResult, SessionState};
use cassql_backup::mdf_reader::{MdfReader, MdfTableInfo};
use cassql_backup::ms_schema::{MsModule, MsSchema, MsSequence};
use cassql_backup::msbak::MsBackup;
use cassql_catalog::{
    ColumnMeta, ConstraintKind, ConstraintMeta, DatabaseState, IndexCatalogMeta, IndexColumnMeta, ReferentialAction, SequenceMeta,
    TableMeta, UserTypeMeta,
};
use cassql_core::{CasError, CasResult};
use cassql_sql_lexer::{tokenize_spanned, Token};
use cassql_sql_parser::{parse_sql, InsertSource, ObjectName, OutputClause, Statement, TableFactor, TableWithJoins};
use cassql_types::{Collation, SqlValue};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

const BATCH_ROWS: usize = 5_000;
const BATCH_BYTES: usize = 32 * 1024 * 1024;
const LOG_EVERY_ROWS: u64 = 100_000;
/// UTF-16 units of one informational message: the TDS layer cuts it at 8000.
const MESSAGE_UNITS: usize = 4_000;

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
    let summary = import_new_database(engine, session, &mut reader, name, None, None)?;
    {
        let mut cat = engine.catalog.lock().unwrap();
        cassql_catalog::restore_broker(&mut cat, name, cassql_catalog::BrokerDatabaseOption::Disable)?;
    }
    out.rows_affected = summary.rows as usize;
    let skipped: String = containers.iter().map(|c| format!(" Folder '{c}' (FILESTREAM or memory-optimized data) was not imported.")).collect();
    // sent as an informational message: what was not imported must reach the person attaching
    out.push_info(format!(
        "Database '{}' attached: {} table(s), {} row(s), {} index(es), {} constraint(s), {} module(s) imported.{}{}",
        name,
        summary.tables,
        summary.rows,
        summary.indexes,
        summary.constraints,
        summary.modules,
        NOT_IMPORTED,
        skipped
    ));
    summary.push_notes(out);
    out.push_info("O ATTACH de .mdf não importa filas, serviços nem conversas do Service Broker.".into());
    Ok(())
}

/// Name of the database a Microsoft backup is restored to, and the one that is there now, when it may be replaced.
pub(crate) fn restore_ms_target(engine: &Engine, ms: &MsBackup, opts: &cassql_backup::RestoreOptions)
    -> CasResult<(String, Option<cassql_catalog::DatabaseMeta>)>
{
    let set = ms.set(opts.file_number)?;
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
        let waiting = opts.replace && crate::ms_pending(engine, &db.name)?.is_some();
        if !waiting && (db.state != DatabaseState::Online || cassql_backup::is_standby(&engine.data_dir, &db.name)) {
            return Err(sql_err(
                3101,
                format!("Database '{}' has a restore in progress. Finish it (RESTORE DATABASE ... WITH RECOVERY), restore a full backup WITH REPLACE, or drop the database first.", db.name),
            ));
        }
        if !opts.replace {
            return Err(sql_err(
                3159,
                format!("Database '{}' already exists. Specify WITH REPLACE to overwrite it.", db.name),
            ));
        }
    }
    Ok((name, existing))
}

/// `RESTORE DATABASE` from a backup written by Microsoft SQL Server, not encrypted: full, or full and
/// differential already put together. `allow_fuzzy` = `WITH CONTINUE_AFTER_ERROR`.
pub(crate) fn exec_restore_ms(
    engine: &Engine,
    session: &SessionState,
    ms: &MsBackup,
    opts: &cassql_backup::RestoreOptions,
    base: Option<&cassql_backup::msbak::PendingBase>,
    allow_fuzzy: bool,
    out: &mut ExecResult,
) -> CasResult<()> {
    let (file_number, replace) = (opts.file_number, opts.replace);
    let set = ms.set(file_number)?;
    let (name, existing) = restore_ms_target(engine, ms, opts)?;
    let (mut reader, log_warning) = ms.reader_with_warning(file_number, allow_fuzzy)?;
    tracing::info!(db = %name, source_db = %set.db_name, version = set.db_version, tables = reader.tables().len(), "restore: opened Microsoft backup");

    // An existing database is replaced only after the new one is complete: a restore that fails
    // half way must not destroy it. The unique name keeps the storage keys of the two apart.
    let work = match &existing {
        Some(_) => format!("{}_restore_{}", name, cassql_core::det::uuid_v4().simple()),
        None => name.clone(),
    };
    let level = cassql_catalog::CatalogManager::validate_compatibility_level(i64::from(set.compat_level)).ok();
    let mut summary = import_new_database(engine, session, &mut reader, &work, level, existing.as_ref().map(|old| (old.database_id, name.as_str())))?;
    if level.is_none() {
        summary.notes.push(format!("database {name} imported at the default compatibility level (source level {} is not supported)", set.compat_level));
    }
    for (id, group) in &set.filegroups {
        if !group.eq_ignore_ascii_case("PRIMARY") && set.files.iter().any(|f| f.file_type == cassql_backup::msbak::FILE_DATA && f.filegroup_id == *id) {
            summary.notes.push(format!("filegroup {group} not preserved (tables and indexes use PRIMARY in this engine)"));
        }
    }
    {
        let mut cat = engine.catalog.lock().unwrap();
        cassql_catalog::restore_broker(&mut cat, &work, opts.broker.unwrap_or_default())?;
    }
    if let Some(old) = existing {
        // o dono continua o mesmo, como no RESTORE de um backup do casSQL
        let owned = engine.auth.set_database_owner(&work, &engine.auth.database_owner(&old.name));
        let mut cat = engine.catalog.lock().unwrap();
        let work_id = cat.get_database(&work).map(|db| db.database_id);
        let in_use = || sql_err(3101, format!("Exclusive access could not be obtained because the database '{}' is in use.", old.name));
        // A importação roda sem trava: outra sessão pode ter recriado o banco ou trocado o completo que ele espera.
        let same = cat.get_database(&old.name) == Some(&old) && (old.state != DatabaseState::Restoring
            || cassql_backup::msbak::PendingBase::load(&engine.data_dir, old.database_id)
                .is_ok_and(|now| format!("{:?}", now.as_ref()) == format!("{base:?}")));
        let free = if !same || crate::database_feature_ddl_in_progress(engine, &old.name) || crate::has_open_ddl(engine, &old.name)
            || crate::ledger::has_open_changes(&cat, &engine.txn.lock().unwrap(), &old.name) {
            Err(in_use())
        } else { Ok(()) };
        if let Err(e) = owned.and(free).and_then(|()| crate::settle_aborts(engine, &mut cat)).and_then(|()| cat.drop_database(&old.name)) {
            if cat.drop_database(&work).is_ok() {
                if let Some(id) = work_id {
                    engine.query_store.after_drop(id);
                    let _ = std::fs::remove_file(import_mark(engine, id));
                }
            }
            return Err(e);
        }
        // the old database is gone: never throw away the restored one, even if it keeps the work name
        finish_replace(engine, &mut cat, &work, &name, old.database_id).map_err(|e| {
            sql_err(3013, format!("The backup was restored as database '{work}', but renaming it to '{name}' failed: {e}"))
        })?;
        // never rewritten: cut in the middle, it would be empty and the opening would remove the only database left
        if let Some(id) = work_id { let _ = std::fs::remove_file(import_mark(engine, id)); }
    }
    let _ = cassql_backup::history::append_restore(
        &engine.data_dir,
        cassql_backup::history::RestoreRecord {
            restore_history_id: 0,
            restore_date: cassql_core::det::now_utc().to_rfc3339(),
            destination_database_name: name.clone(),
            user_name: session.login_name.clone(),
            backup_set_uuid: set.guid.clone(),
            // `SCIN` flag 2048: the set is a differential
            restore_type: if set.flags & 2048 != 0 { "I" } else { "D" }.to_string(),
            replace,
            recovery: true,
            stop_at: None,
            files: Vec::new(),
        },
    );
    let fuzzy_note = log_warning.map_or_else(String::new, |reason| {
        format!(" The transaction log was not applied. {reason} The pages were imported as they are: committed changes may be missing and rows of unfinished transactions may be present.")
    });
    // ponytail: memory-optimized tables live in the container, not in data pages, and no sample
    // table could be made (LocalDB has no In-Memory OLTP compiler); read the container to import them.
    let mem_note = if set.files.iter().any(|f| f.file_type == cassql_backup::msbak::FILE_MEMORY_OPTIMIZED) {
        " The backup has a memory-optimized filegroup: memory-optimized tables are not imported."
    } else {
        ""
    };
    out.push_info(format!(
        "RESTORE DATABASE successfully processed database '{}' from a Microsoft SQL Server backup ('{}', FILE = {}): {} table(s), {} row(s), {} index(es), {} constraint(s), {} module(s).{}{}{}",
        name,
        set.db_name,
        file_number.max(1),
        summary.tables,
        summary.rows,
        summary.indexes,
        summary.constraints,
        summary.modules,
        fuzzy_note,
        mem_note,
        NOT_IMPORTED
    ));
    summary.push_notes(out);
    Ok(())
}

/// Start of the name of the file that marks, by its id, a database being imported: empty until the import is complete. The one
/// of `WITH REPLACE` then says, until the swap is over, which database it replaces, as JSON: id of the old one, work name and final name.
const IMPORT_MARK: &str = "ms_import_";
const COMPLETE: &str = "complete";

fn import_mark(engine: &Engine, id: i32) -> std::path::PathBuf {
    engine.data_dir.join(format!("{IMPORT_MARK}{id}"))
}

/// Marks database `id`, just created: a crash before `close_mark` removes it at the next opening.
pub(crate) fn open_mark(engine: &Engine, id: i32) -> CasResult<std::path::PathBuf> {
    let mark = import_mark(engine, id);
    std::fs::File::create(&mark).and_then(|file| file.sync_all())?;
    Ok(mark)
}

fn write_mark(mark: &Path, text: &str) -> CasResult<()> {
    let mut file = std::fs::File::create(mark)?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    Ok(file.sync_all()?)
}

/// A power cut may bring a removed file back: what says that nothing is left to do is the content, already on disk. Only for a
/// database that may still be thrown away: a crash in here leaves the mark empty.
pub(crate) fn close_mark(mark: &Path) -> CasResult<()> {
    write_mark(mark, COMPLETE)?;
    let _ = std::fs::remove_file(mark);
    Ok(())
}

/// Gives the restored database the name and the place of the old one, already dropped. The opening repeats it after a crash.
fn finish_replace(engine: &Engine, cat: &mut cassql_catalog::CatalogManager, work: &str, name: &str, old_id: i32) -> CasResult<()> {
    engine.query_store.after_drop(old_id);
    crate::ledger::after_drop(engine, old_id);
    let created = cat.rename_database(work, name)?.created_at_ms;
    let _ = engine.auth.drop_database_security(name);
    let _ = engine.auth.rename_database_security(work, name, created);
    let mut adm = engine.admin.lock().unwrap();
    let mut acc = adm.db_access(name);
    if acc.read_only {
        acc.read_only = false;
        adm.set_db_access(name, acc);
    }
    Ok(())
}

/// Throws away what a crash left of an import: the database is in the catalog, ONLINE, with only part of the data, or complete
/// but with the one it replaces still there. With that one already gone, it takes its place. It also forgets the full backup of
/// a database that is no longer waiting for its differential.
pub(crate) fn discard_unfinished_imports(engine: &Engine) -> CasResult<()> {
    for entry in std::fs::read_dir(&engine.data_dir)?.collect::<std::io::Result<Vec<_>>>()? {
        let Some(id) = entry.file_name().to_str().and_then(|n| n.strip_prefix(IMPORT_MARK)?.parse::<i32>().ok()) else { continue };
        let text = String::from_utf8_lossy(&std::fs::read(entry.path())?).into_owned();
        let swap = serde_json::from_str::<(i32, String, String)>(&text).ok();
        let mut cat = engine.catalog.lock().unwrap();
        let databases = cat.list_databases();
        if let Some(db) = databases.iter().find(|db| db.database_id == id) {
            let waiting = swap.as_ref().is_some_and(|(old, ..)| databases.iter().any(|db| db.database_id == *old));
            if waiting || swap.is_none() && text != COMPLETE {
                tracing::warn!(db = %db.name, "import: the server stopped before the end; the database was removed");
                cat.drop_database(&db.name)?;
                engine.query_store.after_drop(id);
                engine.auth.drop_database_security(&db.name)?;
                cassql_backup::msbak::PendingBase::forget(&engine.data_dir, id);
            } else if let Some((old, work, name)) = &swap {
                // neither name: the person gave it another one after an error in the swap
                if db.name == *work && !cat.database_exists(name) {
                    tracing::warn!(db = %name, "import: the server stopped during RESTORE WITH REPLACE; the restored database took the name");
                    finish_replace(engine, &mut cat, work, name, *old)?;
                } else if db.name.eq_ignore_ascii_case(name) {
                    engine.auth.rename_database_security(work, name, db.created_at_ms)?;
                }
                cassql_backup::msbak::PendingBase::forget(&engine.data_dir, *old);
            }
        }
        std::fs::remove_file(entry.path())?;
    }
    for db in engine.catalog.lock().unwrap().list_databases() {
        if db.state != DatabaseState::Restoring { cassql_backup::msbak::PendingBase::forget(&engine.data_dir, db.database_id); }
    }
    Ok(())
}

/// Creates database `name` owned by the session login and fills it from `reader`; on failure
/// nothing of it is left behind, and after a crash `discard_unfinished_imports` removes it. `replaces`: id and name of the
/// database whose place it will take; the mark then stays, for the caller to close after the swap.
fn import_new_database(
    engine: &Engine,
    session: &SessionState,
    reader: &mut MdfReader,
    name: &str,
    level: Option<u8>,
    replaces: Option<(i32, &str)>,
) -> CasResult<Summary> {
    let mark = {
        let mut cat = engine.catalog.lock().unwrap();
        crate::sec::check_new_name(engine, &cat, name)?;
        let id = cat.create_database_with_options(name, reader.collation().ok().as_deref(), None, level)?.database_id;
        // ponytail: a crash right here leaves an empty database; the id, which is never used again, is only known now
        open_mark(engine, id).inspect_err(|_| { let _ = cat.drop_database(name); })?
    };
    let summary = crate::claim_database_name(engine, session, name)
        .and_then(|()| crate::sec::in_module(engine, &mut session.clone(), name, RUN_AS_DBO, |s| import(engine, reader, name, s)))
        .and_then(|summary| {
            match replaces {
                Some((old, final_name)) => write_mark(&mark, &serde_json::to_string(&(old, name, final_name))?)?,
                None => close_mark(&mark)?,
            }
            Ok(summary)
        })
        .inspect_err(|_| {
            if engine.catalog.lock().unwrap().drop_database(name).is_ok() { let _ = std::fs::remove_file(&mark); }
            let _ = engine.auth.drop_database_security(name);
        })?;
    engine.query_store.after_create(&engine.catalog.lock().unwrap(), name);
    Ok(summary)
}

/// Header that makes `in_module` switch to `dbo` of the new database, who is nobody in the other ones.
const RUN_AS_DBO: &str = "CREATE PROCEDURE import WITH EXECUTE AS OWNER AS";

const NOT_IMPORTED: &str = " Modules are the views, procedures, functions, triggers and synonyms: their syntax was checked, but only the functions that computed columns, defaults and checks call were run. \
    Users, roles, permissions and extended properties are not imported. Database isolation and recovery settings use the defaults of this engine.";

struct Summary {
    tables: usize,
    rows: u64,
    indexes: usize,
    constraints: usize,
    /// Views, procedures, functions, triggers and synonyms.
    modules: usize,
    /// Everything that was not imported exactly as it is in the source.
    notes: Vec<String>,
}

impl Summary {
    /// Every note reaches the client, one per line, in as many messages as it takes.
    fn push_notes(&self, out: &mut ExecResult) {
        note_messages(&self.notes).into_iter().for_each(|m| out.push_info(m));
    }
}

fn note_messages(notes: &[String]) -> Vec<String> {
    let mut messages: Vec<String> = Vec::new();
    let mut units = MESSAGE_UNITS;
    for note in notes {
        let size = note.encode_utf16().count() + 2;
        if units + size > MESSAGE_UNITS {
            messages.push(String::new());
            units = 0;
        }
        for c in note.chars().chain(".\n".chars()) {
            if units + c.len_utf16() > MESSAGE_UNITS {
                messages.push(String::new());
                units = 0;
            }
            units += c.len_utf16();
            messages.last_mut().unwrap().push(c);
        }
    }
    messages.iter_mut().for_each(|m| m.truncate(m.trim_end().len()));
    messages.retain(|m| !m.is_empty());
    messages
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
    meta: TableMeta,
    /// Source column of each imported one; `None` when all of them came.
    kept: Option<Vec<usize>>,
    /// Computed columns: (position, expression, rows where it failed, first error).
    computed: Vec<(usize, String, u64, String)>,
    context: RowContext<'static>,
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

/// Error text for a note, on one line.
fn reason(e: &CasError) -> String {
    let text = match e {
        CasError::Sql { number, message } => format!("error {number}: {message}"),
        other => other.to_string(),
    };
    text.trim_end_matches('.').replace(['\r', '\n'], " ")
}

/// An error of the object being imported becomes a note; cancellation, KILL and a failing disk stop the import.
fn refused(e: CasError) -> CasResult<String> {
    if crate::is_wait_error(&e) || matches!(e, CasError::Io(_) | CasError::Storage(_)) { Err(e) } else { Ok(reason(&e)) }
}

/// Runs `f` on every stored row of the table, page by page: the catalog is free while `f` runs.
fn for_rows(
    engine: &Engine, session: &mut SessionState, key: &str,
    mut f: impl FnMut(&mut SessionState, cassql_storage::RowId, Vec<SqlValue>) -> CasResult<()>,
) -> CasResult<()> {
    let pages = engine.catalog.lock().unwrap().storage_ref().table_pages(key)?;
    for page in pages {
        crate::ensure_not_interrupted(engine, session)?;
        let rows = engine.catalog.lock().unwrap().storage_ref().scan_table_page(key, page)?;
        for (rid, raw) in rows {
            f(session, rid, serde_json::from_slice(&raw)?)?;
        }
    }
    Ok(())
}

fn ensure_schema(cat: &mut cassql_catalog::CatalogManager, db: &str, schema: &str) -> CasResult<()> {
    if !cat.schema_exists(db, schema) {
        cat.create_schema_in_db(db, schema)?;
    }
    Ok(())
}

/// Alias types and sequences: columns, defaults and computed columns depend on them.
/// The sequences start unused; `set_sequence` gives them their value once nothing else can consume one.
fn import_types(engine: &Engine, db: &str, schema: &MsSchema, notes: &mut Vec<String>) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    for name in &schema.schemas {
        if let Err(e) = ensure_schema(&mut cat, db, name) {
            notes.push(format!("schema {name} not imported ({})", refused(e)?));
        }
    }
    for a in &schema.aliases {
        ensure_schema(&mut cat, db, &a.schema)?;
        let made = cat.create_user_type_in_db(db, UserTypeMeta {
            object_id: 0, table_object_id: 0, database: String::new(), schema: a.schema.clone(), name: a.name.clone(),
            base_type: a.base_type.clone(), not_null: a.not_null, is_table_type: false, columns: Vec::new(), constraints: Vec::new(),
            created_at_ms: 0, clr: None,
        });
        if let Err(e) = made {
            notes.push(format!("type {}.{} not imported ({})", a.schema, a.name, refused(e)?));
        }
    }
    for s in &schema.sequences {
        ensure_schema(&mut cat, db, &s.schema)?;
        let made = cat.create_sequence_in_db(db, SequenceMeta {
            object_id: 0, database: String::new(), schema: s.schema.clone(), name: s.name.clone(), data_type: s.data_type.clone(),
            start_value: s.start, increment: s.increment, min_value: s.min, max_value: s.max, current_value: s.start,
            is_cycling: s.is_cycling, has_generated: false, created_at_ms: 0, modified_at_ms: 0,
        });
        if let Err(e) = made {
            notes.push(format!("sequence {}.{} not imported ({})", s.schema, s.name, refused(e)?));
        }
    }
    Ok(())
}

/// Restarts at the source's current value and, when the source had handed it out, hands it out here too.
fn set_sequence(engine: &Engine, db: &str, s: &MsSequence) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    if cat.get_sequence_in_db(db, &s.schema, &s.name).is_some() {
        cat.alter_sequence_in_db(db, &s.schema, &s.name, Some(Some(s.current)), None, None, None, None)?;
        if s.used {
            cat.next_sequence_value_in_db(db, &s.schema, &s.name)?;
        }
    }
    Ok(())
}

fn row_context(meta: &TableMeta) -> RowContext<'static> {
    RowContext { columns: crate::update_clr_bindings(meta, &meta.name), values: vec![SqlValue::Null; meta.columns.len()], outer: None }
}

/// What the engine does differently from the source on a column (or database) of this collation.
fn collation_effect(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    let has = |part: &str| upper.split('_').any(|p| p == part);
    if has("CS") && has("AI") {
        Some("the name is kept, but comparison, sorting, PRIMARY KEY and UNIQUE ignore case, and everything tells accents apart, unique indexes included")
    } else if has("CS") || has("BIN") || has("BIN2") {
        Some("the name is kept and indexes follow it, but comparison without an index, sorting, PRIMARY KEY and UNIQUE ignore case")
    } else if has("AI") {
        Some("the name is kept and unique indexes follow it, but comparison, sorting, PRIMARY KEY and UNIQUE tell accents apart")
    } else if upper.starts_with("LATIN1_GENERAL_") || Collation::from_name(name).is_some() {
        None
    } else {
        Some("the name is kept, but comparison and sorting follow the Latin1 rules, not the ones of its language")
    }
}

/// One note per collation the engine does not fully honour, naming every column that has it.
fn collation_notes(database: &Result<String, u32>, tables: &[MdfTableInfo]) -> Vec<String> {
    let mut notes = Vec::new();
    match database {
        Ok(name) => notes.extend(collation_effect(name).map(|e| format!("collation {name} of the database: {e}"))),
        Err(id) => notes.push(format!(
            "database imported with the collation {} (its collation id {id:#x} is not known): comparison and sorting may change",
            cassql_catalog::DEFAULT_COLLATION
        )),
    }
    let mut columns: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for t in tables {
        for c in &t.columns {
            if let Some(name) = c.collation.as_deref().filter(|n| collation_effect(n).is_some()) {
                columns.entry(name).or_default().push(format!("{}.{}.{}", t.schema, t.name, c.name));
            }
        }
    }
    notes.extend(columns.into_iter().map(|(name, list)| {
        format!("collation {name} of {} column(s): {}. Columns: {}", list.len(), collation_effect(name).unwrap_or_default(), list.join(", "))
    }));
    notes
}

/// A computed column, DEFAULT or CHECK is one expression without subqueries, as in the source: the engine would run the
/// subquery of a tampered file without checking who may read the table, and it may be in another database.
fn only_expression(sql: &str) -> CasResult<()> {
    let subquery = tokenize_spanned(sql)?.iter().any(|t| matches!(t.token, Token::Select | Token::Semicolon | Token::Go));
    if subquery || parse_sql(&format!("SELECT {}", crate::eval::preprocess_sql(sql)))?.len() != 1 {
        return Err(sql_err(1046, "Subqueries are not allowed in this context. Only scalar expressions are allowed.".into()));
    }
    Ok(())
}

/// Every column of the table, the computed ones still as plain columns.
fn plain_columns(t: &MdfTableInfo, aliases: &HashSet<(String, String)>) -> Vec<ColumnMeta> {
    t.columns.iter().map(|c| {
        let mut m = ColumnMeta::new(c.name.clone(), c.type_name.clone(), c.nullable, false);
        if let Some(id) = c.identity {
            m = m.with_identity(id.seed, id.increment);
            m.identity_current = id.last;
            m.identity_has_generated = id.generated;
        }
        m.collation = c.collation.clone().unwrap_or_default();
        if matches!(c.xtype, 34 | 35 | 99) && c.max_length > 0 {
            m.max_length = c.max_length;
        }
        m.user_type = match &c.alias {
            Some((schema, name)) if schema == "sys" && name == "sysname" => Some("sys.sysname".into()),
            Some(a) if aliases.contains(a) => Some(a.1.clone()),
            _ => None,
        };
        m
    }).collect()
}

/// Final columns of the table and the source position of each. A computed column the engine cannot evaluate (say,
/// it calls a function that was not imported) would make every INSERT fail, so it is not kept as computed.
fn computed_columns(engine: &Engine, session: &mut SessionState, db: &str, t: &MdfTableInfo, mut columns: Vec<ColumnMeta>, notes: &mut Vec<String>)
    -> CasResult<(Vec<ColumnMeta>, Vec<usize>)>
{
    let probe = crate::build_temp_table_meta(&t.name, &[], &[], db);
    let context = row_context(&TableMeta { columns: columns.clone(), ..probe });
    let mut kept = Vec::with_capacity(columns.len());
    for (i, c) in t.columns.iter().enumerate() {
        let Some(sql) = &c.computed else {
            kept.push(i);
            continue;
        };
        let persisted = c.offset != 0;
        match only_expression(sql).and_then(|()| crate::eval_sql_scalar_expr(engine, session, sql, &context)) {
            Ok(_) => {
                columns[i].computed_expr = Some(sql.clone());
                columns[i].is_persisted = persisted;
                kept.push(i);
            }
            Err(e) => {
                let why = refused(e)?;
                let how = if persisted { "imported as a plain column with its stored values" } else { "not imported" };
                notes.push(format!("column {}.{}.{} {how} (computed as {sql}: {why})", t.schema, t.name, c.name));
                if persisted {
                    kept.push(i);
                }
            }
        }
    }
    Ok((kept.iter().map(|&i| columns[i].clone()).collect(), kept))
}

/// Whether every stored row passes the CHECK or FOREIGN KEY; `Some(reason)` when one does not.
fn rows_refuse(engine: &Engine, session: &mut SessionState, meta: &TableMeta, constraint: &ConstraintMeta) -> CasResult<Option<String>> {
    // PERF: a CHECK is read and the columns are bound once, not for every row
    let check = match &constraint.kind {
        ConstraintKind::Check { expr_sql } => match crate::parse_scalar_cached(engine, expr_sql) {
            Ok(expr) => expr,
            Err(e) => return refused(e).map(Some),
        },
        _ => None,
    };
    let mut context = row_context(meta);
    let checked = for_rows(engine, session, &meta.storage_key, |s, _, row| match &check {
        Some(expr) => {
            context.values = row;
            crate::check_row_expr(engine, s, meta, constraint, expr, &context)
        }
        None => crate::check_row_constraint(engine, s, meta, &row, constraint, None),
    });
    match checked {
        Ok(()) => Ok(None),
        Err(CasError::Sql { number: 547, .. }) => Ok(Some("existing rows conflict with it".into())),
        Err(e) => refused(e).map(Some),
    }
}

fn missing_column<'a>(meta: &TableMeta, mut names: impl Iterator<Item = &'a String>) -> Option<String> {
    names.find(|n| !meta.columns.iter().any(|c| c.name.eq_ignore_ascii_case(n))).map(|n| format!("column {n} was not imported"))
}

/// Adds the keys, indexes, defaults and checks of one table, whose rows are already stored. The B-Trees are
/// created empty, without saving the index file: `fill_indexes` runs after the last one, then the checkpoint.
fn import_table_objects(
    engine: &Engine, session: &mut SessionState, t: &MdfTableInfo, meta: &TableMeta, schema: &MsSchema, lost: &HashSet<String>,
    summary: &mut Summary,
) -> CasResult<()> {
    let label = |name: &str| format!("{}.{}.{name}", t.schema, t.name);
    let mut constraints = Vec::new();
    for d in schema.defaults.iter().filter(|d| d.table_id == t.object_id) {
        // evaluating it is what proves that INSERT will be able to
        let why = match missing_column(meta, std::iter::once(&d.column)) {
            Some(why) => Some(why),
            None => only_expression(&d.definition)
                .and_then(|()| crate::eval_sql_scalar_expr(engine, session, &d.definition, &RowContext::empty())).err().map(refused).transpose()?,
        };
        if let Some(why) = why {
            summary.notes.push(format!("default {} on column {} not imported ({why}); definition: {}", label(&d.name), d.column, d.definition));
            continue;
        }
        let mut c = ConstraintMeta::default_constraint(&d.name, &t.schema, &t.name, &d.column, &d.definition);
        c.is_system_named = d.is_system_named;
        constraints.push(c);
    }
    let empty = row_context(meta);
    for k in schema.checks.iter().filter(|k| k.table_id == t.object_id) {
        let mut c = ConstraintMeta::check(&k.name, &t.schema, &t.name, &k.definition);
        (c.is_disabled, c.is_not_trusted, c.is_system_named) = (k.is_disabled, k.is_not_trusted, k.is_system_named);
        let why = match only_expression(&k.definition).and_then(|()| crate::check_row_constraint(engine, session, meta, &empty.values, &c, None)) {
            // a row of NULLs may fail the check; only the rows of the table count
            Ok(()) | Err(CasError::Sql { number: 547, .. }) if k.is_disabled || k.is_not_trusted => None,
            Ok(()) | Err(CasError::Sql { number: 547, .. }) => rows_refuse(engine, session, meta, &c)?,
            Err(e) => Some(refused(e)?),
        };
        match why {
            Some(why) => summary.notes.push(format!("constraint {} not imported ({why}); definition: {}", label(&k.name), k.definition)),
            None => constraints.push(c),
        }
    }

    let mut cat = engine.catalog.lock().unwrap();
    let mut indexes = Vec::new();
    for i in schema.indexes.iter().filter(|i| i.table_id == t.object_id) {
        let index = IndexCatalogMeta {
            index_id: 0, database: meta.database.clone(), name: i.name.clone(), schema: t.schema.clone(), table: t.name.clone(),
            is_unique: i.is_unique, is_clustered: i.is_clustered, is_primary_key: i.is_primary_key, is_unique_constraint: i.is_unique_constraint,
            columns: i.keys.iter().map(|(name, desc)| IndexColumnMeta { name: name.clone(), is_descending: *desc }).collect(),
            include_columns: i.include.clone(), filter_expr: i.filter.clone(), is_disabled: i.is_disabled,
        };
        let keys = || i.keys.iter().map(|k| &k.0);
        let mut why = missing_column(meta, keys().chain(&i.include));
        if why.is_none() {
            why = keys().find(|k| i.is_unique && lost.contains(*k)).map(|k| format!("values of column {k} could not be read"));
        }
        if why.is_none() {
            why = crate::index_filter(meta, &index).err().map(refused).transpose()?;
        }
        if why.is_none() && !i.is_disabled {
            why = crate::check_index_keys(engine, session, &cat, meta, std::iter::once(index.clone())).err().map(refused).transpose()?;
            let collation = keys().find_map(|k| meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(k) && collation_effect(&c.collation).is_some()));
            if let (Some(why), Some(c)) = (&mut why, collation) {
                why.push_str(&format!("; column {} has collation {}, which this engine does not apply to a key", c.name, c.collation));
            }
        }
        match why {
            Some(why) => summary.notes.push(format!("index {} not imported ({why})", label(&i.name))),
            None => indexes.push((index, i.is_system_named)),
        }
    }

    let (mut done, made, notes) = cat.plan_table_change(meta, |cat| {
        let (mut made, mut notes) = (Vec::new(), Vec::new());
        for (index, system_named) in &indexes {
            let columns = || index.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
            let added = if index.is_primary_key || index.is_unique_constraint {
                let new = if index.is_primary_key { ConstraintMeta::primary_key } else { ConstraintMeta::unique };
                let mut c = new(index.name.clone(), t.schema.clone(), t.name.clone(), columns(), index.is_clustered);
                c.is_system_named = *system_named;
                cat.add_constraint_in_db(&meta.database, &t.schema, &t.name, c).map(|c| c.name)
            } else {
                cat.create_index_in_db(&meta.database, index.clone()).map(|i| i.name)
            };
            made.extend(added.as_ref().ok().map(|name| (name.clone(), index)));
            keep_name(added, &label(&index.name), &index.name, &mut notes)?;
        }
        for c in constraints {
            let name = c.name.clone();
            let added = cat.add_constraint_in_db(&meta.database, &t.schema, &t.name, c).map(|c| c.name);
            keep_name(added, &label(&name), &name, &mut notes)?;
        }
        Ok((cat.get_table_in_db(&meta.database, &t.schema, &t.name).cloned().unwrap_or_else(|| meta.clone()), made, notes))
    })?;
    summary.notes.extend(notes);
    // `add_constraint_in_db` only makes ascending, enabled keys
    for (name, index) in made {
        if let Some(new) = done.indexes.iter_mut().find(|i| i.name == name) {
            new.columns.clone_from(&index.columns);
        }
        if index.is_disabled {
            crate::set_index_state(&mut done, Some(&name), true);
        }
    }
    summary.indexes += done.indexes.len();
    summary.constraints += done.constraints.len();
    for index in done.indexes.iter().filter_map(|i| done.storage_index(i)) {
        cat.storage().create_index_for_import(index)?;
    }
    cat.replace_table(done)
}

/// Notes an object the catalog refused, or one it had to rename.
fn keep_name(added: CasResult<String>, label: &str, name: &str, notes: &mut Vec<String>) -> CasResult<()> {
    match added {
        Ok(made) if made == name => {}
        Ok(made) => notes.push(format!("{label} imported with the name {made}")),
        Err(e) => notes.push(format!("{label} not imported ({})", refused(e)?)),
    }
    Ok(())
}

/// The unique keys were checked before the index existed, so the rows enter without a second check.
fn fill_indexes(engine: &Engine, session: &mut SessionState, key: &str) -> CasResult<()> {
    if engine.catalog.lock().unwrap().storage_ref().list_table_indexes(key).is_empty() {
        return Ok(());
    }
    for_rows(engine, session, key, |_, rid, row| engine.catalog.lock().unwrap().storage().restore_index_row(key, &row, rid))
}

fn import_foreign_keys(engine: &Engine, session: &mut SessionState, db: &str, t: &MdfTableInfo, schema: &MsSchema, summary: &mut Summary)
    -> CasResult<()>
{
    let Some(meta) = engine.catalog.lock().unwrap().get_table_in_db(db, &t.schema, &t.name).cloned() else { return Ok(()) };
    let action = |code| match code {
        1 => ReferentialAction::Cascade,
        2 => ReferentialAction::SetNull,
        3 => ReferentialAction::SetDefault,
        _ => ReferentialAction::NoAction,
    };
    let mut accepted = Vec::new();
    for f in schema.foreign_keys.iter().filter(|f| f.table_id == t.object_id) {
        let mut c = ConstraintMeta::foreign_key(&f.name, &t.schema, &t.name, f.columns.clone(), &f.ref_schema, &f.ref_table,
            f.ref_columns.clone(), action(f.on_delete), action(f.on_update));
        (c.is_disabled, c.is_not_trusted, c.is_system_named) = (f.is_disabled, f.is_not_trusted, f.is_system_named);
        let parent = engine.catalog.lock().unwrap().get_table_in_db(db, &f.ref_schema, &f.ref_table).cloned();
        let mut why = match &parent {
            None => Some(format!("table {}.{} was not imported", f.ref_schema, f.ref_table)),
            Some(parent) => missing_column(&meta, f.columns.iter()).or_else(|| missing_column(parent, f.ref_columns.iter())),
        };
        if why.is_none() && !f.is_disabled && !f.is_not_trusted {
            why = rows_refuse(engine, session, &meta, &c)?;
        }
        match why {
            Some(why) => summary.notes.push(format!("constraint {}.{}.{} not imported ({why})", t.schema, t.name, f.name)),
            None => accepted.push(c),
        }
    }
    if accepted.is_empty() {
        return Ok(());
    }
    let mut cat = engine.catalog.lock().unwrap();
    let (done, notes) = cat.plan_table_change(&meta, |cat| {
        let mut notes = Vec::new();
        for c in accepted {
            let name = c.name.clone();
            let added = cat.add_constraint_in_db(db, &t.schema, &t.name, c).map(|c| c.name);
            keep_name(added, &format!("constraint {}.{}.{name}", t.schema, t.name), &name, &mut notes)?;
        }
        Ok((cat.get_table_in_db(db, &t.schema, &t.name).cloned().unwrap_or_else(|| meta.clone()), notes))
    })?;
    summary.notes.extend(notes);
    summary.constraints += done.constraints.iter().filter(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. })).count();
    cat.replace_table(done)
}

/// Whether a function only computes: what it writes goes to its own table variables and it calls no procedure. The source
/// refuses anything else, but the file may have been tampered with, and computed columns, defaults and checks call it here.
fn only_computes(body: &[Statement]) -> bool {
    let variable = |n: &ObjectName| n.parts.len() == 1 && n.name().starts_with('@');
    let own = |target: &ObjectName, from: &[TableWithJoins], output: &Option<OutputClause>| {
        let mut items = Vec::new();
        crate::from_items(from, &mut items);
        let aliased = || items.iter().find(|i| crate::exposed_name(i).is_some_and(|(n, _)| n.eq_ignore_ascii_case(target.name())))
            .is_some_and(|i| matches!(i, TableFactor::Table { name, .. } if variable(name)));
        output.as_ref().is_none_or(|o| o.into_table.as_ref().is_some_and(variable)) && (variable(target) || target.parts.len() == 1 && aliased())
    };
    body.iter().all(|s| match s {
        Statement::Block(body) => only_computes(body),
        Statement::If { then_branch, else_branch, .. } => {
            only_computes(std::slice::from_ref(then_branch)) && else_branch.as_ref().is_none_or(|b| only_computes(std::slice::from_ref(b)))
        }
        Statement::While { body, .. } => only_computes(std::slice::from_ref(body)),
        Statement::Insert { source: InsertSource::Exec(_), .. } => false,
        Statement::Insert { table, output, .. } => own(table, &[], output),
        Statement::Merge { target, output, .. } => own(target, &[], output),
        Statement::Update { target, from, output, .. } | Statement::Delete { target, from, output, .. } => own(target, from, output),
        Statement::Query(q) => crate::query::leftmost_select_into(&q.body).is_none(),
        Statement::Label(_) | Statement::Goto(_) | Statement::Declare { .. } | Statement::SetVariable { .. } | Statement::Break
        | Statement::Continue | Statement::Return(_) | Statement::DeclareCursor { .. } | Statement::OpenCursor { .. }
        | Statement::FetchCursor { .. } | Statement::CloseCursor { .. } | Statement::DeallocateCursor { .. } => true,
        _ => false,
    })
}

fn quoted(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// The one `CREATE` the text of `m` holds, renamed to what the catalog says (`sp_rename` does not touch the text), the
/// text its body comes from, and what the reader must know. `Err` = why the module cannot be imported.
fn module_statement(m: &MsModule, text: &str) -> Result<(Statement, String, Vec<String>), String> {
    let invalid = |e: CasError| reason(&e);
    let mut notes = Vec::new();
    let mut raw = match m.kind.as_str() {
        "SN" => format!("CREATE SYNONYM {}.{} FOR {text}", quoted(&m.schema), quoted(&m.name)),
        _ => text.to_string(),
    };
    let tokens = tokenize_spanned(&raw).map_err(invalid)?;
    if m.kind == "TR" {
        // the engine has no replication and does not know the words
        let words = tokens.windows(4).position(|w| {
            matches!((&w[0].token, &w[1].token, &w[2].token, &w[3].token), (Token::Not, Token::For, Token::Ident(r), Token::As) if r.eq_ignore_ascii_case("replication"))
        });
        if let Some(i) = words.filter(|_| m.not_for_replication) {
            let (start, end) = (tokens[i].span, tokens[i + 2].span);
            raw.replace_range(crate::byte_offset(&raw, start.offset)..crate::byte_offset(&raw, end.offset + end.len), "");
            notes.push("imported without NOT FOR REPLICATION".into());
        }
    }
    // ponytail: `preprocess_sql` cuts by characters as if they were bytes, so it only gets ASCII; give it everything once it does not
    let sql = if raw.is_ascii() { crate::eval::preprocess_sql(&raw) } else { raw.clone() };
    let mut statements = parse_sql(&sql).map_err(invalid)?.into_iter();
    let mut statement = statements.next().ok_or("its text is empty")?;
    // what follows `END` still belongs to a procedure or trigger, up to a GO
    if statements.next().is_some() && (!matches!(m.kind.as_str(), "P " | "TR") || tokens.iter().any(|t| matches!(t.token, Token::Go))) {
        return Err("its text has more than one statement".into());
    }
    let name = match (&mut statement, m.kind.as_str()) {
        (Statement::CreateSynonym { name, target }, "SN") => {
            match target.parts.len() {
                0..=2 => {}
                3 => notes.push(format!("refers to another database ({text})")),
                _ => return Err(format!("its target is on another server: {text}")),
            }
            name
        }
        (Statement::CreateView { or_alter, name, columns, .. }, "V ") => {
            *or_alter = false;
            let last = tokens.iter().rposition(|t| !matches!(t.token, Token::Eof | Token::Semicolon)).unwrap_or(0);
            let check = last > 2 && matches!((&tokens[last - 2].token, &tokens[last - 1].token, &tokens[last].token), (Token::With, Token::Check, Token::Option));
            let end = tokens[if check && !columns.is_empty() { last - 3 } else { last }].span;
            if check || !columns.is_empty() {
                raw.truncate(crate::byte_offset(&raw, end.offset + end.len));
            }
            if !columns.is_empty() {
                // the engine ignores the column names of the header
                let names: Vec<String> = columns.iter().map(|c| quoted(c)).collect();
                raw = format!("CREATE VIEW v AS SELECT * FROM (\n{}\n) AS {} ({})", crate::extract_body_after_as(Some(&raw)), quoted(&m.name), names.join(", "));
                notes.push("imported with the column names of its header around the query: it can be read, but not used to change data".into());
            }
            name
        }
        (Statement::CreateProcedure { or_alter, name, params, external: None, .. }, "P ") => {
            for p in params.iter().filter(|p| p.readonly) {
                notes.push(format!("parameter {}: its READONLY table type is not imported (table types are not supported by this reader)", p.name));
            }
            for p in params.iter() {
                if let cassql_sql_parser::DataType::Custom(ty) = &p.data_type {
                    if matches!(ty.name().to_ascii_lowercase().as_str(), "geometry" | "geography" | "hierarchyid") && ty.schema().is_none_or(|s| s.eq_ignore_ascii_case("sys")) {
                        notes.push(format!("parameter {}: {} is not supported (the engine does not preserve this CLR type in sys.parameters)", p.name, ty.name()));
                    }
                }
            }
            *or_alter = false;
            name
        }
        (Statement::CreateFunction { or_alter, name, external: None, body, .. }, "FN" | "IF" | "TF") => {
            if !only_computes(body) {
                return Err("it changes data or runs a procedure, which a function cannot do".into());
            }
            *or_alter = false;
            name
        }
        (Statement::CreateTrigger { or_alter, name, table, external: None, .. }, "TR") => {
            let (schema, parent) = m.parent.clone().ok_or("its table could not be read")?;
            *table = ObjectName::from_parts(vec![schema, parent]);
            *or_alter = false;
            name
        }
        _ => return Err("its text is not the CREATE of an object of this type".into()),
    };
    if !name.name().eq_ignore_ascii_case(&m.name) || name.schema().is_some_and(|s| !s.eq_ignore_ascii_case(&m.schema)) {
        notes.push(format!("imported with the name it has in the catalog; its text still says {}", name.full_name()));
    }
    *name = ObjectName::from_parts(vec![m.schema.clone(), m.name.clone()]);
    if !matches!(m.kind.as_str(), "SN") {
        if !m.quoted_identifier {
            notes.push("imported without its SET QUOTED_IDENTIFIER OFF: text between double quotes is read as a name here".into());
        }
        if !m.ansi_nulls {
            notes.push("imported without its SET ANSI_NULLS OFF: a comparison with NULL is never true here".into());
        }
    }
    Ok((statement, raw, notes))
}

/// Creates one module by the path of the ordinary `CREATE`, which stores its text and runs nothing of it.
fn import_module(engine: &Engine, session: &mut SessionState, db: &str, m: &MsModule, summary: &mut Summary) -> CasResult<()> {
    let kind = match m.kind.as_str() {
        "V " => "view",
        "SN" => "synonym",
        "TR" | "TA" => "trigger",
        "P " | "PC" | "X " | "RF" => "procedure",
        "AF" => "aggregate",
        _ => "function",
    };
    let dot = if m.schema.is_empty() { "" } else { "." };
    let label = format!("{kind} {}{dot}{}", m.schema, m.name);
    let made = m.text.as_ref().map_err(|why| why.to_string()).and_then(|text| Ok((text, module_statement(m, text)?)));
    let (text, (statement, raw, notes)) = match made {
        Ok(made) => made,
        Err(why) => {
            summary.notes.push(format!("{label} not imported ({why})"));
            return Ok(());
        }
    };
    ensure_schema(&mut engine.catalog.lock().unwrap(), db, &m.schema)?;
    if let Err(e) = crate::exec_statement(engine, session, &statement, Some(&raw), &mut ExecResult::default()) {
        summary.notes.push(format!("{label} not imported ({})", refused(e)?));
        return Ok(());
    }
    // the CREATE trims the text and may have received an adapted one
    let mut cat = engine.catalog.lock().unwrap();
    if let Some(mut p) = cat.get_procedure_in_db(db, &m.schema, &m.name).filter(|p| p.definition_sql != *text).cloned() {
        p.definition_sql.clone_from(text);
        cat.alter_procedure_in_db(db, p)?;
    } else if let Some(mut f) = cat.get_function_in_db(db, &m.schema, &m.name).filter(|f| f.definition_sql != *text).cloned() {
        f.definition_sql.clone_from(text);
        cat.alter_function_in_db(db, f)?;
    } else if let Some(mut t) = cat.get_trigger_in_db(db, &m.schema, &m.name).filter(|t| t.definition_sql != *text).cloned() {
        t.definition_sql.clone_from(text);
        cat.alter_trigger_in_db(db, t)?;
    } else if m.kind == "V " {
        cat.set_view_source(db, &m.schema, &m.name, text)?;
    }
    if m.kind == "TR" && m.is_disabled {
        cat.set_trigger_disabled(db, &m.schema, &m.name, true)?;
    }
    summary.modules += 1;
    summary.notes.extend(notes.into_iter().map(|n| format!("{label} {n}")));
    Ok(())
}

fn import(engine: &Engine, reader: &mut MdfReader, db: &str, session: &mut SessionState) -> CasResult<Summary> {
    let spid = session.session_id;
    let tables = reader.tables().to_vec();
    let schema = reader.schema().clone();
    let mut summary = Summary { tables: 0, rows: 0, indexes: 0, constraints: 0, modules: 0, notes: reader.notes().to_vec() };
    summary.notes.extend(collation_notes(&reader.collation(), &tables));

    import_types(engine, db, &schema, &mut summary.notes)?;
    let aliases = engine.catalog.lock().unwrap().list_user_types_in_db(db).into_iter().map(|t| (t.schema, t.name)).collect();
    let mut metas = Vec::with_capacity(tables.len());
    for t in &tables {
        check_canceled(spid)?;
        let mut cat = engine.catalog.lock().unwrap();
        ensure_schema(&mut cat, db, &t.schema)?;
        metas.push(cat.create_table_in_db(db, &t.schema, &t.name, plain_columns(t, &aliases)));
    }
    // Computed columns, defaults and checks call functions, which read tables, views and synonyms: all of them exist before
    // the first is evaluated. Triggers come last of all, when nothing else will write.
    // ponytail: each module saves the whole catalog, as its CREATE does; save once if databases with thousands of them take too long
    let (first, mut last): (Vec<&MsModule>, Vec<&MsModule>) = schema.modules.iter().partition(|m| !matches!(m.kind.as_str(), "P " | "TR"));
    last.sort_by_key(|m| (m.kind == "TR", m.order));
    for m in first {
        check_canceled(spid)?;
        import_module(engine, session, db, m, &mut summary)?;
    }

    let mut sinks: Vec<Option<Sink>> = Vec::with_capacity(tables.len());
    for (t, mut meta) in tables.iter().zip(metas) {
        check_canceled(spid)?;
        let mut kept: Vec<usize> = (0..t.columns.len()).collect();
        if let (Ok(plain), true) = (&meta, t.columns.iter().any(|c| c.computed.is_some())) {
            let columns;
            (columns, kept) = computed_columns(engine, session, db, t, plain.columns.clone(), &mut summary.notes)?;
            let mut cat = engine.catalog.lock().unwrap();
            cat.drop_table_in_db(db, &t.schema, &t.name)?;
            meta = cat.create_table_in_db(db, &t.schema, &t.name, columns);
        }
        match meta {
            Ok(meta) => {
                sinks.push(Some(Sink {
                    storage_key: meta.storage_key.clone(),
                    kept: (kept.len() < t.columns.len()).then_some(kept),
                    computed: meta.columns.iter().enumerate().filter(|(_, c)| !c.is_persisted)
                        .filter_map(|(i, c)| Some((i, c.computed_expr.clone()?, 0, String::new()))).collect(),
                    context: row_context(&meta),
                    meta,
                    table: t.name.clone(),
                    rows: Vec::with_capacity(BATCH_ROWS),
                    bytes: 0,
                    total: 0,
                    logged: 0,
                }));
            }
            Err(e) => {
                summary.notes.push(format!("table {}.{} not imported ({})", t.schema, t.name, e));
                sinks.push(None);
            }
        }
    }

    let started = std::time::Instant::now();
    let mut pending = 0u64;
    let report = reader.scan_all(&mut |idx, mut row| {
        let Some(sink) = sinks.get_mut(idx).and_then(|s| s.as_mut()) else {
            return Ok(());
        };
        if let Some(kept) = &sink.kept {
            row = kept.iter().map(|&i| std::mem::replace(&mut row[i], SqlValue::Null)).collect();
        }
        if !sink.computed.is_empty() {
            sink.context.values = row;
            for (i, sql, failed, error) in &mut sink.computed {
                let value = crate::eval_sql_scalar_expr(engine, session, sql, &sink.context)
                    .and_then(|v| crate::ledger::computed_value(&sink.meta.columns[*i], v));
                match value {
                    Ok(v) => sink.context.values[*i] = v,
                    Err(e) => {
                        let why = refused(e)?;
                        if *failed == 0 {
                            *error = why;
                        }
                        *failed += 1;
                    }
                }
            }
            row = std::mem::take(&mut sink.context.values);
        }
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

    for (t, sink) in tables.iter().zip(sinks.iter_mut()) {
        let Some(sink) = sink else { continue };
        sink.flush(engine)?;
        summary.tables += 1;
        summary.rows += sink.total;
        // The source keeps its own row count per table: a difference means rows this reader missed.
        if sink.total as i64 != t.rows {
            summary.notes.push(format!(
                "table {}.{}: {} row(s) imported, but the source catalog counts {}",
                t.schema, t.name, sink.total, t.rows
            ));
        }
        for (i, _, failed, error) in sink.computed.iter().filter(|c| c.2 > 0) {
            summary.notes.push(format!("computed column {}.{}.{} failed in {failed} row(s) ({error})", t.schema, t.name, sink.meta.columns[*i].name));
        }
        tracing::info!(db, table = %sink.table, rows = sink.total, "import: table imported");
    }
    summary.notes.extend(report.notes);

    let made = || tables.iter().zip(&sinks).enumerate().filter_map(|(i, (t, s))| Some((i, t, s.as_ref()?)));
    for (i, t, sink) in made() {
        check_canceled(spid)?;
        let lost = report.lost.keys().filter(|k| k.0 == i).map(|k| t.columns[k.1].name.clone()).collect();
        import_table_objects(engine, session, t, &sink.meta, &schema, &lost, &mut summary)?;
    }
    for (_, _, sink) in made() {
        fill_indexes(engine, session, &sink.storage_key)?;
    }
    for (_, t, _) in made() {
        import_foreign_keys(engine, session, db, t, &schema, &mut summary)?;
    }
    schema.sequences.iter().try_for_each(|s| set_sequence(engine, db, s))?;
    for m in last {
        check_canceled(spid)?;
        import_module(engine, session, db, m, &mut summary)?;
    }
    check_canceled(spid)?;
    engine.catalog.lock().unwrap().storage().checkpoint()?;
    tracing::info!(db, tables = summary.tables, rows = summary.rows, secs = started.elapsed().as_secs(), "import: finished");

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crash in the middle of an import: the next opening removes that database, by its id, and no other.
    #[test]
    fn an_import_cut_by_a_crash_is_removed_at_the_next_opening() {
        let dir = std::env::temp_dir().join(format!("cassql_import_mark_{}", uuid::Uuid::new_v4()));
        let mut engine = Engine::open(dir.clone()).unwrap();
        engine.execute("CREATE DATABASE cut; CREATE TABLE cut.dbo.t (a int); INSERT cut.dbo.t VALUES (1); CREATE DATABASE good").unwrap();
        let id = |engine: &Engine, name: &str| engine.catalog.lock().unwrap().get_database(name).map(|db| db.database_id);
        let cut = id(&engine, "cut").unwrap();
        std::fs::write(dir.join(format!("{IMPORT_MARK}{cut}")), "").unwrap();
        drop(engine);

        let mut engine = Engine::open(dir.clone()).unwrap();
        assert_eq!(id(&engine, "cut"), None);
        assert!(id(&engine, "good").is_some() && !dir.join(format!("{IMPORT_MARK}{cut}")).exists());

        // a mark that could not be removed does not reach a new database with the same name
        engine.execute("CREATE DATABASE cut; CREATE TABLE cut.dbo.t (a int); INSERT cut.dbo.t VALUES (2)").unwrap();
        std::fs::write(dir.join(format!("{IMPORT_MARK}{cut}")), "").unwrap();
        drop(engine);
        let mut engine = Engine::open(dir.clone()).unwrap();
        assert_eq!(engine.execute("SELECT a FROM cut.dbo.t").unwrap().rows[0][0], "2");

        // nor to one that was complete
        let good = dir.join(format!("{IMPORT_MARK}{}", id(&engine, "good").unwrap()));
        std::fs::write(&good, "complete").unwrap();
        drop(engine);
        let engine = Engine::open(dir.clone()).unwrap();
        assert!(id(&engine, "good").is_some() && !good.exists());
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A crash in the swap of `RESTORE WITH REPLACE`: before the old database goes, the restored one is removed; after, it takes the name.
    #[test]
    fn a_replace_cut_by_a_crash_leaves_one_database_with_the_name() {
        for (step, value) in [("before", "1"), ("dropped", "2"), ("renamed", "2")] {
            let dir = std::env::temp_dir().join(format!("cassql_import_swap_{}", uuid::Uuid::new_v4()));
            let mut engine = Engine::open(dir.clone()).unwrap();
            engine.execute("CREATE DATABASE d; CREATE TABLE d.dbo.t (a int); INSERT d.dbo.t VALUES (1); \
                CREATE DATABASE d_restore_x; CREATE TABLE d_restore_x.dbo.t (a int); INSERT d_restore_x.dbo.t VALUES (2)").unwrap();
            let id = |engine: &Engine, name: &str| engine.catalog.lock().unwrap().get_database(name).map(|db| db.database_id).unwrap();
            let (old, new) = (id(&engine, "d"), id(&engine, "d_restore_x"));
            engine.auth.set_database_owner("d_restore_x", "dono").unwrap();
            let mark = dir.join(format!("{IMPORT_MARK}{new}"));
            std::fs::write(&mark, serde_json::to_string(&(old, "d_restore_x", "d")).unwrap()).unwrap();
            {
                let mut cat = engine.catalog.lock().unwrap();
                if step != "before" { cat.drop_database("d").unwrap(); }
                if step == "renamed" { cat.rename_database("d_restore_x", "d").unwrap(); }
            }
            drop(engine);

            let mut engine = Engine::open(dir.clone()).unwrap();
            let names: Vec<String> = engine.catalog.lock().unwrap().list_databases().into_iter().filter(|db| !db.is_system).map(|db| db.name).collect();
            assert_eq!(names, ["d"], "{step}");
            assert_eq!(engine.execute("SELECT a FROM d.dbo.t").unwrap().rows, [[value]], "{step}");
            assert_eq!(engine.auth.database_owner("d") == "dono", step != "before", "{step}");
            assert!(!mark.exists(), "{step}");
            drop(engine);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// `CREATE SCHEMA [ ]` is valid in the source: a schema the engine refuses is noted and the restore goes on.
    #[test]
    fn a_schema_the_engine_refuses_is_noted() {
        let dir = std::env::temp_dir().join(format!("cassql_import_schema_{}", uuid::Uuid::new_v4()));
        let mut engine = Engine::open(dir.clone()).unwrap();
        engine.execute("CREATE DATABASE d").unwrap();
        let mut schema = MsSchema::default();
        schema.schemas = vec![" ".into(), "vendas".into()];
        let mut notes = Vec::new();
        import_types(&engine, "d", &schema, &mut notes).unwrap();
        assert!(matches!(notes.as_slice(), [note] if note.starts_with("schema   not imported (")), "{notes:?}");
        assert!(engine.catalog.lock().unwrap().schema_exists("d", "vendas"));
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What decides if a trusted CHECK or FOREIGN KEY comes with the table: a row that breaks it refuses it, NULL does not.
    #[test]
    fn a_stored_row_that_breaks_a_constraint_refuses_it() {
        let dir = std::env::temp_dir().join(format!("cassql_import_rows_{}", uuid::Uuid::new_v4()));
        let mut engine = Engine::open(dir.clone()).unwrap();
        engine.execute("CREATE DATABASE d; CREATE TABLE d.dbo.p (id int PRIMARY KEY); INSERT d.dbo.p VALUES (1), (2); \
            CREATE TABLE d.dbo.t (a int, b int, p int); INSERT d.dbo.t VALUES (1, 5, 1), (2, NULL, NULL), (3, 7, 2)").unwrap();
        let mut session = engine.new_session();
        let mut refuse = |c: ConstraintMeta| {
            let meta = engine.catalog.lock().unwrap().get_table_in_db("d", "dbo", "t").cloned().unwrap();
            rows_refuse(&engine, &mut session, &meta, &c).unwrap()
        };
        let conflict = Some("existing rows conflict with it".to_string());
        assert_eq!(refuse(ConstraintMeta::check("c", "dbo", "t", "([b]>(4) AND [t].[a]<(4))")), None);
        assert_eq!(refuse(ConstraintMeta::check("c", "dbo", "t", "([b]<(7))")), conflict);
        assert!(refuse(ConstraintMeta::check("c", "dbo", "t", "([nada]>(0))")).is_some_and(|why| why.contains("207")));
        let mut fk = |column: &str| refuse(ConstraintMeta::foreign_key("f", "dbo", "t", vec![column.into()], "dbo", "p", vec!["id".into()],
            ReferentialAction::NoAction, ReferentialAction::NoAction));
        assert_eq!(fk("p"), None);
        assert_eq!(fk("a"), conflict);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_note_is_sent_and_no_message_passes_the_limit() {
        let mut notes: Vec<String> = (0..500).map(|i| format!("column dbo.t.c{i} not imported (motivo {i} ção)")).collect();
        notes.push("x😀".repeat(5_000));
        let messages = note_messages(&notes);
        assert!(messages.iter().all(|m| m.encode_utf16().count() <= MESSAGE_UNITS));
        let all = messages.join("\n");
        assert!(notes[..500].iter().all(|n| all.contains(&format!("{n}."))));
        assert_eq!(messages.concat().matches('😀').count(), 5_000);
        assert!(note_messages(&[]).is_empty());
    }

    #[test]
    fn only_the_collations_that_change_something_are_noted() {
        for same in ["SQL_Latin1_General_CP1_CI_AS", "Latin1_General_CI_AS", "Latin1_General_100_CI_AS_SC_UTF8"] {
            assert_eq!(collation_effect(same), None, "{same}");
        }
        for (name, part) in [("Latin1_General_CS_AS", "ignore case"), ("Latin1_General_100_BIN2", "ignore case"), ("SQL_Latin1_General_CP437_BIN", "ignore case"),
            ("Latin1_General_CI_AI", "tell accents apart"), ("Latin1_General_CS_AI", "unique indexes included"), ("Turkish_CI_AS", "its language")] {
            assert!(collation_effect(name).unwrap().contains(part), "{name}");
        }
        assert!(collation_notes(&Ok("Latin1_General_CI_AS".into()), &[]).is_empty());
        assert!(collation_notes(&Err(0x7F), &[])[0].contains("0x7f"));
    }

    fn module(kind: &str, name: &str, text: &str) -> MsModule {
        MsModule {
            schema: "dbo".into(), name: name.into(), kind: kind.into(), parent: Some(("dbo".into(), "t".into())), text: Ok(text.into()),
            ansi_nulls: true, quoted_identifier: true, is_disabled: false, not_for_replication: true, order: 1,
        }
    }

    /// The text comes from a file nobody vouches for: it must be one CREATE of the expected type.
    #[test]
    fn the_text_of_a_module_is_one_create_of_its_type() {
        let refused = |kind: &str, text: &str| module_statement(&module(kind, "x", text), text).unwrap_err();
        for (kind, text) in [
            ("V ", "CREATE VIEW dbo.x AS SELECT 1 AS a; DROP TABLE dbo.t"),
            ("P ", "CREATE PROCEDURE dbo.x AS SELECT 1\nGO\nDROP TABLE dbo.t"),
            ("FN", "CREATE FUNCTION dbo.x() RETURNS int AS BEGIN RETURN 1 END DROP TABLE dbo.t"),
            ("SN", "dbo.t; DROP TABLE dbo.t"),
        ] {
            assert!(refused(kind, text).contains("more than one statement"), "{text}");
        }
        for (kind, text) in [("P ", "DROP TABLE dbo.t"), ("V ", "CREATE PROCEDURE dbo.x AS SELECT 1"), ("P ", "ALTER PROCEDURE dbo.x AS SELECT 1")] {
            assert!(refused(kind, text).contains("not the CREATE"), "{text}");
        }
        for body in ["EXEC dbo.p", "EXEC sp_executesql N'DELETE dbo.t'", "DELETE dbo.t", "IF 1 = 1 BEGIN UPDATE dbo.t SET a = 1 END", "DELETE x FROM dbo.t AS x"] {
            assert!(refused("FN", &format!("CREATE FUNCTION dbo.x() RETURNS int AS BEGIN {body}; RETURN 1 END")).contains("changes data"), "{body}");
        }
        assert!(refused("SN", "[srv].[db].[dbo].[t]").contains("another server"));

        let text = "CREATE FUNCTION dbo.x() RETURNS @r TABLE (a int) AS BEGIN INSERT @r VALUES (1); UPDATE r SET a = 2 FROM @r AS r; RETURN END";
        assert!(module_statement(&module("TF", "x", text), text).unwrap().2.is_empty());
        // `sp_rename`: the name of the catalog wins; the trigger goes to the table of the catalog
        let text = "CREATE TRIGGER dbo.old ON dbo.other AFTER DELETE NOT FOR REPLICATION AS PRINT 'é'";
        let (statement, raw, notes) = module_statement(&module("TR", "x", text), text).unwrap();
        let Statement::CreateTrigger { name, table, .. } = statement else { panic!() };
        assert_eq!((name.full_name(), table.full_name(), raw.contains("REPLICATION"), notes.len()), ("dbo.x".into(), "dbo.t".into(), false, 2));
    }

    #[test]
    fn modules_are_stored_as_they_are_and_never_run() {
        let dir = std::env::temp_dir().join(format!("cassql_modules_{}", uuid::Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let mut session = engine.new_session();
        engine.execute_in_session(&mut session, "CREATE DATABASE d; CREATE TABLE d.dbo.t (a int); INSERT d.dbo.t VALUES (1)").unwrap();
        session.current_db = "d".into();
        let mut summary = Summary { tables: 0, rows: 0, indexes: 0, constraints: 0, modules: 0, notes: Vec::new() };
        let long = format!("  /* ação 漢字 */ CREATE PROCEDURE dbo.p AS DELETE dbo.t /* {} */\r\n\t", "ç".repeat(9_000));
        for m in [
            module("P ", "p", &long),
            module("V ", "v", "/* ação */ CREATE VIEW dbo.v (x) AS SELECT a FROM dbo.t;"),
            MsModule { is_disabled: true, ..module("TR", "tr", "CREATE TRIGGER dbo.tr ON dbo.t FOR INSERT AS DELETE dbo.t") },
            module("P ", "bad", "CREATE PROCEDURE dbo.bad AS SELECT 1\nGO\nDELETE dbo.t"),
        ] {
            import_module(&engine, &mut session, "d", &m, &mut summary).unwrap();
        }
        assert_eq!(summary.modules, 3);
        assert!(summary.notes.iter().any(|n| n.starts_with("procedure dbo.bad not imported")), "{:?}", summary.notes);
        {
            let cat = engine.catalog.lock().unwrap();
            assert_eq!(cat.get_procedure_in_db("d", "dbo", "p").unwrap().definition_sql, long);
            assert!(cat.get_trigger_in_db("d", "dbo", "tr").unwrap().is_disabled);
            assert!(cat.get_procedure_in_db("d", "dbo", "bad").is_none());
        }
        let rows = engine.execute_in_session(&mut session, "SELECT x FROM dbo.v").unwrap();
        assert_eq!(rows.result_sets[0].rows, vec![vec![SqlValue::I32(1)]]);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
    /// Even when `sa` restores, what the file brings runs as `dbo` of the new database, who is nobody in the others.
    #[test]
    fn what_the_file_brings_does_not_read_another_database() {
        let dir = std::env::temp_dir().join(format!("cassql_modules_{}", uuid::Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let mut session = SessionState { login_name: "sa".into(), auth_disabled: false, ..engine.new_session() };
        engine.execute_in_session(&mut session, "CREATE DATABASE secret; CREATE DATABASE d; CREATE TABLE secret.dbo.t (a int); INSERT secret.dbo.t VALUES (7)").unwrap();
        session.current_db = "d".into();
        let mut summary = Summary { tables: 0, rows: 0, indexes: 0, constraints: 0, modules: 0, notes: Vec::new() };
        for m in [
            module("SN", "s", "[secret].[dbo].[t]"),
            module("FN", "f", "CREATE FUNCTION dbo.f() RETURNS int AS BEGIN RETURN (SELECT MAX(a) FROM secret.dbo.t) END"),
            module("FN", "g", "CREATE FUNCTION dbo.g() RETURNS int AS BEGIN DECLARE @a int; SELECT @a = a FROM dbo.s; RETURN @a END"),
        ] {
            import_module(&engine, &mut session, "d", &m, &mut summary).unwrap();
        }
        assert_eq!(summary.modules, 3, "{:?}", summary.notes);
        for call in ["(dbo.f())", "(dbo.g())"] {
            let eval = |s: &mut SessionState| crate::eval_sql_scalar_expr(&engine, s, call, &RowContext::empty());
            assert_eq!(eval(&mut session).unwrap(), SqlValue::I32(7), "{call}: sa itself can");
            let as_import = crate::sec::in_module(&engine, &mut session, "d", RUN_AS_DBO, eval);
            assert!(matches!(as_import, Err(CasError::Sql { number: 916, .. })), "{call}: {as_import:?}");
        }
        assert_eq!((session.current_db.as_str(), session.login_name.as_str()), ("d", "sa"));
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);

        for bad in ["((SELECT MAX(a) FROM secret.dbo.t))", "(1); DROP TABLE dbo.t", "(1) DROP TABLE dbo.t"] {
            assert!(only_expression(bad).is_err(), "{bad}");
        }
        for good in ["([a]*(2))", "(NEXT VALUE FOR [dbo].[q])", "([select]>(0) AND [b] like '%select%')", "(CONVERT([date],getdate()))"] {
            assert!(only_expression(good).is_ok(), "{good}: {:?}", only_expression(good));
        }
    }

    #[test]
    fn only_the_errors_of_the_object_become_notes() {
        assert_eq!(refused(CasError::Sql { number: 195, message: "x\ny.".into() }).unwrap(), "error 195: x y");
        assert!(refused(CasError::Sql { number: 3617, message: "cancel".into() }).is_err());
        assert!(refused(CasError::Storage("disk".into())).is_err());
    }
}
