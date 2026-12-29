use super::capture::{hash, Data, Metric};
use super::*;
use SqlType::{BigInt, Bit, Int, SmallInt, TinyInt};
use SqlValue::{Bool, F64, I16, I32, I64, I8, Null, String as Text};

const FLOAT: SqlType = SqlType::Float { n: 53 };
const TIME: SqlType = SqlType::DateTimeOffset { scale: 7 };
const HASH: SqlType = SqlType::Binary { len: 8 };
const HANDLE: SqlType = SqlType::VarBinary { max: Some(44) };

const fn text(max: usize) -> SqlType { SqlType::NVarChar { max: Some(max) } }
const MAX_TEXT: SqlType = SqlType::NVarChar { max: None };

fn time(ms: i64) -> SqlValue { SqlValue::DateTimeOffset(ms.saturating_mul(10_000), 0) }

type Column = (&'static str, SqlType, bool);
const QUERY_TEXT: &[Column] = &[
    ("query_text_id", BigInt, false), ("query_sql_text", MAX_TEXT, true), ("statement_sql_handle", HANDLE, true),
    ("is_part_of_encrypted_module", Bit, false), ("has_restricted_text", Bit, false),
];
const QUERY: &[Column] = &[
    ("query_id", BigInt, false), ("query_text_id", BigInt, false), ("context_settings_id", BigInt, false), ("object_id", BigInt, true),
    ("batch_sql_handle", HANDLE, true), ("query_hash", HASH, false), ("is_internal_query", Bit, false),
    ("query_parameterization_type", TinyInt, false), ("query_parameterization_type_desc", text(60), true),
    ("initial_compile_start_time", TIME, false), ("last_compile_start_time", TIME, true), ("last_execution_time", TIME, true),
    ("last_compile_batch_sql_handle", HANDLE, true), ("last_compile_batch_offset_start", BigInt, true), ("last_compile_batch_offset_end", BigInt, true),
    ("count_compiles", BigInt, true), ("avg_compile_duration", FLOAT, true), ("last_compile_duration", BigInt, true),
    ("avg_bind_duration", FLOAT, true), ("last_bind_duration", BigInt, true), ("avg_bind_cpu_time", FLOAT, true), ("last_bind_cpu_time", BigInt, true),
    ("avg_optimize_duration", FLOAT, true), ("last_optimize_duration", BigInt, true), ("avg_optimize_cpu_time", FLOAT, true), ("last_optimize_cpu_time", BigInt, true),
    ("avg_compile_memory_kb", FLOAT, true), ("last_compile_memory_kb", BigInt, true), ("max_compile_memory_kb", BigInt, true),
    ("is_clouddb_internal_query", Bit, true),
];
const PLAN: &[Column] = &[
    ("plan_id", BigInt, false), ("query_id", BigInt, false), ("plan_group_id", BigInt, true), ("engine_version", text(32), true),
    ("compatibility_level", SmallInt, false), ("query_plan_hash", HASH, false), ("query_plan", MAX_TEXT, true),
    ("is_online_index_plan", Bit, false), ("is_trivial_plan", Bit, false), ("is_parallel_plan", Bit, false), ("is_forced_plan", Bit, false),
    ("is_natively_compiled", Bit, false), ("force_failure_count", BigInt, false), ("last_force_failure_reason", Int, false),
    ("last_force_failure_reason_desc", text(128), true), ("count_compiles", BigInt, true), ("initial_compile_start_time", TIME, false),
    ("last_compile_start_time", TIME, true), ("last_execution_time", TIME, true), ("avg_compile_duration", FLOAT, true), ("last_compile_duration", BigInt, true),
    ("plan_forcing_type", Int, false), ("plan_forcing_type_desc", text(60), true), ("has_compile_replay_script", Bit, false),
    ("is_optimized_plan_forcing_disabled", Bit, false), ("plan_type", Int, false), ("plan_type_desc", text(60), true),
];
const INTERVAL: &[Column] = &[
    ("runtime_stats_interval_id", BigInt, false), ("start_time", TIME, false), ("end_time", TIME, false), ("comment", MAX_TEXT, true),
];
const RUNTIME: &[Column] = &[
    ("runtime_stats_id", BigInt, false), ("plan_id", BigInt, false), ("runtime_stats_interval_id", BigInt, false),
    ("execution_type", TinyInt, false), ("execution_type_desc", text(60), true), ("first_execution_time", TIME, false),
    ("last_execution_time", TIME, false), ("count_executions", BigInt, false),
];
const METRICS: &[&str] = &[
    "duration", "cpu_time", "logical_io_reads", "logical_io_writes", "physical_io_reads", "clr_time", "dop", "query_max_used_memory", "rowcount",
    "num_physical_io_reads", "log_bytes_used", "tempdb_space_used", "page_server_io_reads",
];

pub(super) fn system_view(engine: &Engine, session: &SessionState, db: &str, name: &str) -> CasResult<Option<ResultSet>> {
    let name = name.to_ascii_lowercase();
    let shape = match name.as_str() {
        "query_store_query_text" => QUERY_TEXT,
        "query_store_query" => QUERY,
        "query_store_plan" => PLAN,
        "query_store_runtime_stats" => RUNTIME,
        "query_store_runtime_stats_interval" => INTERVAL,
        _ => return Ok(None),
    };
    check_database_open(engine, session, db, false)?;
    if let Some(caller) = sec::caller_to_check(engine, session) {
        engine.auth.authorize_database(&caller, db, cassql_auth::Permission::ViewDatabaseState).map_err(|error| match error {
            CasError::Sql { number: 262, .. } => CasError::Sql { number: 262, message: format!("VIEW DATABASE PERFORMANCE STATE permission denied in database '{db}'.") },
            other => other,
        })?;
    }
    let id = engine.catalog.lock().unwrap().get_database(db).map(|db| db.database_id);
    let mut columns: Vec<_> = shape.iter().map(|(name, sql_type, nullable)| TypedColumn {
        name: (*name).into(), sql_type: sql_type.clone(), nullable: *nullable,
    }).collect();
    let rows = {
        let stores = engine.query_store.shared.stores.lock().unwrap();
        let empty = Data::default();
        let data = id.and_then(|id| stores.get(&id)).map_or(&empty, |store| &store.data);
        match name.as_str() {
            "query_store_query_text" => data.queries.iter().map(|q| vec![I64(q.id), Text(q.text.clone()), Null, Bool(false), Bool(false)]).collect(),
            "query_store_query" => data.queries.iter().map(|q| {
                let mut row = vec![I64(q.id), I64(q.id), I64(0), I64(i64::from(q.object)), Null, hash(&q.text), Bool(false), I8(0), Text("None".into()),
                    time(q.first), Null, time(q.last)];
                row.resize(QUERY.len(), Null);
                row
            }).collect(),
            "query_store_plan" => data.plans.iter().map(|p| {
                let plan = match &p.access {
                    Access::Seek { index, .. } => Some(plan_xml("Index Seek", Some(index))),
                    Access::Scan { .. } => Some(plan_xml("Table Scan", None)),
                    Access::Executor => None,
                };
                let failure = match p.failure_reason { 8712 => "NO_INDEX", 8698 => "NO_PLAN", _ => "NONE" };
                vec![I64(p.id), I64(p.query), Null, Text(env!("CARGO_PKG_VERSION").into()), I16(i16::from(p.compatibility)), hash(&p.access),
                    plan.map_or(Null, Text), Bool(false), Bool(false), Bool(false), Bool(p.forced), Bool(false), I64(p.failure_count), I32(p.failure_reason), Text(failure.into()), Null,
                    time(p.first), Null, time(p.last), Null, Null, I32(i32::from(p.forced)), Text(if p.forced { "MANUAL" } else { "NONE" }.into()),
                    Bool(false), Bool(p.disable_optimized), I32(0), Text("Compiled Plan".into())]
            }).collect(),
            "query_store_runtime_stats_interval" => data.intervals.iter().map(|i| vec![I64(i.id), time(i.start), time(i.end), Null]).collect(),
            _ => {
                for (index, metric) in METRICS.iter().enumerate() {
                    for (prefix, sql_type) in [("avg", FLOAT), ("last", BigInt), ("min", BigInt), ("max", BigInt), ("stdev", FLOAT)] {
                        columns.push(TypedColumn { name: format!("{prefix}_{metric}"), nullable: sql_type == FLOAT || index >= 9, sql_type });
                    }
                }
                columns.push(TypedColumn { name: "replica_group_id".into(), nullable: false, sql_type: BigInt });
                data.stats.iter().map(|s| {
                    let kind = match s.kind { 3 => "Aborted", 4 => "Exception", _ => "Regular" };
                    let mut row = vec![I64(s.id), I64(s.plan), I64(s.interval), I8(s.kind), Text(kind.into()), time(s.first), time(s.last), I64(s.count)];
                    for (index, _) in METRICS.iter().enumerate() {
                        row.extend(match index {
                            0 => values(&s.duration, s.count),
                            8 => values(&s.rows, s.count),
                            1..=7 => [Null, I64(0), I64(0), I64(0), Null],
                            _ => [Null, Null, Null, Null, Null],
                        });
                    }
                    row.push(I64(1));
                    row
                }).collect()
            }
        }
    };
    Ok(Some(ResultSet { columns, rows }))
}

fn values(value: &Metric, count: i64) -> [SqlValue; 5] {
    [F64(value.mean), I64(value.last), I64(value.min), I64(value.max), F64((value.m2.max(0.0) / count.max(1) as f64).sqrt())]
}

fn plan_xml(operator: &str, index: Option<&str>) -> String {
    let object = index.map_or_else(String::new, |index| format!("<Object Index=\"{}\" />", index.replace('&', "&amp;").replace('<', "&lt;").replace('"', "&quot;")));
    format!("<ShowPlanXML xmlns=\"http://schemas.microsoft.com/sqlserver/2004/07/showplan\"><BatchSequence><Batch><Statements><StmtSimple><QueryPlan><RelOp NodeId=\"0\" PhysicalOp=\"{operator}\">{object}</RelOp></QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>")
}
