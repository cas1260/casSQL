//! `CREATE DATABASE ... FOR ATTACH`: imports a real SQL Server `.mdf` into the engine.
//!
//! Tables and rows only (no indexes, views, procedures or constraints). Rows are streamed in a
//! single pass over the data file and appended in batches, so a file of any size can be attached
//! with bounded memory.

use crate::{Engine, ExecResult, SessionState};
use cassql_backup::mdf_reader::MdfReader;
use cassql_catalog::ColumnMeta;
use cassql_core::{CasError, CasResult};
use std::path::Path;

const BATCH_ROWS: usize = 5_000;
const BATCH_BYTES: usize = 32 * 1024 * 1024;
const LOG_EVERY_ROWS: u64 = 100_000;

pub(crate) fn exec_attach(
    engine: &Engine,
    session: &mut SessionState,
    name: &str,
    files: &[String],
    rebuild_log: bool,
    out: &mut ExecResult,
) -> CasResult<()> {
    // NOTE: the `.ldf` is never read; the engine always builds a fresh log (implicit rebuild).
    let _ = rebuild_log;

    let data_files: Vec<String> = files
        .iter()
        .filter(|f| !f.to_ascii_lowercase().ends_with(".ldf"))
        .cloned()
        .collect();
    let Some(primary) = data_files.first() else {
        return Err(CasError::Sql {
            number: 5120,
            message: "Unable to open the physical file: no data file specified.".into(),
        });
    };
    for f in &data_files {
        if !Path::new(f).is_file() {
            return Err(CasError::Sql {
                number: 5120,
                message: format!(
                    "Unable to open the physical file \"{}\". Operating system error 2: \"2(The system cannot find the file specified.)\".",
                    f
                ),
            });
        }
    }
    if engine.catalog.lock().unwrap().database_exists(name) {
        return Err(CasError::Sql {
            number: 1801,
            message: format!(
                "Database '{}' already exists. Choose a different database name.",
                name
            ),
        });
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

    engine.catalog.lock().unwrap().create_database(name)?;
    let _ = engine.auth.set_database_owner(name, &session.login_name);

    match import(engine, &mut reader, name, session.session_id) {
        Ok(summary) => {
            out.rows_affected = summary.rows as usize;
            out.message = summary.message(name);
            Ok(())
        }
        Err(e) => {
            let mut cat = engine.catalog.lock().unwrap();
            let _ = cat.drop_database(name);
            drop(cat);
            let _ = engine.auth.drop_database_security(name);
            Err(e)
        }
    }
}

struct Summary {
    tables: usize,
    rows: u64,
    unsupported: u64,
    skipped: Vec<String>,
}

impl Summary {
    fn message(&self, db: &str) -> String {
        let mut m = format!(
            "Database '{}' attached: {} table(s), {} row(s) imported.",
            db, self.tables, self.rows
        );
        if self.unsupported > 0 {
            m.push_str(&format!(
                " {} value(s) stored outside the row were imported as NULL.",
                self.unsupported
            ));
        }
        if !self.skipped.is_empty() {
            m.push_str(&format!(" {} table(s) skipped: {}.", self.skipped.len(), self.skipped.join(", ")));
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
    let mut sinks: Vec<Option<Sink>> = Vec::with_capacity(tables.len());
    let mut skipped = Vec::new();

    for t in &tables {
        check_canceled(spid)?;
        if t.columns.is_empty() {
            skipped.push(format!("{} (no readable column)", t.name));
            sinks.push(None);
            continue;
        }
        let columns: Vec<ColumnMeta> = t
            .columns
            .iter()
            .map(|c| {
                let m = ColumnMeta::new(c.name.clone(), c.type_name.clone(), c.nullable, false);
                if c.is_identity {
                    m.with_identity(1, 1)
                } else {
                    m
                }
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
                skipped.push(format!("{} ({})", t.name, e));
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
                "attach: progress"
            );
        }
        Ok(())
    })?;

    let mut imported = 0usize;
    for sink in sinks.iter_mut().flatten() {
        sink.flush(engine)?;
        imported += 1;
        tracing::info!(db, table = %sink.table, rows = sink.total, "attach: table imported");
    }
    engine.catalog.lock().unwrap().storage().checkpoint()?;
    tracing::info!(
        db,
        tables = imported,
        rows = report.rows,
        secs = started.elapsed().as_secs(),
        "attach: finished"
    );

    Ok(Summary {
        tables: imported,
        rows: report.rows,
        unsupported: report.unsupported_values,
        skipped,
    })
}
