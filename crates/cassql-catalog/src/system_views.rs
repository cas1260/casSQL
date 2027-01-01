use crate::{
    broker_default_contract, broker_system_message_types, format_timestamp_ms, is_character_type, parse_type_attributes,
    BrokerSender, BrokerValidation, CatalogManager, ConstraintKind,
    TriggerEvent, TriggerTiming, DEFAULT_COLLATION,
};
use cassql_types::{SqlType, SqlValue};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemTypeInfo {
    pub name: &'static str,
    pub system_type_id: u8,
    pub max_length: i16,
    pub precision: u8,
    pub scale: u8,
    pub is_character: bool,
}

/// Complete SQL Server system data types table with authentic `system_type_id` values.
pub const SYSTEM_TYPES: &[SystemTypeInfo] = &[
    SystemTypeInfo { name: "image",            system_type_id: 34,  max_length: 16,   precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "text",             system_type_id: 35,  max_length: 16,   precision: 0,  scale: 0,  is_character: true  },
    SystemTypeInfo { name: "uniqueidentifier", system_type_id: 36,  max_length: 16,   precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "date",             system_type_id: 40,  max_length: 3,    precision: 10, scale: 0,  is_character: false },
    SystemTypeInfo { name: "time",             system_type_id: 41,  max_length: 5,    precision: 16, scale: 7,  is_character: false },
    SystemTypeInfo { name: "datetime2",        system_type_id: 42,  max_length: 8,    precision: 27, scale: 7,  is_character: false },
    SystemTypeInfo { name: "datetimeoffset",   system_type_id: 43,  max_length: 10,   precision: 34, scale: 7,  is_character: false },
    SystemTypeInfo { name: "tinyint",          system_type_id: 48,  max_length: 1,    precision: 3,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "smallint",         system_type_id: 52,  max_length: 2,    precision: 5,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "int",              system_type_id: 56,  max_length: 4,    precision: 10, scale: 0,  is_character: false },
    SystemTypeInfo { name: "smalldatetime",    system_type_id: 58,  max_length: 4,    precision: 16, scale: 0,  is_character: false },
    SystemTypeInfo { name: "real",             system_type_id: 59,  max_length: 4,    precision: 24, scale: 0,  is_character: false },
    SystemTypeInfo { name: "money",            system_type_id: 60,  max_length: 8,    precision: 19, scale: 4,  is_character: false },
    SystemTypeInfo { name: "datetime",         system_type_id: 61,  max_length: 8,    precision: 23, scale: 3,  is_character: false },
    SystemTypeInfo { name: "float",            system_type_id: 62,  max_length: 8,    precision: 53, scale: 0,  is_character: false },
    SystemTypeInfo { name: "sql_variant",      system_type_id: 98,  max_length: 8016, precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "ntext",            system_type_id: 99,  max_length: 16,   precision: 0,  scale: 0,  is_character: true  },
    SystemTypeInfo { name: "bit",              system_type_id: 104, max_length: 1,    precision: 1,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "decimal",          system_type_id: 106, max_length: 17,   precision: 38, scale: 38, is_character: false },
    SystemTypeInfo { name: "numeric",          system_type_id: 108, max_length: 17,   precision: 38, scale: 38, is_character: false },
    SystemTypeInfo { name: "smallmoney",       system_type_id: 122, max_length: 4,    precision: 10, scale: 4,  is_character: false },
    SystemTypeInfo { name: "bigint",           system_type_id: 127, max_length: 8,    precision: 19, scale: 0,  is_character: false },
    SystemTypeInfo { name: "varbinary",        system_type_id: 165, max_length: 8000, precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "varchar",          system_type_id: 167, max_length: 8000, precision: 0,  scale: 0,  is_character: true  },
    SystemTypeInfo { name: "binary",           system_type_id: 173, max_length: 8000, precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "char",             system_type_id: 175, max_length: 8000, precision: 0,  scale: 0,  is_character: true  },
    SystemTypeInfo { name: "timestamp",        system_type_id: 189, max_length: 8,    precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "nvarchar",         system_type_id: 231, max_length: 4000, precision: 0,  scale: 0,  is_character: true  },
    SystemTypeInfo { name: "nchar",            system_type_id: 239, max_length: 4000, precision: 0,  scale: 0,  is_character: true  },
    SystemTypeInfo { name: "xml",              system_type_id: 241, max_length: -1,   precision: 0,  scale: 0,  is_character: false },
    SystemTypeInfo { name: "json",             system_type_id: 244, max_length: -1,   precision: 0,  scale: 0,  is_character: false },
    // SQL Server 2025: vector compartilha o system_type_id de varbinary (165) e tem user_type_id 255.
    SystemTypeInfo { name: "vector",           system_type_id: 165, max_length: 8000, precision: 0,  scale: 0,  is_character: false },
];

/// Resolves a SQL Server type name (e.g. `"nvarchar(100)"`, `"decimal(18, 2)"`, `"int"`)
/// to its canonical SQL Server `system_type_id`.
pub fn system_type_id_for_name(type_name: &str) -> u8 {
    let lower = type_name.trim().to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or("").trim();
    match base {
        "integer" => 56,
        "rowversion" => 189,
        "dec" => 106,
        "double precision" => 62,
        "character" => 175,
        "character varying" => 167,
        "national character" => 239,
        "national character varying" => 231,
        other => SYSTEM_TYPES
            .iter()
            .find(|t| t.name == other)
            .map(|t| t.system_type_id)
            .unwrap_or(167),
    }
}

/// `user_type_id` of a system type: equal to `system_type_id`, except `vector` (255).
pub fn user_type_id_for_name(type_name: &str) -> i32 {
    if base_type_name(type_name) == "vector" {
        255
    } else {
        system_type_id_for_name(type_name) as i32
    }
}

fn base_type_name(type_name: &str) -> String {
    type_name
        .trim()
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn schema_id_of(catalog: &CatalogManager, db: &str, schema: &str) -> i32 {
    catalog
        .get_schema(db, schema)
        .map(|s| s.schema_id)
        .unwrap_or(1)
}

fn canonical_db_name(catalog: &CatalogManager, db: &str) -> String {
    catalog
        .get_database(db)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| db.to_string())
}

fn s(v: impl Into<String>) -> SqlValue {
    SqlValue::String(v.into())
}

fn cols(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

const SUPPORTED_VIEWS: &[(&str, &str)] = &[
    ("sys", "database_ledger_transactions"),
    ("sys", "database_ledger_blocks"),
    ("sys", "ledger_table_history"),
    ("sys", "ledger_column_history"),
    ("sys", "databases"),
    ("sys", "schemas"),
    ("sys", "objects"),
    ("sys", "tables"),
    ("sys", "columns"),
    ("sys", "types"),
    ("sys", "indexes"),
    ("sys", "index_columns"),
    ("sys", "foreign_keys"),
    ("sys", "key_constraints"),
    ("sys", "default_constraints"),
    ("sys", "check_constraints"),
    ("sys", "sql_modules"),
    ("sys", "procedures"),
    ("sys", "views"),
    ("sys", "triggers"),
    ("sys", "trigger_events"),
    ("sys", "sequences"),
    ("sys", "synonyms"),
    ("sys", "table_types"),
    ("sys", "master_files"),
    ("sys", "database_files"),
    ("sys", "endpoints"),
    ("sys", "tcp_endpoints"),
    ("sys", "database_mirroring_endpoints"),
    ("sys", "database_mirroring"),
    ("sys", "database_recovery_status"),
    ("sys", "database_filestream_options"),
    ("dbo", "syspolicy_system_health_state"),
    ("dbo", "syspolicy_configuration"),
    ("dbo", "sysjobs_view"),
    ("sys", "servers"),
    ("sys", "linked_logins"),
    ("sys", "availability_groups"),
    ("sys", "availability_replicas"),
    ("sys", "availability_databases_cluster"),
    ("sys", "availability_group_listeners"),
    ("sys", "availability_group_listener_ip_addresses"),
    ("sys", "availability_read_only_routing_lists"),
    ("sys", "dm_hadr_availability_group_states"),
    ("sys", "dm_hadr_availability_replica_states"),
    ("sys", "dm_hadr_availability_replica_cluster_states"),
    ("sys", "dm_hadr_database_replica_states"),
    ("sys", "dm_hadr_cluster"),
    ("sys", "dm_hadr_cluster_members"),
    ("sys", "dm_hadr_cluster_networks"),
    ("sys", "dm_os_cluster_nodes"),
    ("sys", "dm_server_services"),
    ("sys", "dm_server_registry"),
    ("sys", "dm_db_persisted_sku_features"),
    ("sys", "dm_db_partition_stats"),
    ("sys", "partitions"),
    ("sys", "allocation_units"),
    ("sys", "internal_tables"),
    ("sys", "filetables"),
    ("sys", "external_tables"),
    ("sys", "external_data_sources"),
    ("sys", "external_file_formats"),
    ("sys", "periods"),
    ("sys", "server_triggers"),
    ("sys", "server_assembly_modules"),
    ("sys", "server_sql_modules"),
    ("sys", "server_audits"),
    ("sys", "server_audit_specifications"),
    ("sys", "database_audit_specifications"),
    ("sys", "cryptographic_providers"),
    ("sys", "key_encryptions"),
    ("sys", "openkeys"),
    ("sys", "column_master_keys"),
    ("sys", "column_encryption_keys"),
    ("sys", "security_policies"),
    ("sys", "security_predicates"),
    ("sys", "masked_columns"),
    ("sys", "database_query_store_options"),
    ("sys", "fulltext_stoplists"),
    ("sys", "registered_search_property_lists"),
    ("sys", "assemblies"),
    ("sys", "assembly_files"),
    ("sys", "trusted_assemblies"),
    ("sys", "assembly_modules"),
    ("sys", "service_queues"),
    ("sys", "services"),
    ("sys", "service_contracts"),
    ("sys", "service_message_types"),
    ("sys", "service_contract_message_usages"),
    ("sys", "service_contract_usages"),
    ("sys", "service_queue_usages"),
    ("sys", "conversation_endpoints"),
    ("sys", "conversation_groups"),
    ("sys", "transmission_queue"),
    ("sys", "dm_broker_activated_tasks"),
    ("sys", "dm_broker_queue_monitors"),
    ("sys", "routes"),
    ("sys", "remote_service_bindings"),
    ("sys", "service_broker_endpoints"),
    ("sys", "dm_broker_connections"),
    ("sys", "plan_guides"),
    ("sys", "resource_governor_configuration"),
    ("sys", "resource_governor_resource_pools"),
    ("sys", "resource_governor_workload_groups"),
    ("sys", "server_event_sessions"),
    ("sys", "database_event_sessions"),
    ("sys", "backup_devices"),
    ("sys", "syslanguages"),
    ("sys", "syscharsets"),
    ("sys", "syscomments"),
    ("sys", "sysindexes"),
    ("sys", "sysfiles"),
    ("sys", "sysfilegroups"),
    ("sys", "systypes"),
    ("sys", "all_objects"),
    ("sys", "all_columns"),
    ("sys", "all_views"),
    ("sys", "system_views"),
    ("sys", "all_sql_modules"),
    ("sys", "parameters"),
    ("sys", "all_parameters"),
    ("sys", "computed_columns"),
    ("sys", "identity_columns"),
    ("sys", "foreign_key_columns"),
    ("sys", "filegroups"),
    ("sys", "data_spaces"),
    ("sys", "extended_properties"),
    ("sys", "stats"),
    ("sys", "stats_columns"),
    ("sys", "partition_schemes"),
    ("sys", "partition_functions"),
    ("sys", "partition_range_values"),
    ("sys", "partition_parameters"),
    ("sys", "destination_data_spaces"),
    ("sys", "xml_schema_collections"),
    ("sys", "xml_indexes"),
    ("sys", "spatial_indexes"),
    ("sys", "fulltext_indexes"),
    ("sys", "fulltext_catalogs"),
    ("sys", "sysfulltextcatalogs"),
    ("sys", "edge_constraints"),
    ("sys", "edge_constraint_clauses"),
    ("sys", "fulltext_languages"),
    ("sys", "change_tracking_databases"),
    ("sys", "database_scoped_configurations"),
    ("sys", "dm_os_windows_info"),
    ("sys", "sysdatabases"),
    ("sys", "sysobjects"),
    ("sys", "syscolumns"),
    ("sys", "sysusers"),
    ("sys", "sysconfigures"),
    ("sys", "syscurconfigs"),
    ("INFORMATION_SCHEMA", "TABLES"),
    ("INFORMATION_SCHEMA", "COLUMNS"),
    ("INFORMATION_SCHEMA", "SCHEMATA"),
    ("INFORMATION_SCHEMA", "VIEWS"),
    ("INFORMATION_SCHEMA", "ROUTINES"),
    ("INFORMATION_SCHEMA", "TABLE_CONSTRAINTS"),
    ("INFORMATION_SCHEMA", "KEY_COLUMN_USAGE"),
    ("INFORMATION_SCHEMA", "REFERENTIAL_CONSTRAINTS"),
    ("INFORMATION_SCHEMA", "CHECK_CONSTRAINTS"),
    ("INFORMATION_SCHEMA", "CONSTRAINT_COLUMN_USAGE"),
    ("sys", "system_objects"),
    ("sys", "system_columns"),
    ("sys", "system_sql_modules"),
    ("sys", "remote_data_archive_tables"),
    ("sys", "spatial_index_tessellations"),
    ("sys", "filetable_system_defined_objects"),
    ("sys", "assembly_types"),
    ("sys", "dm_database_encryption_keys"),
    ("sys", "change_tracking_tables"),
    ("sys", "dm_db_index_usage_stats"),
    ("sys", "fulltext_index_columns"),
    ("sys", "selective_xml_index_paths"),
    ("sys", "index_resumable_operations"),
    ("sys", "xml_index_paths"),
    ("sys", "sensitivity_classifications"),
    ("sys", "hash_indexes"),
    ("sys", "database_scoped_credentials"),
    ("sys", "dm_os_tasks"),
    ("sys", "dm_os_ring_buffers"),
    ("sys", "dm_os_wait_stats"),
    ("sys", "dm_os_performance_counters"),
    ("sys", "dm_os_schedulers"),
    // CAT: objetos exigidos por SMO (Scripter/Procedure.Script/EnumLocks) e DMVs/legados adicionais.
    ("sys", "numbered_procedures"),
    ("sys", "assembly_references"), // CAT2
    ("sys", "sql_expression_dependencies"),
    ("sys", "system_parameters"),
    ("sys", "spt_values"),
    ("sys", "sysforeignkeys"),
    ("sys", "sysconstraints"),
    ("sys", "sysreferences"),
    ("sys", "sysdepends"),
    ("sys", "sysindexkeys"),
    ("sys", "sysmembers"),
    ("sys", "dm_tran_active_transactions"),
    ("sys", "dm_tran_session_transactions"),
    ("sys", "dm_os_memory_clerks"),
    ("sys", "dm_io_virtual_file_stats"),
    ("sys", "dm_db_file_space_usage"),
    ("sys", "dm_os_sys_memory"),
    ("sys", "dm_os_process_memory"),
    ("sys", "dm_exec_cached_plans"),
    ("sys", "dm_db_missing_index_details"),
    ("INFORMATION_SCHEMA", "PARAMETERS"),
    ("INFORMATION_SCHEMA", "CONSTRAINT_TABLE_USAGE"),
    ("INFORMATION_SCHEMA", "VIEW_TABLE_USAGE"),
    ("INFORMATION_SCHEMA", "VIEW_COLUMN_USAGE"),
    ("INFORMATION_SCHEMA", "DOMAINS"),
    ("INFORMATION_SCHEMA", "COLUMN_DOMAIN_USAGE"),
    ("INFORMATION_SCHEMA", "ROUTINE_COLUMNS"),
    ("sys", "query_store_query_text"),
    ("sys", "query_store_query"),
    ("sys", "query_store_plan"),
    ("sys", "query_store_runtime_stats"),
    ("sys", "query_store_runtime_stats_interval"),
];

pub fn list_system_views() -> &'static [(&'static str, &'static str)] {
    SUPPORTED_VIEWS
}

pub fn is_system_view(schema: &str, view: &str) -> bool {
    SUPPORTED_VIEWS
        .iter()
        .any(|(sc, vw)| sc.eq_ignore_ascii_case(schema) && vw.eq_ignore_ascii_case(view))
}

/// Dynamically queries a SQL Server `sys.*` or `INFORMATION_SCHEMA.*` catalog view
/// against the live state of `catalog` for database `db`.
/// `create_date`/`modify_date`/`crdate` text cells are returned as real datetimes (SMO reads them as such).
pub fn query_system_view(
    catalog: &CatalogManager,
    db: &str,
    schema: &str,
    view: &str,
) -> Option<(Vec<String>, Vec<Vec<SqlValue>>)> {
    query_system_view_with_counts(catalog, db, schema, view, |key| {
        catalog.storage_ref().scan_rows(key).map_or(0, |rows| rows.len() as i64)
    })
}

/// Permite ao executor fornecer a visão confirmada sem expor o gerenciador de transações ao catálogo.
pub fn query_system_view_with_counts(
    catalog: &CatalogManager, db: &str, schema: &str, view: &str, count: impl Fn(&str) -> i64,
) -> Option<(Vec<String>, Vec<Vec<SqlValue>>)> {
    let (columns, mut rows) = query_system_view_raw(catalog, db, schema, view, &count)?;
    let date_cols: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c.to_ascii_lowercase().as_str(), "create_date" | "modify_date" | "crdate"))
        .map(|(i, _)| i)
        .collect();
    if !date_cols.is_empty() {
        for row in rows.iter_mut() {
            for &i in &date_cols {
                if let Some(SqlValue::String(t)) = row.get(i) {
                    if let Some(us) = parse_ts_micros(t) {
                        row[i] = SqlValue::datetime_micros(us);
                    }
                }
            }
        }
    }
    Some((columns, rows))
}

/// Parses `YYYY-MM-DD HH:MM:SS[.mmm]` (as produced by `format_timestamp_ms`) into UTC microseconds.
fn parse_ts_micros(t: &str) -> Option<i64> {
    let (d, tm) = t.split_once(' ')?;
    let mut dp = d.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: i64 = dp.next()?.parse().ok()?;
    let dd: i64 = dp.next()?.parse().ok()?;
    let (hms, frac) = tm.split_once('.').unwrap_or((tm, "0"));
    let mut tp = hms.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;
    let ms: i64 = frac.parse().ok()?;
    // Howard Hinnant's days_from_civil
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + dd - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400 + h * 3600 + mi * 60 + sec) * 1000 + ms) * 1000)
}

type ViewData = (Vec<String>, Vec<Vec<SqlValue>>);

pub fn ledger_catalog_columns(view: &str) -> Option<&'static [(&'static str, &'static str)]> {
    Some(match view.to_ascii_lowercase().as_str() {
        "database_ledger_transactions" => &[
            ("transaction_id", "bigint"), ("block_id", "bigint"), ("transactional_ordinal", "int"),
            ("commit_time", "datetime2(7)"), ("principal_name", "nvarchar(128)"), ("table_hashes", "varbinary(max)"),
        ],
        "database_ledger_blocks" => &[
            ("block_id", "bigint"), ("transactions_root_hash", "binary(32)"), ("block_size", "bigint"),
            ("previous_block_hash", "binary(32)"),
        ],
        "ledger_table_history" => &[
            ("object_id", "int"), ("schema_name", "nvarchar(128)"), ("table_name", "nvarchar(128)"),
            ("ledger_view_schema_name", "nvarchar(128)"), ("ledger_view_name", "nvarchar(128)"),
            ("operation_type", "tinyint"), ("operation_type_desc", "nvarchar(60)"),
            ("transaction_id", "bigint"), ("sequence_number", "bigint"),
        ],
        "ledger_column_history" => &[
            ("object_id", "int"), ("column_id", "int"), ("column_name", "nvarchar(128)"),
            ("operation_type", "tinyint"), ("operation_type_desc", "nvarchar(60)"),
            ("transaction_id", "bigint"), ("sequence_number", "bigint"),
        ],
        _ => return None,
    })
}

fn ledger_metadata(catalog: &CatalogManager, db: &str, view: &str, (columns, mut rows): ViewData) -> ViewData {
    use crate::{LedgerGeneratedKind as Generated, LedgerType};
    if !catalog.storage_ref().is_new_format() { return (columns, rows); }
    let tables: std::collections::HashMap<_, _> = catalog.tables_in_db(db)
        .filter(|table| table.ledger.is_some()).map(|table| (table.object_id, table)).collect();
    if tables.is_empty() { return (columns, rows); }
    let views: std::collections::HashMap<_, _> = tables.values().filter_map(|table| {
        let ledger = table.ledger.as_ref()?;
        Some((ledger.ledger_view_id?, ledger))
    }).collect();
    let view_columns: std::collections::HashMap<_, _> = catalog.list_views_in_db(db, None).into_iter()
        .filter(|view| views.contains_key(&view.object_id)).map(|view| (view.object_id, view.columns.len())).collect();
    let indices: std::collections::HashMap<_, _> = columns.iter().enumerate().map(|(i, name)| (name.as_str(), i)).collect();
    for row in &mut rows {
        let SqlValue::I32(id) = row[indices["object_id"]] else { continue };
        let table = tables.get(&id);
        let mut set = |column: &str, value| row[indices[column]] = value;
        match view {
            "tables" => {
                let Some(ledger) = table.and_then(|table| table.ledger.as_ref()) else { continue };
                let (kind, desc) = match ledger.kind {
                    LedgerType::History => (1, "HISTORY_TABLE"),
                    LedgerType::Updatable => (2, "UPDATABLE_LEDGER_TABLE"),
                    LedgerType::AppendOnly => (3, "APPEND_ONLY_LEDGER_TABLE"),
                };
                set("ledger_type", i8v(kind));
                set("ledger_type_desc", s(desc));
                set("ledger_view_id", ledger.ledger_view_id.map_or_else(nul, i32v));
                set("history_table_id", ledger.history_table_id.map_or_else(nul, i32v));
                set("is_dropped_ledger_table", SqlValue::Bool(ledger.dropped));
            }
            "views" => {
                let Some(ledger) = views.get(&id) else { continue };
                set("ledger_view_type", i8v(1));
                set("ledger_view_type_desc", s("LEDGER_VIEW"));
                set("is_dropped_ledger_view", SqlValue::Bool(ledger.dropped));
            }
            "columns" => {
                let SqlValue::I32(column_id) = row[indices["column_id"]] else { continue };
                let index = column_id as usize - 1;
                if let Some(table) = table {
                    let Some(col) = table.columns.get(index) else { continue };
                    let dropped = table.ledger_column_dropped(&col.name);
                    row[indices["is_hidden"]] = SqlValue::Bool(table.column_hidden(&col.name));
                    row[indices["is_dropped_ledger_column"]] = SqlValue::Bool(dropped);
                    if let Some(generated) = table.ledger_generated(&col.name) {
                        let (code, desc) = match generated.kind {
                            Generated::TransactionIdStart => (5, "AS_TRANSACTION_ID_START"),
                            Generated::TransactionIdEnd => (6, "AS_TRANSACTION_ID_END"),
                            Generated::SequenceNumberStart => (7, "AS_SEQUENCE_NUMBER_START"),
                            Generated::SequenceNumberEnd => (8, "AS_SEQUENCE_NUMBER_END"),
                        };
                        row[indices["generated_always_type"]] = i8v(code);
                        row[indices["generated_always_type_desc"]] = s(desc);
                    }
                } else if let Some(total) = view_columns.get(&id) {
                    if let Some(offset) = index.checked_sub(total - 4).filter(|offset| *offset < 4) {
                        row[indices["ledger_view_column_type"]] = i32v(offset as i32 + 1);
                        row[indices["ledger_view_column_type_desc"]] = s(["TRANSACTION_ID", "SEQUENCE_NUMBER", "OPERATION_TYPE", "OPERATION_TYPE_DESC"][offset]);
                    }
                }
            }
            _ => {}
        }
    }
    (columns, rows)
}

/// Appends constant columns (skipping names that already exist) to every row of `view`.
fn with_extra(view: ViewData, extras: Vec<(&'static str, SqlValue)>) -> ViewData {
    let (mut columns, mut rows) = view;
    let extras: Vec<(&'static str, SqlValue)> = extras
        .into_iter()
        .filter(|(n, _)| !columns.iter().any(|c| c.eq_ignore_ascii_case(n)))
        .collect();
    for (n, _) in &extras {
        columns.push((*n).to_string());
    }
    for row in rows.iter_mut() {
        for (_, v) in &extras {
            row.push(v.clone());
        }
    }
    (columns, rows)
}

fn b0() -> SqlValue {
    SqlValue::Bool(false)
}
fn nul() -> SqlValue {
    SqlValue::Null
}
fn i32v(v: i32) -> SqlValue {
    SqlValue::I32(v)
}
fn i8v(v: i8) -> SqlValue {
    SqlValue::I8(v)
}

fn extra_tables() -> Vec<(&'static str, SqlValue)> {
    vec![
        ("lob_data_space_id", i32v(0)),
        ("filestream_data_space_id", nul()),
        ("is_replicated", b0()),
        ("has_opaque_metadata", b0()),
        ("has_unchecked_assembly_data", b0()),
        ("text_in_row_limit", i32v(0)),
        ("large_value_types_out_of_row", b0()),
        ("is_tracked_by_cdc", b0()),
        ("lock_escalation", i8v(0)),
        ("lock_escalation_desc", s("TABLE")),
        ("is_filetable", b0()),
        ("is_published", b0()),
        ("is_schema_published", b0()),
        ("is_merge_published", b0()),
        ("is_sync_tran_subscribed", b0()),
        ("uses_ansi_nulls", SqlValue::Bool(true)),
        ("lock_on_bulk_load", b0()),
        ("durability", i8v(0)),
        ("durability_desc", s("SCHEMA_AND_DATA")),
        ("temporal_type", i8v(0)),
        ("temporal_type_desc", s("NON_TEMPORAL_TABLE")),
        ("history_table_id", nul()),
        ("is_remote_data_archive_enabled", b0()),
        ("history_retention_period", nul()),
        ("history_retention_period_unit", nul()),
        ("history_retention_period_unit_desc", nul()),
        ("is_node", b0()),
        ("is_edge", b0()),
        ("ledger_type", i8v(0)),
        ("ledger_type_desc", s("NON_LEDGER_TABLE")),
        ("ledger_view_id", nul()),
        ("is_dropped_ledger_table", b0()),
    ]
}

fn extra_columns() -> Vec<(&'static str, SqlValue)> {
    vec![
        ("rule_object_id", i32v(0)),
        ("is_sparse", b0()),
        ("is_column_set", b0()),
        ("is_xml_document", b0()),
        ("xml_collection_id", i32v(0)),
        ("is_replicated", b0()),
        ("is_non_sql_subscribed", b0()),
        ("is_merge_published", b0()),
        ("is_dts_replicated", b0()),
        ("generated_always_type", i8v(0)),
        ("generated_always_type_desc", s("NOT_APPLICABLE")),
        ("is_hidden", b0()),
        ("is_masked", b0()),
        // ponytail: colunas lidas pelo SMO como enum precisam de tipo int; com NULL o tipo inferido vira nvarchar
        // e Table.Script()/Create() falham ("deve ser uma base de enum"). Valor 0 = não aplicável.
        ("encryption_type", nul()),
        ("encryption_type_desc", nul()),
        ("encryption_algorithm_name", nul()),
        ("column_encryption_key_id", nul()),
        ("column_encryption_key_database_name", nul()),
        ("graph_type", i32v(0)),
        ("graph_type_desc", nul()),
        ("ledger_view_column_type", nul()),
        ("ledger_view_column_type_desc", nul()),
        ("is_data_deletion_filter_column", nul()),
        ("is_dropped_ledger_column", b0()),
    ]
}

/// SQL Server 2025: `vector_dimensions` / `vector_base_type` / `vector_base_type_desc` de `sys.columns`.
/// O SMO 181 (SSMS 21/22) as consulta sem `IF EXISTS` quando o servidor é 17.x. Só o `float32` existe aqui
/// (`float16` é preview no 2025 e fica fora do escopo).
fn vector_dimensions(type_name: &str) -> Option<i32> {
    // sem alocar: roda para cada coluna de `sys.columns`, que o SMO consulta muito
    let (base, rest) = type_name.trim().split_once('(')?;
    if !base.trim().eq_ignore_ascii_case("vector") {
        return None;
    }
    // `vector(3)` ou `vector(3, float32)`: a dimensão é o primeiro número entre parênteses.
    rest.split(')').next()?.split(',').next()?.trim().parse().ok()
}

/// As 3 colunas `vector_*` de `sys.columns` (NULL nas colunas que não são `vector`).
fn vector_cols(type_name: &str) -> [SqlValue; 3] {
    match vector_dimensions(type_name) {
        Some(d) => [i32v(d), i8v(0), s("float32")],
        None => [nul(), nul(), nul()],
    }
}

fn extra_indexes() -> Vec<(&'static str, SqlValue)> {
    vec![
        ("allow_row_locks", SqlValue::Bool(true)),
        ("allow_page_locks", SqlValue::Bool(true)),
        ("auto_created", b0()),
        ("compression_delay", nul()),
        ("suppress_dup_key_messages", b0()),
        ("optimize_for_sequential_key", b0()),
    ]
}

fn extra_constraint_flags() -> Vec<(&'static str, SqlValue)> {
    vec![
        ("is_ms_shipped", b0()),
        ("is_published", b0()),
        ("is_schema_published", b0()),
    ]
}

fn extra_fk() -> Vec<(&'static str, SqlValue)> {
    let mut v = extra_constraint_flags();
    v.push(("is_system_named", b0()));
    v.push(("is_not_for_replication", b0()));
    v
}

fn extra_check() -> Vec<(&'static str, SqlValue)> {
    let mut v = extra_constraint_flags();
    v.push(("is_not_for_replication", b0()));
    v.push(("parent_column_id", i32v(0)));
    v.push(("uses_database_collation", SqlValue::Bool(true)));
    v
}

fn extra_files() -> Vec<(&'static str, SqlValue)> {
    vec![
        ("file_guid", nul()),
        ("is_media_read_only", b0()),
        ("is_read_only", b0()),
        ("is_sparse", b0()),
        ("is_percent_growth", b0()),
        ("is_name_reserved", b0()),
        ("create_lsn", nul()),
        ("drop_lsn", nul()),
        ("read_only_lsn", nul()),
        ("read_write_lsn", nul()),
        ("differential_base_lsn", nul()),
        ("differential_base_guid", nul()),
        ("differential_base_time", nul()),
        ("redo_start_lsn", nul()),
        ("redo_start_fork_guid", nul()),
        ("redo_target_lsn", nul()),
        ("redo_target_fork_guid", nul()),
        ("backup_lsn", nul()),
    ]
}

/// Column layouts for catalog views that exist only to be queried empty (SMO scripting probes).
fn empty_sys_view(catalog: &CatalogManager, db: &str, vw: &str) -> Option<ViewData> {
    Some(match vw {
        "system_objects" => (sys_objects(catalog, db).0, Vec::new()),
        "system_columns" => (with_extra(sys_columns(catalog, db), extra_columns()).0, Vec::new()),
        "system_sql_modules" => (sys_sql_modules(catalog, db).0, Vec::new()),
        "remote_data_archive_tables" => empty_view(&["object_id", "remote_database_id", "remote_table_name", "filter_predicate"]),
        "spatial_index_tessellations" => empty_view(&["object_id", "index_id", "tessellation_scheme", "bounding_box_xmin", "bounding_box_ymin", "bounding_box_xmax", "bounding_box_ymax", "level_1_grid", "level_1_grid_desc", "level_2_grid", "level_2_grid_desc", "level_3_grid", "level_3_grid_desc", "level_4_grid", "level_4_grid_desc", "cells_per_object"]),
        "filetable_system_defined_objects" => empty_view(&["object_id", "parent_object_id"]),
        "dm_database_encryption_keys" => empty_view(&["database_id", "encryption_state", "create_date", "regenerate_date", "modify_date", "set_date", "opened_date", "key_algorithm", "key_length", "encryptor_thumbprint", "encryptor_type", "percent_complete", "encryption_state_desc", "encryption_scan_state", "encryption_scan_state_desc", "encryption_scan_modify_date"]),
        "change_tracking_tables" => empty_view(&["object_id", "is_track_columns_updated_on", "begin_version", "cleanup_version", "min_valid_version"]),
        "dm_db_index_usage_stats" => empty_view(&["database_id", "object_id", "index_id", "user_seeks", "user_scans", "user_lookups", "user_updates", "last_user_seek", "last_user_scan", "last_user_lookup", "last_user_update", "system_seeks", "system_scans", "system_lookups", "system_updates", "last_system_seek", "last_system_scan", "last_system_lookup", "last_system_update"]),
        "sensitivity_classifications" => empty_view(&["class", "class_desc", "major_id", "minor_id", "label", "label_id", "information_type", "information_type_id", "rank", "rank_desc"]),
        "fulltext_index_columns" => empty_view(&["object_id", "column_id", "type_column_id", "language_id", "statistical_semantics"]),
        "selective_xml_index_paths" => empty_view(&["object_id", "index_id", "path_id", "path", "name", "path_type", "xml_component_id", "xquery_type_description", "is_xquery_type_inferred", "xml_index_type", "xml_index_type_description", "path_type_desc", "is_node", "system_type_id", "user_type_id", "max_length", "precision", "scale", "collation_name", "is_singleton"]),
        "index_resumable_operations" => empty_view(&["object_id", "index_id", "name", "sql_text", "last_max_dop_used", "partition_number", "state", "state_desc", "start_time", "last_pause_time", "total_execution_time", "percent_complete", "page_count"]),
        "xml_index_paths" => empty_view(&["object_id", "index_id", "path_id", "path", "name"]),
        "hash_indexes" => (with_extra(sys_indexes(catalog, db), vec![("bucket_count", i32v(0))]).0, Vec::new()),
        "database_scoped_credentials" => empty_view(&["name", "principal_id", "credential_id", "credential_identity", "create_date", "modify_date", "target_type", "target_id"]),
        "dm_os_tasks" => empty_view(&["task_address", "task_state", "context_switches_count", "pending_io_count", "pending_io_byte_count", "pending_io_byte_average", "scheduler_id", "session_id", "exec_context_id", "request_id", "worker_address", "host_address", "parent_task_address"]),
        "dm_os_ring_buffers" => empty_view(&["ring_buffer_address", "ring_buffer_type", "timestamp", "record"]),
        // CAT: probes do SMO (Procedure.Script, Scripter, EnumLocks, Activity Monitor).
        "numbered_procedures" => empty_view(&["object_id", "procedure_number", "definition"]),
        "assembly_references" => empty_view(&["assembly_id", "referenced_assembly_id"]), // CAT2
        "sql_expression_dependencies" => empty_view(&["referencing_id", "referencing_minor_id", "referencing_class", "referencing_class_desc", "is_schema_bound_reference", "referenced_class", "referenced_class_desc", "referenced_server_name", "referenced_database_name", "referenced_schema_name", "referenced_entity_name", "referenced_id", "referenced_minor_id", "is_caller_dependent", "is_ambiguous"]),
        "system_parameters" => (sys_parameters(catalog, db).0, Vec::new()),
        "dm_tran_active_transactions" => empty_view(&["transaction_id", "name", "transaction_begin_time", "transaction_type", "transaction_uow", "transaction_state", "transaction_status", "transaction_status2", "dtc_state", "dtc_status", "dtc_isolation_level", "filestream_transaction_id"]),
        "dm_tran_session_transactions" => empty_view(&["session_id", "transaction_id", "transaction_descriptor", "enlist_count", "is_user_transaction", "is_local", "is_enlisted", "is_bound", "open_transaction_count"]),
        "dm_os_memory_clerks" => empty_view(&["memory_clerk_address", "type", "name", "memory_node_id", "pages_kb", "virtual_memory_reserved_kb", "virtual_memory_committed_kb", "awe_allocated_kb", "shared_memory_reserved_kb", "shared_memory_committed_kb", "page_size_bytes", "page_allocator_address", "host_address", "creation_options", "parent_memory_clerk_address"]),
        "dm_exec_cached_plans" => empty_view(&["bucketid", "refcounts", "usecounts", "size_in_bytes", "memory_object_address", "cacheobjtype", "objtype", "plan_handle", "pool_id", "parent_plan_handle"]),
        "dm_db_missing_index_details" => empty_view(&["index_handle", "database_id", "object_id", "equality_columns", "inequality_columns", "included_columns", "statement"]),
        "dm_os_sys_memory" => (
            cols(&["total_physical_memory_kb", "available_physical_memory_kb", "total_page_file_kb", "available_page_file_kb", "system_cache_kb", "kernel_paged_pool_kb", "kernel_nonpaged_pool_kb", "system_high_memory_signal_state", "system_low_memory_signal_state", "system_memory_state_desc"]),
            vec![vec![SqlValue::I64(8 * 1024 * 1024), SqlValue::I64(4 * 1024 * 1024), SqlValue::I64(16 * 1024 * 1024), SqlValue::I64(8 * 1024 * 1024), SqlValue::I64(1024 * 1024), SqlValue::I64(100_000), SqlValue::I64(100_000), SqlValue::Bool(true), SqlValue::Bool(false), s("Available physical memory is high")]],
        ),
        "dm_os_process_memory" => (
            cols(&["physical_memory_in_use_kb", "large_page_allocations_kb", "locked_page_allocations_kb", "total_virtual_address_space_kb", "virtual_address_space_reserved_kb", "virtual_address_space_committed_kb", "virtual_address_space_available_kb", "page_fault_count", "memory_utilization_percentage", "available_commit_limit_kb", "process_physical_memory_low", "process_virtual_memory_low"]),
            vec![vec![SqlValue::I64(200_000), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(137_438_953_344), SqlValue::I64(1_000_000), SqlValue::I64(400_000), SqlValue::I64(137_000_000_000), SqlValue::I64(0), i32v(100), SqlValue::I64(8 * 1024 * 1024), b0(), b0()]],
        ),
        "dm_db_file_space_usage" => (
            cols(&["database_id", "file_id", "filegroup_id", "total_page_count", "allocated_extent_page_count", "unallocated_extent_page_count", "version_store_reserved_page_count", "user_object_reserved_page_count", "internal_object_reserved_page_count", "mixed_extent_page_count", "modified_extent_page_count"]),
            vec![vec![SqlValue::I16(1), SqlValue::I16(1), SqlValue::I16(1), SqlValue::I64(1024), SqlValue::I64(256), SqlValue::I64(768), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0)]],
        ),
        "dm_io_virtual_file_stats" => {
            let mut rows = Vec::new();
            for d in catalog.list_databases() {
                for fid in 1..=2i32 {
                    rows.push(vec![i32v(d.database_id), i32v(fid), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(8_388_608), SqlValue::Bytes(vec![0; 8])]);
                }
            }
            (cols(&["database_id", "file_id", "sample_ms", "num_of_reads", "num_of_bytes_read", "io_stall_read_ms", "num_of_writes", "num_of_bytes_written", "io_stall_write_ms", "io_stall", "size_on_disk_bytes", "file_handle"]), rows)
        }
        "extended_properties" => sys_extended_properties(catalog, db),
        "spt_values" => sys_spt_values(),
        "sysforeignkeys" => sys_sysforeignkeys(catalog, db),
        "sysconstraints" => sys_sysconstraints(catalog, db),
        "sysindexkeys" => sys_sysindexkeys(catalog, db),
        "sysreferences" => empty_view(&["constid", "fkeyid", "rkeyid", "rkeyindid", "keycnt", "forkeys", "refkeys", "fkeydbid", "rkeydbid", "fkey1", "rkey1"]),
        "sysdepends" => empty_view(&["id", "depid", "number", "depnumber", "status", "deptype", "depdbid", "depsiduid", "columns", "depnumber2"]),
        "sysmembers" => empty_view(&["memberuid", "groupuid"]),
        _ => return None,
    })
}

fn sys_dm_os_wait_stats() -> ViewData {
    let columns = cols(&["wait_type", "waiting_tasks_count", "wait_time_ms", "max_wait_time_ms", "signal_wait_time_ms"]);
    let rows = ["SOS_SCHEDULER_YIELD", "PAGEIOLATCH_SH", "WRITELOG", "LCK_M_S", "ASYNC_NETWORK_IO"]
        .iter()
        .map(|w| vec![s(*w), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0)])
        .collect();
    (columns, rows)
}

fn sys_dm_os_performance_counters() -> ViewData {
    let columns = cols(&["object_name", "counter_name", "instance_name", "cntr_value", "cntr_type"]);
    let rows = [
        ("SQLServer:General Statistics", "User Connections", "", 272696320),
        ("SQLServer:SQL Statistics", "Batch Requests/sec", "", 272696576),
        ("SQLServer:Databases", "Data File(s) Size (KB)", "_Total", 65792),
        ("SQLServer:Databases", "Log File(s) Size (KB)", "_Total", 65792),
        ("SQLServer:Buffer Manager", "Page life expectancy", "", 65792),
        ("SQLServer:Memory Manager", "Total Server Memory (KB)", "", 65792),
        ("SQLServer:Memory Manager", "Target Server Memory (KB)", "", 65792),
    ]
    .iter()
    .map(|(o, c, i, t)| vec![s(*o), s(*c), s(*i), SqlValue::I64(0), SqlValue::I32(*t)])
    .collect();
    (columns, rows)
}

fn sys_dm_os_schedulers() -> ViewData {
    let columns = cols(&["scheduler_address", "parent_node_id", "scheduler_id", "cpu_id", "status", "is_online", "is_idle", "preemptive_switches_count", "context_switches_count", "idle_switches_count", "current_tasks_count", "runnable_tasks_count", "current_workers_count", "active_workers_count", "work_queue_count", "pending_disk_io_count", "load_factor", "yield_count", "last_timer_activity", "failed_to_create_worker", "active_worker_address", "memory_object_address", "task_memory_object_address", "quantum_length_us", "total_cpu_usage_ms", "total_scheduler_delay_ms"]);
    let rows = vec![vec![
        SqlValue::Bytes(vec![0; 8]), i32v(0), i32v(0), SqlValue::I16(0), s("VISIBLE ONLINE"), SqlValue::Bool(true), SqlValue::Bool(true),
        i32v(0), i32v(0), i32v(0), i32v(1), i32v(0), i32v(1), i32v(1), i32v(0), i32v(0), i32v(0), i32v(0),
        SqlValue::I64(0), SqlValue::Bool(false), SqlValue::Bytes(vec![0; 8]), SqlValue::Bytes(vec![0; 8]), SqlValue::Bytes(vec![0; 8]),
        i32v(4000), SqlValue::I64(0), SqlValue::I64(0),
    ]];
    (columns, rows)
}

/// `sys.fn_helpcollations()` rows.
fn fn_helpcollations() -> ViewData {
    let columns = cols(&["name", "description"]);
    let rows = [
        ("SQL_Latin1_General_CP1_CI_AS", "Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 52 on Code Page 1252 for non-Unicode Data"),
        ("SQL_Latin1_General_CP1_CS_AS", "Latin1-General, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 51 on Code Page 1252 for non-Unicode Data"),
        ("Latin1_General_CI_AS", "Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
        ("Latin1_General_CS_AS", "Latin1-General, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
        ("Latin1_General_BIN", "Latin1-General, binary sort"),
        ("Latin1_General_100_CI_AS", "Latin1-General-100, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
    ]
    .iter()
    .map(|(n, d)| vec![s(*n), s(*d)])
    .collect();
    (columns, rows)
}

/// Hierarquia publicada por `sys.fn_builtin_permissions` no SQL Server 2025.
fn fn_builtin_permissions() -> ViewData {
    let columns = cols(&[
        "class_desc", "permission_name", "type", "covering_permission_name",
        "parent_class_desc", "parent_covering_permission_name",
    ]);
    let rows = include_str!("builtin_permissions.txt")
        .lines()
        .map(|line| line.split('|').map(|value| {
            if value.is_empty() { SqlValue::Null } else { s(value) }
        }).collect())
        .collect();
    (columns, rows)
}

/// Table-valued system functions with fixed (empty or static) results; `None` if `name` is not one.
pub fn query_system_tvf(name: &str) -> Option<ViewData> {
    match name.to_ascii_lowercase().as_str() {
        "fn_builtin_permissions" => Some(fn_builtin_permissions()),
        "fn_helpcollations" => Some(fn_helpcollations()),
        "fn_listextendedproperty" => Some(empty_view(&["objtype", "objname", "name", "value"])),
        // CAT2 ponytail: sem rastreio de dependências (texto de views/procs não é analisado): sempre vazio.
        "dm_sql_referencing_entities" => Some(empty_view(&["referencing_schema_name", "referencing_entity_name", "referencing_id", "referencing_class", "referencing_class_desc", "is_caller_dependent"])),
        "fn_my_permissions" => Some((
            cols(&["entity_name", "subentity_name", "permission_name"]),
            ["CONNECT", "SELECT", "INSERT", "UPDATE", "DELETE", "EXECUTE", "CREATE TABLE", "VIEW DEFINITION"]
                .iter()
                .map(|p| vec![s("database"), s(""), s(*p)])
                .collect(),
        )),
        "dm_os_volume_stats" => Some((
            cols(&["database_id", "file_id", "volume_mount_point", "volume_id", "logical_volume_name", "file_system_type", "total_bytes", "available_bytes", "supports_compression", "supports_alternate_streams", "supports_sparse_files", "is_read_only", "is_compressed"]),
            vec![vec![i32v(1), i32v(1), s("C:\\"), s("C:\\"), s(""), s("NTFS"), SqlValue::I64(500_000_000_000), SqlValue::I64(100_000_000_000), b0(), b0(), b0(), b0(), b0()]],
        )),
        // CAT: dm_io_virtual_file_stats(db_id, file_id) como função (sem acesso ao catálogo aqui: bancos de sistema + 1 arquivo de dados/log).
        "dm_io_virtual_file_stats" => Some((
            cols(&["database_id", "file_id", "sample_ms", "num_of_reads", "num_of_bytes_read", "io_stall_read_ms", "num_of_writes", "num_of_bytes_written", "io_stall_write_ms", "io_stall", "size_on_disk_bytes", "file_handle"]),
            (1..=4)
                .flat_map(|d| (1..=2).map(move |f| vec![i32v(d), i32v(f), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(0), SqlValue::I64(8_388_608), SqlValue::Bytes(vec![0; 8])]))
                .collect(),
        )),
        "dm_exec_sql_text" | "dm_exec_query_plan" | "dm_exec_input_buffer" => Some(empty_view(&["dbid", "objectid", "number", "encrypted", "text"])),
        "dm_db_index_physical_stats" => Some(empty_view(&["database_id", "object_id", "index_id", "partition_number", "index_type_desc", "alloc_unit_type_desc", "index_depth", "index_level", "avg_fragmentation_in_percent", "fragment_count", "avg_fragment_size_in_pages", "page_count", "avg_page_space_used_in_percent", "record_count"])),
        _ => None,
    }
}

fn query_system_view_raw(
    catalog: &CatalogManager,
    db: &str,
    schema: &str,
    view: &str,
    count: &dyn Fn(&str) -> i64,
) -> Option<(Vec<String>, Vec<Vec<SqlValue>>)> {
    let sc = schema.trim().to_ascii_lowercase();
    let vw = view.trim().to_ascii_lowercase();

    if sc == "sys" {
        if let Some(v) = empty_sys_view(catalog, db, &vw) {
            return Some(v);
        }
    }

    match (sc.as_str(), vw.as_str()) {
        ("sys", "dm_os_wait_stats") => Some(sys_dm_os_wait_stats()),
        ("sys", "dm_os_performance_counters") => Some(sys_dm_os_performance_counters()),
        ("sys", "dm_os_schedulers") => Some(sys_dm_os_schedulers()),
        ("information_schema", "parameters") => Some(info_schema_parameters(catalog, db)),
        ("information_schema", "constraint_table_usage") => Some(info_schema_constraint_table_usage(catalog, db)),
        // ponytail: sem rastreio de dependências entre views/tabelas; devolvem vazio (sem erro 208).
        ("information_schema", "view_table_usage") => Some(empty_view(&["VIEW_CATALOG", "VIEW_SCHEMA", "VIEW_NAME", "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME"])),
        ("information_schema", "view_column_usage") => Some(empty_view(&["VIEW_CATALOG", "VIEW_SCHEMA", "VIEW_NAME", "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "COLUMN_NAME"])),
        ("information_schema", "domains") => Some(empty_view(&["DOMAIN_CATALOG", "DOMAIN_SCHEMA", "DOMAIN_NAME", "DATA_TYPE", "CHARACTER_MAXIMUM_LENGTH", "CHARACTER_OCTET_LENGTH", "COLLATION_CATALOG", "COLLATION_SCHEMA", "COLLATION_NAME", "NUMERIC_PRECISION", "NUMERIC_PRECISION_RADIX", "NUMERIC_SCALE", "DATETIME_PRECISION", "DOMAIN_DEFAULT"])),
        ("information_schema", "column_domain_usage") => Some(empty_view(&["DOMAIN_CATALOG", "DOMAIN_SCHEMA", "DOMAIN_NAME", "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "COLUMN_NAME"])),
        ("information_schema", "routine_columns") => Some(empty_view(&["TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "COLUMN_NAME", "ORDINAL_POSITION", "COLUMN_DEFAULT", "IS_NULLABLE", "DATA_TYPE", "CHARACTER_MAXIMUM_LENGTH", "NUMERIC_PRECISION", "NUMERIC_SCALE"])),
        ("information_schema", "key_column_usage") => Some(info_schema_key_column_usage(catalog, db)),
        ("information_schema", "referential_constraints") => Some(info_schema_referential_constraints(catalog, db)),
        ("information_schema", "check_constraints") => Some(info_schema_check_constraints(catalog, db)),
        ("information_schema", "constraint_column_usage") => Some(info_schema_constraint_column_usage(catalog, db)),
        ("sys", "stats") => Some(sys_stats(catalog, db)),
        ("sys", "stats_columns") => Some(sys_stats_columns(catalog, db)),
        ("sys", "allocation_units") => Some(sys_allocation_units(catalog, db)),
        ("sys", "sysindexes") => Some(sys_sysindexes(catalog, db, count)),
        ("sys", "databases") => Some(sys_databases(catalog)),
        ("sys", "schemas") => Some(sys_schemas(catalog, db)),
        ("sys", "objects") | ("sys", "all_objects") => Some(sys_objects(catalog, db)),
        ("sys", "tables") => Some(ledger_metadata(catalog, db, "tables", with_extra(sys_tables(catalog, db), extra_tables()))),
        ("sys", "columns") | ("sys", "all_columns") => Some(ledger_metadata(catalog, db, "columns", with_extra(sys_columns(catalog, db), extra_columns()))),
        ("sys", "types") => Some(sys_types(catalog, db)),
        ("sys", "indexes") => Some(with_extra(sys_indexes(catalog, db), extra_indexes())),
        ("sys", "index_columns") => Some(with_extra(sys_index_columns(catalog, db), vec![("column_store_order_ordinal", i8v(0))])),
        ("sys", "foreign_keys") => Some(with_extra(sys_foreign_keys(catalog, db), extra_fk())),
        ("sys", "key_constraints") => {
            let mut e = extra_constraint_flags();
            e.push(("is_enforced", SqlValue::Bool(true)));
            Some(with_extra(sys_key_constraints(catalog, db), e))
        }
        ("sys", "default_constraints") => Some(with_extra(sys_default_constraints(catalog, db), extra_constraint_flags())),
        ("sys", "check_constraints") => Some(with_extra(sys_check_constraints(catalog, db), extra_check())),
        ("sys", "sql_modules") | ("sys", "all_sql_modules") => Some(with_extra(
            sys_sql_modules(catalog, db),
            vec![("uses_native_compilation", b0()), ("is_inlineable", b0()), ("inline_type", b0())],
        )),
        ("sys", "procedures") => Some(with_extra(
            sys_procedures(catalog, db),
            vec![("is_published", b0()), ("is_schema_published", b0()), ("is_repl_serializable_only", b0()), ("skips_repl_constraints", b0())],
        )),
        ("sys", "views") | ("sys", "all_views") => Some(ledger_metadata(catalog, db, "views", with_extra(
            sys_views(catalog, db),
            vec![("is_published", b0()), ("is_schema_published", b0()), ("has_opaque_metadata", b0()), ("has_unchecked_assembly_data", b0()), ("is_date_correlation_view", b0()), ("is_tracked_by_cdc", b0()), ("ledger_view_type", i8v(0)), ("ledger_view_type_desc", s("NON_LEDGER_VIEW")), ("is_dropped_ledger_view", b0())],
        ))),
        ("sys", "triggers") => Some(sys_triggers(catalog, db)),
        ("sys", "trigger_events") => Some(sys_trigger_events(catalog, db)),
        ("sys", "sequences") => Some(sys_sequences(catalog, db)),
        ("sys", "synonyms") => Some(sys_synonyms(catalog, db)),
        ("sys", "assembly_types") => Some(sys_assembly_types(catalog, db)),
        // CAT2: table types (`CREATE TYPE x AS TABLE`) with their internal table object id.
        ("sys", "table_types") => Some((
            cols(&[
                "name", "system_type_id", "user_type_id", "schema_id", "principal_id", "max_length", "precision", "scale",
                "collation_name", "is_nullable", "is_user_defined", "is_assembly_type", "default_object_id", "rule_object_id",
                "is_table_type", "type_table_object_id", "is_memory_optimized",
            ]),
            catalog
                .list_user_types_in_db(db)
                .into_iter()
                .filter(|t| t.is_table_type)
                .map(|t| {
                    vec![
                        s(t.name.clone()),
                        i32v(243),
                        i32v(t.object_id),
                        i32v(schema_id_of(catalog, db, &t.schema)),
                        SqlValue::Null,
                        SqlValue::I16(-1),
                        SqlValue::I16(0),
                        SqlValue::I16(0),
                        SqlValue::Null,
                        SqlValue::Bool(true),
                        SqlValue::Bool(true),
                        SqlValue::Bool(false),
                        i32v(0),
                        i32v(0),
                        SqlValue::Bool(true),
                        i32v(t.table_object_id),
                        SqlValue::Bool(false),
                    ]
                })
                .collect(),
        )),
        ("sys", "master_files") => Some(with_extra(sys_master_files(catalog), extra_files())),
        ("sys", "database_files") => Some(with_extra(sys_database_files(catalog, db), {
            let mut e = extra_files();
            e.push(("data_space_id", i32v(1)));
            e
        })),
        ("sys", "endpoints") => Some(sys_endpoints(catalog)),
        ("sys", "tcp_endpoints") => Some(sys_tcp_endpoints(catalog)),
        ("sys", "service_broker_endpoints") => Some(sys_broker_endpoint(catalog)),
        ("sys", "database_mirroring_endpoints") => Some(sys_database_mirroring_endpoints()),
        ("sys", "database_mirroring") => Some(sys_database_mirroring(catalog)),
        ("sys", "database_recovery_status") => Some(sys_database_recovery_status(catalog)),
        ("sys", "database_filestream_options") => Some(empty_view(&["database_id", "non_transacted_access", "non_transacted_access_desc", "directory_name"])),
        ("dbo", "syspolicy_system_health_state") => Some(empty_view(&["health_state_id", "policy_id", "last_run_date", "target_query_expression_with_id", "target_query_expression", "result"])),
        // Gerenciamento por política desligado, com os valores de fábrica do SQL Server 2019 e 2025.
        ("dbo", "syspolicy_configuration") if db.eq_ignore_ascii_case("msdb") => Some((cols(&["name", "current_value"]),
            ["Enabled", "HistoryRetentionInDays", "LogOnSuccess"].map(|name| vec![s(name), i32v(0)]).to_vec())),
        ("dbo", "sysjobs_view") => Some(empty_view(&[
            "job_id",
            "originating_server_id",
            "name",
            "enabled",
            "description",
            "start_step_id",
            "category_id",
            "owner_sid",
            "notify_level_eventlog",
            "notify_level_email",
            "notify_level_netsend",
            "notify_level_page",
            "notify_email_operator_id",
            "notify_netsend_operator_id",
            "notify_page_operator_id",
            "delete_level",
            "date_created",
            "date_modified",
            "version_number",
        ])),
        ("sys", "servers") => Some(sys_servers()),
        ("sys", "linked_logins") => Some(empty_view(&["server_id", "local_principal_id", "uses_self_credential", "remote_name", "modify_date"])),
        ("sys", "availability_groups" | "availability_replicas" | "availability_databases_cluster" | "availability_group_listeners"
            | "availability_group_listener_ip_addresses" | "availability_read_only_routing_lists"
            | "dm_hadr_availability_group_states" | "dm_hadr_availability_replica_states" | "dm_hadr_availability_replica_cluster_states"
            | "dm_hadr_database_replica_states" | "dm_hadr_cluster" | "dm_hadr_cluster_members") =>
            hadr_columns(&vw).map(|columns| (columns.iter().map(|(name, _)| (*name).into()).collect(), Vec::new())),
        ("sys", "dm_hadr_cluster_networks") => Some(empty_view(&["member_name", "network_subnet_ip", "network_subnet_ipv4_mask", "network_subnet_prefix_length", "is_public", "is_ipv4"])),
        ("sys", "dm_os_cluster_nodes") => Some(empty_view(&["NodeName", "status", "status_description", "is_current_owner"])),
        ("sys", "dm_server_services") => Some(empty_view(&["servicename", "startup_type", "startup_type_desc", "status", "status_desc", "process_id", "last_startup_time", "service_account", "filename", "is_clustered", "cluster_nodename"])),
        ("sys", "dm_server_registry") => Some(empty_view(&["registry_key", "value_name", "value_data"])),
        ("sys", "dm_db_persisted_sku_features") => Some(empty_view(&["feature_name", "feature_id"])),
        ("sys", "dm_db_partition_stats") => Some(sys_dm_db_partition_stats(catalog, db, count)),
        ("sys", "partitions") => Some(sys_partitions(catalog, db, count)),
        ("sys", "internal_tables") => Some(empty_view(&["name", "object_id", "principal_id", "schema_id", "parent_object_id", "type", "type_desc", "internal_type", "internal_type_desc", "parent_id", "parent_minor_id"])),
        ("sys", "filetables") => Some(empty_view(&["object_id", "is_enabled", "directory_name", "filename_collation_id", "filename_collation_name"])),
        ("sys", "external_tables") => Some(empty_view(&["name", "object_id", "principal_id", "schema_id", "parent_object_id", "type", "type_desc", "data_source_id", "file_format_id", "location", "reject_type", "reject_value", "reject_sample_value", "sharding_col_id", "distribution_type", "remote_schema_name", "remote_object_name"])),
        ("sys", "external_data_sources") => Some(empty_view(&["data_source_id", "name", "location", "type_desc", "type", "resource_manager_location", "credential_id", "database_name", "shard_map_name"])),
        ("sys", "external_file_formats") => Some(empty_view(&["file_format_id", "name", "format_type", "field_terminator", "string_delimiter", "date_format", "use_type_default", "serde_method", "row_format", "encoding", "data_compression"])),
        ("sys", "periods") => Some(empty_view(&["name", "period_type", "period_type_desc", "object_id", "start_column_id", "end_column_id"])),
        ("sys", "server_triggers") => Some(empty_view(&["name", "object_id", "parent_class", "parent_class_desc", "parent_id", "type", "type_desc", "create_date", "modify_date", "is_ms_shipped", "is_disabled"])),
        ("sys", "server_assembly_modules") => Some(empty_view(&["object_id", "assembly_id", "assembly_class", "assembly_method", "execute_as_principal_id"])),
        ("sys", "server_sql_modules") => Some(empty_view(&["object_id", "definition", "uses_ansi_nulls", "uses_quoted_identifier", "is_schema_bound", "uses_database_collation", "is_recompiled", "null_on_null_input", "execute_as_principal_id"])),
        ("sys", "server_audits") => Some(empty_view(&["audit_id", "name", "audit_guid", "create_date", "modify_date", "principal_id", "type", "type_desc", "on_failure", "on_failure_desc", "is_state_enabled"])),
        ("sys", "server_audit_specifications") => Some(empty_view(&["server_specification_id", "name", "create_date", "modify_date", "audit_guid", "is_state_enabled"])),
        ("sys", "database_audit_specifications") => Some(empty_view(&["database_specification_id", "name", "create_date", "modify_date", "audit_guid", "is_state_enabled"])),
        ("sys", "cryptographic_providers") => Some(empty_view(&["provider_id", "name", "guid", "version", "dll_path", "is_enabled"])),
        ("sys", "key_encryptions") => Some(empty_view(&["key_id", "thumbprint", "crypt_type", "crypt_type_desc", "crypt_property"])),
        ("sys", "openkeys") => Some(empty_view(&["database_id", "database_name", "key_id", "key_name", "key_guid", "opened_date", "status"])),
        ("sys", "column_master_keys") => Some(empty_view(&["name", "column_master_key_id", "create_date", "modify_date", "key_store_provider_name", "key_path"])),
        ("sys", "column_encryption_keys") => Some(empty_view(&["name", "column_encryption_key_id", "create_date", "modify_date"])),
        ("sys", "security_policies") => Some(empty_view(&["name", "object_id", "principal_id", "schema_id", "parent_object_id", "type", "type_desc", "create_date", "modify_date", "is_ms_shipped", "is_enabled", "is_not_for_replication", "uses_database_collation", "is_schema_bound"])),
        ("sys", "security_predicates") => Some(empty_view(&["object_id", "security_predicate_id", "target_object_id", "predicate_definition", "predicate_type", "predicate_type_desc", "operation", "operation_desc"])),
        ("sys", "masked_columns") => Some(empty_view(&["object_id", "name", "column_id", "is_masked", "masking_function"])),
        ("sys", "database_query_store_options") => Some(empty_view(&["desired_state", "desired_state_desc", "actual_state", "actual_state_desc", "readonly_reason", "current_storage_size_mb", "flush_interval_seconds", "interval_length_minutes", "max_storage_size_mb", "stale_query_threshold_days", "max_plans_per_query", "query_capture_mode", "query_capture_mode_desc", "capture_policy_execution_count", "capture_policy_total_compile_cpu_time_ms", "capture_policy_total_execution_cpu_time_ms", "capture_policy_stale_threshold_hours", "size_based_cleanup_mode", "size_based_cleanup_mode_desc", "wait_stats_capture_mode", "wait_stats_capture_mode_desc", "actual_state_additional_info"])),
        ("sys", "fulltext_stoplists") => Some(empty_view(&["stoplist_id", "name", "create_date", "modify_date", "principal_id"])),
        ("sys", "registered_search_property_lists") => Some(empty_view(&["property_list_id", "name", "create_date", "modify_date", "principal_id"])),
        ("sys", "assemblies") => Some(empty_view(&["name", "principal_id", "assembly_id", "clr_name", "permission_set", "permission_set_desc", "is_visible", "create_date", "modify_date", "is_user_defined"])),
        ("sys", "assembly_files") => Some(empty_view(&["assembly_id", "name", "file_id", "content"])),
        ("sys", "trusted_assemblies") => Some(empty_view(&["hash", "description", "create_date", "created_by"])),
        ("sys", "assembly_modules") => Some(empty_view(&["object_id", "assembly_id", "assembly_class", "assembly_method", "null_on_null_input", "execute_as_principal_id"])),
        ("sys", "service_queues" | "services" | "service_contracts" | "service_message_types" | "routes" | "remote_service_bindings"
            | "service_contract_message_usages" | "service_contract_usages" | "service_queue_usages") => Some(broker_objects(catalog, db, &vw)),
        ("sys", "conversation_endpoints" | "conversation_groups" | "transmission_queue") => Some(broker_conversation_view(&vw, Vec::new())),
        ("sys", "dm_broker_activated_tasks") => Some(empty_view(&["spid", "database_id", "queue_id", "procedure_name", "execute_as"])),
        ("sys", "dm_broker_queue_monitors") => Some(empty_view(&["database_id", "queue_id", "state", "last_empty_rowset_time", "last_activated_time", "tasks_waiting"])),
        ("sys", "dm_broker_connections") => Some(empty_view(&["connection_id", "state", "state_desc", "connect_time", "authentication_method", "is_accept"])),
        ("sys", "plan_guides") => Some(empty_view(&["plan_guide_id", "name", "create_date", "modify_date", "is_disabled", "query_text", "scope_type", "scope_type_desc", "scope_object_id", "scope_batch", "parameters", "hints"])),
        ("sys", "resource_governor_configuration") => Some(empty_view(&["classifier_function_id", "is_enabled"])),
        ("sys", "resource_governor_resource_pools") => Some(empty_view(&["pool_id", "name", "min_cpu_percent", "max_cpu_percent", "min_memory_percent", "max_memory_percent", "cap_cpu_percent"])),
        ("sys", "resource_governor_workload_groups") => Some(empty_view(&["group_id", "name", "importance", "request_max_memory_grant_percent", "request_max_cpu_time_sec", "request_memory_grant_timeout_sec", "max_dop", "group_max_requests", "pool_id"])),
        ("sys", "server_event_sessions") => Some(empty_view(&["event_session_id", "name", "event_retention_mode", "event_retention_mode_desc", "max_dispatch_latency", "max_memory", "max_event_size", "memory_partition_mode", "memory_partition_mode_desc", "track_causality", "startup_state"])),
        ("sys", "database_event_sessions") => Some(empty_view(&["event_session_id", "name", "event_retention_mode", "event_retention_mode_desc", "max_dispatch_latency", "max_memory", "max_event_size", "memory_partition_mode", "memory_partition_mode_desc", "track_causality", "startup_state"])),
        ("sys", "backup_devices") => Some(empty_view(&["name", "type", "type_desc", "physical_name"])),
        ("sys", "syslanguages") => Some(sys_syslanguages()),
        ("sys", "syscharsets") => Some(empty_view(&["type", "id", "csid", "status", "name", "description"])),
        ("sys", "syscomments") => Some(sys_syscomments(catalog, db)),
        ("sys", "sysfiles") => Some(sys_sysfiles(catalog, db)),
        ("sys", "sysfilegroups") => Some((cols(&["groupid", "allocpolicy", "status", "groupname"]), vec![vec![SqlValue::I16(1), SqlValue::I16(0), i32v(16), s("PRIMARY")]])),
        ("sys", "systypes") => Some(sys_systypes(catalog, db)),
        ("sys", "system_views") => Some(sys_system_views()),
        ("sys", "parameters") | ("sys", "all_parameters") => Some(with_extra(sys_parameters(catalog, db), vec![("xml_collection_id", i32v(0))])), // CAT2
        ("sys", "computed_columns") => Some(sys_computed_columns(catalog, db)),
        ("sys", "identity_columns") => Some(sys_identity_columns(catalog, db)),
        ("sys", "foreign_key_columns") => Some(sys_foreign_key_columns(catalog, db)),
        ("sys", "filegroups") => Some(sys_filegroups()),
        ("sys", "data_spaces") => Some(sys_data_spaces()),
        ("sys", "extended_properties") => Some(empty_view(&["class", "class_desc", "major_id", "minor_id", "name", "value"])),
        ("sys", "partition_schemes") => Some(empty_view(&["name", "data_space_id", "type", "type_desc", "is_default", "is_system", "function_id"])),
        ("sys", "partition_functions") => Some(empty_view(&["name", "function_id", "type", "type_desc", "fanout", "boundary_value_on_right", "is_system", "create_date", "modify_date"])),
        ("sys", "partition_range_values") => Some(empty_view(&["function_id", "boundary_id", "parameter_id", "value"])),
        ("sys", "partition_parameters") => Some(empty_view(&["function_id", "parameter_id", "system_type_id", "max_length", "precision", "scale", "collation_name", "user_type_id"])),
        ("sys", "destination_data_spaces") => Some(empty_view(&["partition_scheme_id", "destination_id", "data_space_id"])),
        ("sys", "xml_schema_collections") => Some(empty_view(&["xml_collection_id", "schema_id", "principal_id", "name", "create_date", "modify_date"])),
        ("sys", "xml_indexes") => Some(empty_view(&["object_id", "name", "index_id", "type", "type_desc", "using_xml_index_id", "secondary_type", "secondary_type_desc"])),
        ("sys", "spatial_indexes") => Some(empty_view(&["object_id", "name", "index_id", "type", "type_desc", "spatial_index_type", "spatial_index_type_desc"])),
        ("sys", "fulltext_indexes") => Some(empty_view(&["object_id", "unique_index_id", "fulltext_catalog_id", "is_enabled", "change_tracking_state", "change_tracking_state_desc"])),
        ("sys", "fulltext_catalogs") => Some(empty_view(&["fulltext_catalog_id", "name", "path", "is_default", "is_accent_sensitivity_on", "data_space_id", "file_id", "principal_id", "is_importing"])),
        ("sys", "sysfulltextcatalogs") => Some(empty_view(&["ftcatid", "name", "status", "path"])),
        // Não há tabela de grafo; o Transfer do SMO consulta as duas.
        ("sys", "edge_constraints") => Some(empty_view(&["name", "object_id", "principal_id", "schema_id", "parent_object_id", "type", "type_desc", "create_date", "modify_date",
            "is_ms_shipped", "is_published", "is_schema_published", "is_disabled", "is_not_trusted", "is_system_named", "delete_referential_action", "delete_referential_action_desc"])),
        ("sys", "edge_constraint_clauses") => Some(empty_view(&["object_id", "clause_number", "from_object_id", "to_object_id"])),
        ("sys", "fulltext_languages") => Some((cols(&["lcid", "name"]), vec![vec![SqlValue::I32(1033), s("English")]])),
        ("sys", "change_tracking_databases") => Some(empty_view(&["database_id", "is_auto_cleanup_on", "retention_period", "retention_period_units", "retention_period_units_desc"])),
        ("sys", "database_scoped_configurations") => Some(empty_view(&["configuration_id", "name", "value", "value_for_secondary", "is_value_default"])),
        ("sys", "dm_os_windows_info") => Some(sys_dm_os_windows_info()),
        ("sys", "sysdatabases") => Some(sys_sysdatabases(catalog)),
        ("sys", "sysobjects") => Some(with_extra(
            sys_sysobjects(catalog, db),
            vec![
                ("info", SqlValue::I16(0)),
                ("status", i32v(0)),
                ("base_schema_ver", i32v(0)),
                ("replinfo", i32v(0)),
                ("parent_obj", i32v(0)),
                ("ftcatid", SqlValue::I16(0)),
                ("schema_ver", i32v(0)),
                ("stats_schema_ver", i32v(0)),
                ("userstat", SqlValue::I16(0)),
                ("sysstat", SqlValue::I16(0)),
                ("indexdel", SqlValue::I16(0)),
                ("refdate", nul()),
                ("version", i32v(0)),
                ("deltrig", i32v(0)),
                ("instrig", i32v(0)),
                ("updtrig", i32v(0)),
                ("seltrig", i32v(0)),
                ("category", i32v(0)),
                ("cache", SqlValue::I16(0)),
            ],
        )),
        ("sys", "syscolumns") => Some(with_extra(
            sys_syscolumns(catalog, db),
            vec![
                ("xusertype", SqlValue::I16(0)),
                ("offset", SqlValue::I16(0)),
                ("bitpos", SqlValue::I8(0)),
                ("reserved", SqlValue::I8(0)),
                ("colstat", SqlValue::I16(0)),
                ("cdefault", i32v(0)),
                ("domain", i32v(0)),
                ("number", SqlValue::I16(0)),
                ("colorder", SqlValue::I16(0)),
                ("autoval", nul()),
                ("status", SqlValue::I8(0)),
                ("type", SqlValue::I8(0)),
                ("usertype", SqlValue::I16(0)),
                ("printfmt", nul()),
                ("collationid", i32v(0)),
                ("language", i32v(0)),
                ("isoutparam", i32v(0)),
                ("collation", nul()),
            ],
        )),
        ("sys", "sysusers") => Some(with_extra(
            sys_sysusers(),
            vec![
                ("altuid", nul()),
                ("gid", SqlValue::I16(0)),
                ("hasdbaccess", i32v(1)),
                ("isntname", i32v(0)),
                ("isntgroup", i32v(0)),
                ("isntuser", i32v(0)),
                ("isaliased", i32v(0)),
                ("issqlrole", i32v(0)),
                ("isapprole", i32v(0)),
            ],
        )),
        ("sys", "sysconfigures") | ("sys", "syscurconfigs") => Some(empty_view(&["value", "config", "comment", "status"])),
        ("information_schema", "tables") => Some(info_schema_tables(catalog, db)),
        ("information_schema", "columns") => Some(info_schema_columns(catalog, db)),
        ("information_schema", "schemata") => Some(info_schema_schemata(catalog, db)),
        ("information_schema", "views") => Some(info_schema_views(catalog, db)),
        ("information_schema", "routines") => Some(info_schema_routines(catalog, db)),
        ("information_schema", "table_constraints") => {
            Some(info_schema_table_constraints(catalog, db))
        }
        _ => None,
    }
}

// BAK: same file naming as cassql-backup's `state_file_name` (lower-case, non alphanumeric => '_').
fn bak_is_standby(data_dir: &std::path::Path, db: &str) -> bool {
    let safe: String = db
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    std::fs::read_to_string(data_dir.join(format!("restore_state_{}.json", safe)))
        .map(|s| s.contains("\"state\": \"STANDBY\""))
        .unwrap_or(false)
}

fn sys_databases(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "database_id",
        "source_database_id",
        "owner_sid",
        "create_date",
        "compatibility_level",
        "collation_name",
        "user_access",
        "user_access_desc",
        "is_read_only",
        "state",
        "state_desc",
        "recovery_model",
        "recovery_model_desc",
        "is_auto_close_on",
        "is_auto_shrink_on",
        "is_in_standby",
        "is_cleanly_shutdown",
        "is_supplemental_logging_enabled",
        "snapshot_isolation_state",
        "snapshot_isolation_state_desc",
        "is_read_committed_snapshot_on",
        "page_verify_option",
        "page_verify_option_desc",
        "is_auto_create_stats_on",
        "is_auto_create_stats_incremental_on",
        "is_auto_update_stats_on",
        "is_auto_update_stats_async_on",
        "is_ansi_null_default_on",
        "is_ansi_nulls_on",
        "is_ansi_padding_on",
        "is_ansi_warnings_on",
        "is_arithabort_on",
        "is_concat_null_yields_null_on",
        "is_numeric_roundabort_on",
        "is_quoted_identifier_on",
        "is_recursive_triggers_on",
        "is_cursor_close_on_commit_on",
        "is_local_cursor_default",
        "is_fulltext_enabled",
        "is_trustworthy_on",
        "is_db_chaining_on",
        "is_parameterization_forced",
        "is_master_key_encrypted_by_server",
        "is_query_store_on",
        "is_published",
        "is_subscribed",
        "is_merge_published",
        "is_distributor",
        "is_sync_with_backup",
        "service_broker_guid",
        "is_broker_enabled",
        "log_reuse_wait",
        "log_reuse_wait_desc",
        "is_date_correlation_on",
        "is_cdc_enabled",
        "is_encrypted",
        "is_honor_broker_priority_on",
        "replica_id",
        "group_database_id",
        "resource_pool_id",
        "default_language_lcid",
        "default_language_name",
        "default_fulltext_language_lcid",
        "default_fulltext_language_name",
        "is_nested_triggers_on",
        "is_transform_noise_words_on",
        "two_digit_year_cutoff",
        "containment",
        "containment_desc",
        "target_recovery_time_in_seconds",
        "delayed_durability",
        "delayed_durability_desc",
        "is_memory_optimized_elevate_to_snapshot_on",
        "is_federation_member",
        "is_remote_data_archive_enabled",
        "is_mixed_page_allocation_on",
        "is_temporal_history_retention_enabled",
        "is_ledger_on",
        "is_accelerated_database_recovery_on",
        "catalog_collation_type",
        "catalog_collation_type_desc",
        "is_data_retention_enabled",
        "is_change_feed_enabled",
        "is_event_stream_enabled",
        "is_optimized_locking_on",
    ]);
    let rows = catalog
        .list_databases()
        .into_iter()
        .map(|d| {
            let bak_standby = bak_is_standby(catalog.data_dir(), &d.name); // BAK
            vec![
                s(d.name),
                SqlValue::I32(d.database_id),
                SqlValue::Null,
                SqlValue::Bytes(vec![0x01]),
                s(format_timestamp_ms(d.created_at_ms)),
                SqlValue::I16(d.compatibility_level as i16),
                s(d.collation_name),
                SqlValue::I8(match d.user_access.as_str() {
                    "SINGLE_USER" => 1,
                    "RESTRICTED_USER" => 2,
                    _ => 0,
                }), // ADM
                s(d.user_access.clone()),
                SqlValue::Bool(d.is_read_only),
                SqlValue::I8(d.state.code() as i8),
                s(d.state.desc()),
                SqlValue::I8(d.recovery_model.code() as i8),
                s(d.recovery_model.desc()),
                SqlValue::Bool(false), // is_auto_close_on
                SqlValue::Bool(false), // is_auto_shrink_on
                // BAK: RESTORE ... WITH STANDBY leaves `<data_dir>/restore_state_<db>.json` with state STANDBY
                SqlValue::Bool(bak_standby), // is_in_standby
                SqlValue::Bool(false), // is_cleanly_shutdown
                SqlValue::Bool(false), // is_supplemental_logging_enabled
                SqlValue::I8(1),       // snapshot_isolation_state
                s("ON"),               // snapshot_isolation_state_desc
                SqlValue::Bool(false), // is_read_committed_snapshot_on
                SqlValue::I8(2),       // page_verify_option = CHECKSUM
                s("CHECKSUM"),         // page_verify_option_desc
                SqlValue::Bool(true),  // is_auto_create_stats_on
                SqlValue::Bool(false), // is_auto_create_stats_incremental_on
                SqlValue::Bool(true),  // is_auto_update_stats_on
                SqlValue::Bool(false), // is_auto_update_stats_async_on
                SqlValue::Bool(false), // is_ansi_null_default_on
                SqlValue::Bool(true),  // is_ansi_nulls_on
                SqlValue::Bool(true),  // is_ansi_padding_on
                SqlValue::Bool(true),  // is_ansi_warnings_on
                SqlValue::Bool(true),  // is_arithabort_on
                SqlValue::Bool(true),  // is_concat_null_yields_null_on
                SqlValue::Bool(false), // is_numeric_roundabort_on
                SqlValue::Bool(true),  // is_quoted_identifier_on
                SqlValue::Bool(false), // is_recursive_triggers_on
                SqlValue::Bool(false), // is_cursor_close_on_commit_on
                SqlValue::Bool(false), // is_local_cursor_default
                SqlValue::Bool(false), // is_fulltext_enabled
                SqlValue::Bool(false), // is_trustworthy_on
                SqlValue::Bool(false), // is_db_chaining_on
                SqlValue::Bool(false), // is_parameterization_forced
                SqlValue::Bool(false), // is_master_key_encrypted_by_server
                SqlValue::Bool(false), // is_query_store_on
                SqlValue::Bool(false), // is_published
                SqlValue::Bool(false), // is_subscribed
                SqlValue::Bool(false), // is_merge_published
                SqlValue::Bool(false), // is_distributor
                SqlValue::Bool(false), // is_sync_with_backup
                SqlValue::Guid(d.broker.as_ref().map_or([0; 16], |broker| *broker.guid.as_bytes())),
                SqlValue::Bool(d.broker.as_ref().is_some_and(|broker| broker.enabled)),
                SqlValue::I8(0),       // log_reuse_wait
                s("NOTHING"),          // log_reuse_wait_desc
                SqlValue::Bool(false), // is_date_correlation_on
                SqlValue::Bool(false), // is_cdc_enabled
                SqlValue::Bool(false), // is_encrypted
                SqlValue::Bool(false), // is_honor_broker_priority_on
                SqlValue::Null,        // replica_id
                SqlValue::Null,        // group_database_id
                SqlValue::Null,        // resource_pool_id
                SqlValue::I16(1033),   // default_language_lcid
                s("us_english"),       // default_language_name
                SqlValue::I32(1033),   // default_fulltext_language_lcid
                s("English"),          // default_fulltext_language_name
                SqlValue::Bool(true),  // is_nested_triggers_on
                SqlValue::Bool(false), // is_transform_noise_words_on
                SqlValue::I16(2049),   // two_digit_year_cutoff
                SqlValue::I8(0),       // containment = NONE
                s("NONE"),             // containment_desc
                SqlValue::I32(60),     // target_recovery_time_in_seconds
                SqlValue::I32(0),      // delayed_durability
                s("DISABLED"),         // delayed_durability_desc
                SqlValue::Bool(false), // is_memory_optimized_elevate_to_snapshot_on
                SqlValue::Bool(false), // is_federation_member
                SqlValue::Bool(false), // is_remote_data_archive_enabled
                SqlValue::Bool(false), // is_mixed_page_allocation_on
                SqlValue::Bool(true),  // is_temporal_history_retention_enabled
                SqlValue::Bool(d.ledger.as_ref().is_some_and(|ledger| ledger.enabled)), // is_ledger_on
                SqlValue::Bool(false), // is_accelerated_database_recovery_on
                SqlValue::I32(0),      // catalog_collation_type
                s("DATABASE_DEFAULT"), // catalog_collation_type_desc
                SqlValue::Bool(false), // is_data_retention_enabled
                SqlValue::Bool(false), // is_change_feed_enabled
                SqlValue::Bool(false), // is_event_stream_enabled
                SqlValue::Bool(false), // is_optimized_locking_on (SQL Server 2025; o motor não tem bloqueio otimizado)
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_schemas(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&["name", "schema_id", "principal_id"]);
    let rows = catalog
        .list_schemas_in_db(db)
        .into_iter()
        .map(|sc| {
            vec![
                s(sc.name),
                SqlValue::I32(sc.schema_id),
                SqlValue::I32(sc.principal_id),
            ]
        })
        .collect();
    (columns, rows)
}

pub fn broker_conversation_view(view: &str, rows: Vec<Vec<SqlValue>>) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    match view {
        "transmission_queue" => (cols(&[
            "conversation_handle", "to_service_name", "to_broker_instance", "from_service_name", "service_contract_name", "enqueue_time",
            "message_sequence_number", "message_type_name", "is_conversation_error", "is_end_of_dialog", "message_body", "transmission_status", "priority",
        ]), rows),
        "conversation_groups" => {
            let mut groups = std::collections::BTreeMap::new();
            for row in rows {
                if let [_, _, SqlValue::Guid(group), _, SqlValue::I32(service), ..] = row.as_slice() {
                    groups.entry(*group).or_insert(*service);
                }
            }
            (cols(&["conversation_group_id", "service_id", "is_system"]), groups.into_iter().map(|(group, service)|
                vec![SqlValue::Guid(group), SqlValue::I32(service), SqlValue::Bool(false)]).collect())
        }
        _ => {
            let by_handle: std::collections::HashMap<_, _> = rows.iter().filter_map(|row| match row.first() {
                Some(SqlValue::Guid(handle)) => Some((*handle, row)), _ => None,
            }).collect();
            let state_of = |row: &[SqlValue]| row.get(10).map(SqlValue::to_string_repr).unwrap_or_default();
            let result = rows.iter().filter_map(|row| {
                let [SqlValue::Guid(handle), SqlValue::Guid(peer), group, SqlValue::Bool(initiator), service, remote_service,
                    remote_broker, contract, lifetime, sequence, _, timer, id, principal, _, ..] = row.as_slice() else { return None };
                let peer = by_handle.get(peer);
                let state = state_of(row);
                let peer_state = peer.map_or_else(String::new, |row| state_of(row));
                let (code, description) = match (state.as_str(), peer_state.as_str()) {
                    ("DO" | "EO", _) => ("DO", "DISCONNECTED_OUTBOUND"),
                    ("DI", _) => ("DI", "DISCONNECTED_INBOUND"),
                    ("ER", _) | (_, "EO") => ("ER", "ERROR"),
                    (_, "DO") => ("DI", "DISCONNECTED_INBOUND"),
                    ("SO", _) => ("SO", "STARTED_OUTBOUND"),
                    _ => ("CO", "CONVERSING"),
                };
                let far_broker = match remote_broker {
                    SqlValue::Guid(guid) => s(uuid::Uuid::from_bytes(*guid).to_string()), _ => SqlValue::Null,
                };
                Some(vec![
                    SqlValue::Guid(*handle), id.clone(), SqlValue::I8(i8::from(*initiator)), contract.clone(), group.clone(), service.clone(),
                    lifetime.clone(), s(code), s(description), remote_service.clone(), far_broker, principal.clone(),
                    peer.map_or(SqlValue::I32(0), |row| row[13].clone()), SqlValue::Guid([0; 16]), SqlValue::Guid([0; 16]),
                    SqlValue::Null, timer.clone(), sequence.clone(), SqlValue::Bytes(vec![0; 6]),
                    if matches!(state.as_str(), "DO" | "EO") { sequence.clone() } else { SqlValue::I64(0) },
                    peer.map_or(SqlValue::I64(1), |row| row[9].clone()), SqlValue::I32(0), SqlValue::I64(0),
                    SqlValue::I64(0), SqlValue::I64(0), SqlValue::I32(0), SqlValue::Bool(false), SqlValue::I8(5),
                ])
            }).collect();
            (cols(&[
                "conversation_handle", "conversation_id", "is_initiator", "service_contract_id", "conversation_group_id", "service_id", "lifetime",
                "state", "state_desc", "far_service", "far_broker_instance", "principal_id", "far_principal_id", "outbound_session_key_identifier",
                "inbound_session_key_identifier", "security_timestamp", "dialog_timer", "send_sequence", "last_send_tran_id", "end_dialog_sequence",
                "receive_sequence", "receive_sequence_frag", "system_sequence", "first_out_of_order_sequence", "last_out_of_order_sequence",
                "last_out_of_order_frag", "is_system", "priority",
            ]), result)
        }
    }
}

fn broker_objects(catalog: &CatalogManager, db: &str, view: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let broker = catalog.get_database(db).and_then(|database| database.broker.as_deref());
    let services = broker.into_iter().flat_map(|broker| &broker.services);
    let contracts = std::iter::once(broker_default_contract()).chain(broker.into_iter().flat_map(|broker| broker.contracts.iter().cloned()));
    let i = SqlValue::I32;
    let b = SqlValue::Bool;
    let (names, rows): (&[&str], Vec<Vec<SqlValue>>) = match view {
        "routes" => (&["name", "route_id", "principal_id", "remote_service_name", "broker_instance", "lifetime", "address", "mirror_address"],
            broker.into_iter().flat_map(|broker| broker.routes()).map(|route| vec![s(route.name), i(route.id), i(route.principal_id),
                route.service_name.map_or(SqlValue::Null, s), route.broker_instance.map_or(SqlValue::Null, |guid| s(guid.to_string())),
                route.expires.map_or(SqlValue::Null, SqlValue::DateTime), s(route.address), route.mirror_address.map_or(SqlValue::Null, s)]).collect()),
        "remote_service_bindings" => (&["name", "remote_service_binding_id", "principal_id", "remote_service_name", "service_contract_id", "remote_principal_id", "is_anonymous_on"],
            broker.into_iter().flat_map(|broker| &broker.remote_bindings).map(|binding| vec![s(&binding.name), i(binding.id), i(binding.principal_id),
                s(&binding.service_name), i(0), if binding.remote_principal_id == 0 { SqlValue::Null } else { i(binding.remote_principal_id) }, b(binding.anonymous)]).collect()),
        "service_queues" => (&[
            "name", "object_id", "principal_id", "schema_id", "parent_object_id", "type", "type_desc", "create_date", "modify_date",
            "is_ms_shipped", "is_published", "is_schema_published", "max_readers", "activation_procedure", "execute_as_principal_id",
            "is_activation_enabled", "is_receive_enabled", "is_enqueue_enabled", "is_retention_enabled", "is_poison_message_handling_enabled",
        ], catalog.all_tables_in_db(db).filter_map(|table| {
            let queue = table.queue.as_ref()?;
            let activation = queue.activation.as_ref();
            let procedure = activation.map_or(SqlValue::Null, |a| {
                let quote = |part: &str| format!("[{}]", part.replace(']', "]]"));
                s([
                    quote(a.procedure_database.as_deref().unwrap_or(&table.database)),
                    quote(&a.procedure_schema),
                    quote(&a.procedure_name),
                ].join("."))
            });
            Some(vec![
                s(&table.name), i(table.object_id), SqlValue::Null, i(schema_id_of(catalog, db, &table.schema)), i(0), s("SQ"), s("SERVICE_QUEUE"),
                s(format_timestamp_ms(table.created_at_ms)), s(format_timestamp_ms(table.modified_at_ms)), b(false), b(false), b(false),
                SqlValue::I16(activation.map_or(0, |a| a.max_queue_readers as i16)), procedure,
                activation.map_or(SqlValue::Null, |a| i(if a.execute_as_owner == Some(true) { -2 } else { a.principal_id })),
                b(activation.is_some_and(|a| a.enabled)),
                b(queue.enabled), b(queue.enabled), b(queue.retention), b(queue.poison_message_handling),
            ])
        }).collect()),
        "services" => (&["name", "service_id", "principal_id", "service_queue_id"], services.map(|service|
            vec![s(&service.name), i(service.id), i(service.principal_id), i(service.queue_id)]).collect()),
        "service_contracts" => (&["name", "service_contract_id", "principal_id"], contracts.map(|contract|
            vec![s(contract.name), i(contract.id), i(contract.principal_id)]).collect()),
        "service_message_types" => (&["name", "message_type_id", "principal_id", "validation", "validation_desc", "xml_collection_id"],
            broker_system_message_types().chain(broker.into_iter().flat_map(|broker| broker.message_types.iter().cloned())).map(|message| {
                let description = match message.validation { BrokerValidation::None => "NONE", BrokerValidation::Empty => "EMPTY",
                    BrokerValidation::WellFormedXml => "WELL_FORMED_XML" };
                vec![s(message.name), i(message.id), i(message.principal_id), s(message.validation.catalog_code()), s(description), i(0)]
            }).collect()),
        "service_contract_message_usages" => (&["service_contract_id", "message_type_id", "is_sent_by_initiator", "is_sent_by_target"],
            contracts.flat_map(|contract| contract.messages.into_iter().map(move |message| vec![
                i(contract.id), i(message.message_type_id), b(message.sender != BrokerSender::Target), b(message.sender != BrokerSender::Initiator),
            ])).collect()),
        "service_contract_usages" => (&["service_id", "service_contract_id"], services.flat_map(|service|
            service.contract_ids.iter().map(move |contract| vec![i(service.id), i(*contract)])).collect()),
        "service_queue_usages" => (&["service_id", "service_queue_id"], services.map(|service| vec![i(service.id), i(service.queue_id)]).collect()),
        _ => unreachable!(),
    };
    (cols(names), rows)
}

fn sys_objects(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "is_ms_shipped",
        "is_published",
        "is_schema_published",
    ]);
    let mut rows: Vec<(i32, Vec<SqlValue>)> = Vec::new();

    for t in catalog.all_tables_in_db(db).filter(|table| !table.internal) {
        let sid = schema_id_of(catalog, db, &t.schema);
        let (kind, description) = if t.queue.is_some() { ("SQ", "SERVICE_QUEUE") } else { ("U", "USER_TABLE") };
        rows.push((
            t.object_id,
            vec![
                s(t.name.clone()),
                SqlValue::I32(t.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s(kind),
                s(description),
                s(format_timestamp_ms(t.created_at_ms)),
                s(format_timestamp_ms(t.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
        for c in &t.constraints {
            let (ty, desc) = match &c.kind {
                ConstraintKind::PrimaryKey { .. } => ("PK", "PRIMARY_KEY_CONSTRAINT"),
                ConstraintKind::Unique { .. } => ("UQ", "UNIQUE_CONSTRAINT"),
                ConstraintKind::ForeignKey { .. } => ("F", "FOREIGN_KEY_CONSTRAINT"),
                ConstraintKind::Check { .. } => ("C", "CHECK_CONSTRAINT"),
                ConstraintKind::Default { .. } => ("D", "DEFAULT_CONSTRAINT"),
            };
            rows.push((
                c.object_id,
                vec![
                    s(c.name.clone()),
                    SqlValue::I32(c.object_id),
                    SqlValue::Null,
                    SqlValue::I32(sid),
                    SqlValue::I32(t.object_id),
                    s(ty),
                    s(desc),
                    s(format_timestamp_ms(c.created_at_ms)),
                    s(format_timestamp_ms(c.created_at_ms)),
                    SqlValue::Bool(false),
                    SqlValue::Bool(false),
                    SqlValue::Bool(false),
                ],
            ));
        }
    }

    for v in catalog.list_views_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &v.schema);
        rows.push((
            v.object_id,
            vec![
                s(v.name),
                SqlValue::I32(v.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("V"),
                s("VIEW"),
                s(format_timestamp_ms(v.created_at_ms)),
                s(format_timestamp_ms(v.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    for p in catalog.list_procedures_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &p.schema);
        rows.push((
            p.object_id,
            vec![
                s(p.name),
                SqlValue::I32(p.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s(if p.external.is_some() { "PC" } else { "P" }),
                s(if p.external.is_some() { "CLR_STORED_PROCEDURE" } else { "SQL_STORED_PROCEDURE" }),
                s(format_timestamp_ms(p.created_at_ms)),
                s(format_timestamp_ms(p.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    for f in catalog.list_functions_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &f.schema);
        let (kind, description) = match (f.external.is_some(), f.kind) {
            (true, crate::FunctionKind::Scalar) => ("FS", "CLR_SCALAR_FUNCTION"),
            (true, _) => ("FT", "CLR_TABLE_VALUED_FUNCTION"),
            (false, kind) => (kind.sql_type_code(), kind.sql_type_desc()),
        };
        rows.push((
            f.object_id,
            vec![
                s(f.name),
                SqlValue::I32(f.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s(kind),
                s(description),
                s(format_timestamp_ms(f.created_at_ms)),
                s(format_timestamp_ms(f.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    for tr in catalog.list_triggers_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &tr.schema);
        let parent_id = catalog
            .get_object_id(db, &tr.table_schema, &tr.table_name)
            .unwrap_or(0);
        rows.push((
            tr.object_id,
            vec![
                s(tr.name),
                SqlValue::I32(tr.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(parent_id),
                s(if tr.external.is_some() { "TA" } else { "TR" }),
                s(if tr.external.is_some() { "CLR_TRIGGER" } else { "SQL_TRIGGER" }),
                s(format_timestamp_ms(tr.created_at_ms)),
                s(format_timestamp_ms(tr.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    if let Some(database) = catalog.get_database(db) {
        rows.extend(database.clr_aggregates.iter().map(|aggregate| (aggregate.object_id, vec![s(aggregate.name.clone()), SqlValue::I32(aggregate.object_id),
            SqlValue::Null, SqlValue::I32(schema_id_of(catalog, db, &aggregate.schema)), SqlValue::I32(0), s("AF"), s("AGGREGATE_FUNCTION"),
            s(format_timestamp_ms(aggregate.created_at_ms)), s(format_timestamp_ms(aggregate.modified_at_ms)),
            SqlValue::Bool(false), SqlValue::Bool(false), SqlValue::Bool(false)])));
    }
    for seq in catalog.list_sequences_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &seq.schema);
        rows.push((
            seq.object_id,
            vec![
                s(seq.name),
                SqlValue::I32(seq.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("SO"),
                s("SEQUENCE_OBJECT"),
                s(format_timestamp_ms(seq.created_at_ms)),
                s(format_timestamp_ms(seq.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    for syn in catalog.list_synonyms_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &syn.schema);
        rows.push((
            syn.object_id,
            vec![
                s(syn.name),
                SqlValue::I32(syn.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("SN"),
                s("SYNONYM"),
                s(format_timestamp_ms(syn.created_at_ms)),
                s(format_timestamp_ms(syn.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    // CAT2: internal table object of each table type (type 'TT')
    for ut in catalog.list_user_types_in_db(db).into_iter().filter(|t| t.is_table_type) {
        rows.push((
            ut.table_object_id,
            vec![
                s(format!("TT_{}_{}", ut.name, ut.object_id)),
                SqlValue::I32(ut.table_object_id),
                SqlValue::Null,
                SqlValue::I32(schema_id_of(catalog, db, &ut.schema)),
                SqlValue::I32(0),
                s("TT"),
                s("TYPE_TABLE"),
                s(format_timestamp_ms(ut.created_at_ms)),
                s(format_timestamp_ms(ut.created_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ],
        ));
    }

    rows.sort_by_key(|(oid, _)| *oid);
    (columns, rows.into_iter().map(|(_, r)| r).collect())
}

fn sys_tables(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "max_column_id_used",
        "is_ms_shipped",
        "has_replication_filter",
        "is_memory_optimized",
        "is_external",
        "lob_data_space_id",
    ]);
    let rows = catalog
        .list_tables_in_db(db, None)
        .into_iter()
        .map(|t| {
            let sid = schema_id_of(catalog, db, &t.schema);
            let lob = t.columns.iter().any(|c| parse_type_attributes(&c.type_name).0 == -1 || matches!(base_type_name(&c.type_name).to_ascii_lowercase().as_str(), "text" | "ntext" | "image"));
            vec![
                s(t.name),
                SqlValue::I32(t.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("U"),
                s("USER_TABLE"),
                s(format_timestamp_ms(t.created_at_ms)),
                s(format_timestamp_ms(t.modified_at_ms)),
                SqlValue::I32(t.columns.len() as i32),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::I32(i32::from(lob)),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_columns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "name",
        "column_id",
        "system_type_id",
        "user_type_id",
        "max_length",
        "precision",
        "scale",
        "collation_name",
        "is_nullable",
        "is_ansi_padded",
        "is_rowguidcol",
        "is_identity",
        "is_computed",
        "is_filestream",
        "default_object_id",
        "vector_dimensions",
        "vector_base_type",
        "vector_base_type_desc",
    ]);
    let mut rows = Vec::new();

    for t in catalog.list_tables_in_db(db, None) {
        for (idx, col) in t.columns.iter().enumerate() {
            let type_id = system_type_id_for_name(&col.type_name) as i32;
            let (parsed_len, parsed_prec, parsed_scale) = parse_type_attributes(&col.type_name);
            let max_len = if col.max_length != 0 {
                col.max_length
            } else {
                parsed_len
            };
            let prec = if col.precision != 0 {
                col.precision
            } else {
                parsed_prec
            };
            let scale = if col.scale != 0 {
                col.scale
            } else {
                parsed_scale
            };
            let collation_val = if col.collation.is_empty() {
                SqlValue::Null
            } else {
                s(col.collation.clone())
            };
            let default_oid = t
                .constraints
                .iter()
                .find_map(|c| match &c.kind {
                    ConstraintKind::Default { column, .. }
                        if column.eq_ignore_ascii_case(&col.name) =>
                    {
                        Some(c.object_id)
                    }
                    _ => None,
                })
                .unwrap_or(0);
            // CAT2: column declared with an alias type keeps its user_type_id
            let utid = col
                .clr_type
                .as_ref()
                .and_then(|clr| catalog.get_user_type_in_db(&clr.database, &clr.schema, &clr.name))
                .map(|ut| ut.object_id)
                .or_else(|| (col.user_type.as_deref() == Some("sys.sysname")).then_some(256))
                .or_else(|| col.user_type
                .as_deref()
                .and_then(|u| catalog.list_user_types_in_db(db).into_iter().find(|x| x.name.eq_ignore_ascii_case(u)))
                .map(|x| x.object_id))
                .unwrap_or_else(|| user_type_id_for_name(&col.type_name));
            let [vd, vbt, vbtd] = vector_cols(&col.type_name);
            rows.push(vec![
                SqlValue::I32(t.object_id),
                s(col.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                SqlValue::I32(if col.clr_type.is_some() { 240 } else { type_id }),
                SqlValue::I32(utid),
                SqlValue::I16(max_len),
                SqlValue::I16(prec as i16),
                SqlValue::I16(scale as i16),
                collation_val,
                SqlValue::Bool(col.nullable),
                SqlValue::Bool(matches!(type_id, 165 | 167 | 173 | 175 | 231 | 239)),
                SqlValue::Bool(false),
                SqlValue::Bool(col.is_identity),
                SqlValue::Bool(col.computed_expr.is_some()),
                SqlValue::Bool(false),
                SqlValue::I32(default_oid),
                vd,
                vbt,
                vbtd,
            ]);
        }
    }

    for v in catalog.list_views_in_db(db, None) {
        for (idx, col) in v.columns.iter().enumerate() {
            let type_id = system_type_id_for_name(&col.type_name) as i32;
            let (parsed_len, parsed_prec, parsed_scale) = parse_type_attributes(&col.type_name);
            let max_len = if col.max_length != 0 {
                col.max_length
            } else {
                parsed_len
            };
            let prec = if col.precision != 0 {
                col.precision
            } else {
                parsed_prec
            };
            let scale = if col.scale != 0 {
                col.scale
            } else {
                parsed_scale
            };
            let collation_val = if col.collation.is_empty() {
                SqlValue::Null
            } else {
                s(col.collation.clone())
            };
            let [vd, vbt, vbtd] = vector_cols(&col.type_name);
            rows.push(vec![
                SqlValue::I32(v.object_id),
                s(col.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                SqlValue::I32(type_id),
                SqlValue::I32(type_id),
                SqlValue::I16(max_len),
                SqlValue::I16(prec as i16),
                SqlValue::I16(scale as i16),
                collation_val,
                SqlValue::Bool(col.nullable),
                SqlValue::Bool(is_character_type(&col.type_name)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::I32(0),
                vd,
                vbt,
                vbtd,
            ]);
        }
    }

    for function in catalog.list_functions_in_db(db, None).into_iter().filter(|f| f.external.is_some()) {
        for (index, col) in function.return_columns.iter().enumerate() {
            let type_id = system_type_id_for_name(&col.type_name) as i32;
            let (length, precision, scale) = parse_type_attributes(&col.type_name);
            let collate = is_character_type(&col.type_name);
            rows.push(vec![SqlValue::I32(function.object_id), s(col.name.clone()), SqlValue::I32((index + 1) as i32),
                SqlValue::I32(type_id), SqlValue::I32(user_type_id_for_name(&col.type_name)), SqlValue::I16(length),
                SqlValue::I16(precision as i16), SqlValue::I16(scale as i16), if collate { s(col.collation.clone()) } else { SqlValue::Null },
                SqlValue::Bool(col.nullable), SqlValue::Bool(collate), SqlValue::Bool(false), SqlValue::Bool(false), SqlValue::Bool(false),
                SqlValue::Bool(false), SqlValue::I32(0), SqlValue::Null, SqlValue::Null, SqlValue::Null]);
        }
    }

    // CAT2: columns of table types hang off their internal table object (type_table_object_id)
    for ut in catalog.list_user_types_in_db(db).into_iter().filter(|t| t.is_table_type) {
        for (idx, col) in ut.columns.iter().enumerate() {
            let type_id = if col.clr_type.is_some() { 240 } else { i32::from(system_type_id_for_name(&col.type_name)) };
            let user_id = col.clr_type.as_ref().and_then(|ty| catalog.get_user_type_in_db(&ty.database, &ty.schema, &ty.name))
                .map_or(type_id, |ty| ty.object_id);
            let (pl, pp, ps) = parse_type_attributes(&col.type_name);
            let [vd, vbt, vbtd] = vector_cols(&col.type_name);
            rows.push(vec![
                SqlValue::I32(ut.table_object_id),
                s(col.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                SqlValue::I32(type_id),
                SqlValue::I32(user_id),
                SqlValue::I16(if col.max_length != 0 { col.max_length } else { pl }),
                SqlValue::I16(if col.precision != 0 { col.precision } else { pp } as i16),
                SqlValue::I16(if col.scale != 0 { col.scale } else { ps } as i16),
                if col.collation.is_empty() { SqlValue::Null } else { s(col.collation.clone()) },
                SqlValue::Bool(col.nullable),
                SqlValue::Bool(is_character_type(&col.type_name)),
                SqlValue::Bool(false),
                SqlValue::Bool(col.is_identity),
                SqlValue::Bool(col.computed_expr.is_some()),
                SqlValue::Bool(false),
                SqlValue::I32(0),
                vd,
                vbt,
                vbtd,
            ]);
        }
    }

    (columns, rows)
}

fn sys_computed_columns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let (mut columns, rows) = sys_columns(catalog, db);
    let is_computed = columns.iter().position(|c| c == "is_computed").expect("is_computed");
    columns.extend(cols(&["definition", "uses_database_collation", "is_persisted"]));
    let tables = catalog.list_tables_in_db(db, None);
    let rows = rows
        .into_iter()
        .filter(|row| matches!(row[is_computed], SqlValue::Bool(true)))
        .filter_map(|mut row| {
            // object_id e column_id são as colunas 0 e 2 de sys.columns
            let (SqlValue::I32(object_id), SqlValue::I32(column_id)) = (&row[0], &row[2]) else {
                return None;
            };
            let table = tables.iter().find(|t| t.object_id == *object_id)?;
            let col = table.columns.get(usize::try_from(*column_id - 1).ok()?)?;
            let expr = col.computed_expr.as_deref()?;
            row.extend([
                s(parenthesized(expr)),
                SqlValue::Bool(true),
                SqlValue::Bool(col.is_persisted),
            ]);
            Some(row)
        })
        .collect();
    (columns, rows)
}

/// Põe a expressão entre parênteses, salvo se um par externo já a envolve inteira.
fn parenthesized(expr: &str) -> String {
    let expr = expr.trim();
    let mut depth = 0usize;
    let mut quote = None;
    let mut chars = expr.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            // `]]` é um colchete literal dentro do identificador
            (Some(']'), ']') if chars.next_if(|&(_, n)| n == ']').is_some() => {}
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '[') => quote = Some(']'),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth = depth.saturating_sub(1);
                if depth == 0 && i + 1 == expr.len() && expr.starts_with('(') {
                    return expr.to_string();
                }
            }
            _ => {}
        }
        // o primeiro par fechou antes do fim: não envolve a expressão inteira
        if depth == 0 && expr.starts_with('(') {
            break;
        }
    }
    format!("({expr})")
}

fn sys_types(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_collation = catalog
        .get_database(db)
        .map(|d| d.collation_name.clone())
        .unwrap_or_else(|| DEFAULT_COLLATION.to_string());
    let columns = cols(&[
        "name",
        "system_type_id",
        "user_type_id",
        "schema_id",
        "principal_id",
        "max_length",
        "precision",
        "scale",
        "collation_name",
        "is_nullable",
        "is_user_defined",
        "is_assembly_type",
        "default_object_id",
        "rule_object_id",
        "is_table_type",
    ]);
    let mut rows: Vec<Vec<SqlValue>> = SYSTEM_TYPES
        .iter()
        .map(|t| {
            let coll = if t.is_character {
                s(db_collation.clone())
            } else {
                SqlValue::Null
            };
            vec![
                s(t.name),
                SqlValue::I32(t.system_type_id as i32),
                SqlValue::I32(user_type_id_for_name(t.name)),
                SqlValue::I32(4), // sys schema_id
                SqlValue::Null,
                SqlValue::I16(t.max_length),
                SqlValue::I16(t.precision as i16),
                SqlValue::I16(t.scale as i16),
                coll,
                SqlValue::Bool(t.system_type_id != 189),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::I32(0),
                SqlValue::I32(0),
                SqlValue::Bool(false),
            ]
        })
        .collect();
    // `sysname`: tipo de sistema próprio (user_type_id 256 sobre nvarchar(128), NOT NULL), como no SQL Server. Sem a linha,
    // `TYPE_ID('sysname')` = 256 não achava nada em `sys.types` (QA SMO r18).
    rows.push(vec![
        s("sysname"),
        SqlValue::I32(231),
        SqlValue::I32(256),
        SqlValue::I32(4),
        SqlValue::Null,
        SqlValue::I16(256),
        SqlValue::I16(0),
        SqlValue::I16(0),
        s(db_collation.clone()),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::I32(0),
        SqlValue::I32(0),
        SqlValue::Bool(false),
    ]);
    // CAT2: user-defined types (alias + table types)
    for ut in catalog.list_user_types_in_db(db) {
        let sid = schema_id_of(catalog, db, &ut.schema);
        let base = if ut.is_table_type { "table".to_string() } else { base_type_name(&ut.base_type) };
        let tid = if ut.clr.is_some() { 240 } else if ut.is_table_type { 243 } else { system_type_id_for_name(&base) as i32 };
        let (ml, prec, sc) = if let Some(clr) = &ut.clr { (clr.maximum as i16, 0, 0) }
            else if ut.is_table_type { (-1i16, 0u8, 0u8) } else { parse_type_attributes(&ut.base_type) };
        let coll = if !ut.is_table_type && is_character_type(&ut.base_type) { s(db_collation.clone()) } else { SqlValue::Null };
        rows.push(vec![
            s(ut.name.clone()),
            SqlValue::I32(tid),
            SqlValue::I32(ut.object_id),
            SqlValue::I32(sid),
            SqlValue::Null,
            SqlValue::I16(ml),
            SqlValue::I16(prec as i16),
            SqlValue::I16(sc as i16),
            coll,
            SqlValue::Bool(!ut.not_null),
            SqlValue::Bool(true),
            SqlValue::Bool(ut.clr.is_some()),
            SqlValue::I32(0),
            SqlValue::I32(0),
            SqlValue::Bool(ut.is_table_type),
        ]);
    }
    (columns, rows)
}

fn sys_assembly_types(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&["name", "system_type_id", "user_type_id", "schema_id", "principal_id", "max_length", "precision", "scale",
        "collation_name", "is_nullable", "is_user_defined", "is_assembly_type", "default_object_id", "rule_object_id", "assembly_id",
        "assembly_class", "is_binary_ordered", "is_fixed_length", "prog_id", "assembly_qualified_name", "is_table_type"]);
    let rows = catalog.list_user_types_in_db(db).into_iter().filter_map(|ut| {
        let clr = ut.clr?;
        Some(vec![s(ut.name), i32v(240), i32v(ut.object_id), i32v(schema_id_of(catalog, db, &ut.schema)), SqlValue::Null,
            SqlValue::I16(clr.maximum as i16), SqlValue::I16(0), SqlValue::I16(0), SqlValue::Null,
            SqlValue::Bool(true), SqlValue::Bool(true), SqlValue::Bool(true), i32v(0), i32v(0), i32v(clr.assembly_id), s(clr.class),
            SqlValue::Bool(clr.byte_ordered), SqlValue::Bool(clr.fixed_length), SqlValue::Null, s(clr.assembly_qualified_name), SqlValue::Bool(false)])
    }).collect();
    (columns, rows)
}

fn sys_indexes(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "name",
        "index_id",
        "type",
        "type_desc",
        "is_unique",
        "data_space_id",
        "ignore_dup_key",
        "is_primary_key",
        "is_unique_constraint",
        "fill_factor",
        "is_padded",
        "is_disabled",
        "is_hypothetical",
        "has_filter",
        "filter_definition",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let has_clustered = t.indexes.iter().any(|i| i.is_clustered);
        if !has_clustered {
            rows.push(vec![
                SqlValue::I32(t.object_id),
                SqlValue::Null,
                SqlValue::I32(0),
                SqlValue::I8(0),
                s("HEAP"),
                SqlValue::Bool(false),
                SqlValue::I32(1),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::I8(0),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Null,
            ]);
        }
        let mut idxs = t.indexes.clone();
        idxs.sort_by_key(|i| i.index_id);
        for idx in idxs {
            let (ty, desc) = if idx.is_clustered {
                (1i8, "CLUSTERED")
            } else {
                (2i8, "NONCLUSTERED")
            };
            let filter_val = match &idx.filter_expr {
                Some(f) => s(f.clone()),
                None => SqlValue::Null,
            };
            rows.push(vec![
                SqlValue::I32(t.object_id),
                s(idx.name),
                SqlValue::I32(idx.index_id),
                SqlValue::I8(ty),
                s(desc),
                SqlValue::Bool(idx.is_unique),
                SqlValue::I32(1),
                SqlValue::Bool(false),
                SqlValue::Bool(idx.is_primary_key),
                SqlValue::Bool(idx.is_unique_constraint),
                SqlValue::I8(0),
                SqlValue::Bool(false),
                SqlValue::Bool(idx.is_disabled),
                SqlValue::Bool(false),
                SqlValue::Bool(idx.filter_expr.is_some()),
                filter_val,
            ]);
        }
    }
    (columns, rows)
}

fn sys_index_columns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "index_id",
        "index_column_id",
        "column_id",
        "key_ordinal",
        "partition_ordinal",
        "is_descending_key",
        "is_included_column",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let mut idxs = t.indexes.clone();
        idxs.sort_by_key(|i| i.index_id);
        for idx in idxs {
            let mut idx_col_id = 0i32;
            for (k_ord, ic) in idx.columns.iter().enumerate() {
                idx_col_id += 1;
                let col_id = t
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&ic.name))
                    .map(|p| (p + 1) as i32)
                    .unwrap_or(0);
                rows.push(vec![
                    SqlValue::I32(t.object_id),
                    SqlValue::I32(idx.index_id),
                    SqlValue::I32(idx_col_id),
                    SqlValue::I32(col_id),
                    SqlValue::I32((k_ord + 1) as i32),
                    SqlValue::I32(0),
                    SqlValue::Bool(ic.is_descending),
                    SqlValue::Bool(false),
                ]);
            }
            for inc in &idx.include_columns {
                idx_col_id += 1;
                let col_id = t
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(inc))
                    .map(|p| (p + 1) as i32)
                    .unwrap_or(0);
                rows.push(vec![
                    SqlValue::I32(t.object_id),
                    SqlValue::I32(idx.index_id),
                    SqlValue::I32(idx_col_id),
                    SqlValue::I32(col_id),
                    SqlValue::I32(0),
                    SqlValue::I32(0),
                    SqlValue::Bool(false),
                    SqlValue::Bool(true),
                ]);
            }
        }
    }
    (columns, rows)
}

fn sys_foreign_keys(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "referenced_object_id",
        "key_index_id",
        "is_disabled",
        "delete_referential_action",
        "delete_referential_action_desc",
        "update_referential_action",
        "update_referential_action_desc",
        "is_not_trusted",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &t.schema);
        for c in &t.constraints {
            if let ConstraintKind::ForeignKey {
                ref_schema,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
                ..
            } = &c.kind
            {
                let ref_oid = catalog
                    .get_table_in_db(db, ref_schema, ref_table)
                    .map(|rt| rt.object_id)
                    .unwrap_or(0);
                let ref_key_idx = catalog
                    .get_table_in_db(db, ref_schema, ref_table)
                    .and_then(|rt| rt.referenced_index(ref_columns))
                    .map(|i| i.index_id)
                    .unwrap_or(1);
                rows.push(vec![
                    s(c.name.clone()),
                    SqlValue::I32(c.object_id),
                    SqlValue::Null,
                    SqlValue::I32(sid),
                    SqlValue::I32(t.object_id),
                    s("F"),
                    s("FOREIGN_KEY_CONSTRAINT"),
                    s(format_timestamp_ms(c.created_at_ms)),
                    s(format_timestamp_ms(c.created_at_ms)),
                    SqlValue::I32(ref_oid),
                    SqlValue::I32(ref_key_idx),
                    SqlValue::Bool(c.is_disabled),
                    SqlValue::I8(on_delete.code() as i8),
                    s(on_delete.desc()),
                    SqlValue::I8(on_update.code() as i8),
                    s(on_update.desc()),
                    SqlValue::Bool(c.is_not_trusted),
                ]);
            }
        }
    }
    (columns, rows)
}

fn sys_key_constraints(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "unique_index_id",
        "is_system_named",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &t.schema);
        for c in &t.constraints {
            let (ty, desc) = match &c.kind {
                ConstraintKind::PrimaryKey { .. } => ("PK", "PRIMARY_KEY_CONSTRAINT"),
                ConstraintKind::Unique { .. } => ("UQ", "UNIQUE_CONSTRAINT"),
                _ => continue,
            };
            let uniq_idx_id = t
                .indexes
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(&c.name))
                .map(|i| i.index_id)
                .unwrap_or(1);
            rows.push(vec![
                s(c.name.clone()),
                SqlValue::I32(c.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(t.object_id),
                s(ty),
                s(desc),
                s(format_timestamp_ms(c.created_at_ms)),
                s(format_timestamp_ms(c.created_at_ms)),
                SqlValue::I32(uniq_idx_id),
                SqlValue::Bool(c.is_system_named),
            ]);
        }
    }
    (columns, rows)
}

fn sys_default_constraints(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "parent_column_id",
        "definition",
        "is_system_named",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &t.schema);
        for c in &t.constraints {
            if let ConstraintKind::Default { column, expr_sql } = &c.kind {
                let col_id = t
                    .columns
                    .iter()
                    .position(|col| col.name.eq_ignore_ascii_case(column))
                    .map(|p| (p + 1) as i32)
                    .unwrap_or(0);
                rows.push(vec![
                    s(c.name.clone()),
                    SqlValue::I32(c.object_id),
                    SqlValue::Null,
                    SqlValue::I32(sid),
                    SqlValue::I32(t.object_id),
                    s("D"),
                    s("DEFAULT_CONSTRAINT"),
                    s(format_timestamp_ms(c.created_at_ms)),
                    s(format_timestamp_ms(c.created_at_ms)),
                    SqlValue::I32(col_id),
                    s(expr_sql.clone()),
                    SqlValue::Bool(c.is_system_named),
                ]);
            }
        }
    }
    (columns, rows)
}

fn sys_check_constraints(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "is_disabled",
        "definition",
        "is_system_named",
        "is_not_trusted",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let sid = schema_id_of(catalog, db, &t.schema);
        for c in &t.constraints {
            if let ConstraintKind::Check { expr_sql } = &c.kind {
                rows.push(vec![
                    s(c.name.clone()),
                    SqlValue::I32(c.object_id),
                    SqlValue::Null,
                    SqlValue::I32(sid),
                    SqlValue::I32(t.object_id),
                    s("C"),
                    s("CHECK_CONSTRAINT"),
                    s(format_timestamp_ms(c.created_at_ms)),
                    s(format_timestamp_ms(c.created_at_ms)),
                    SqlValue::Bool(c.is_disabled),
                    s(expr_sql.clone()),
                    SqlValue::Bool(c.is_system_named),
                    SqlValue::Bool(c.is_not_trusted),
                ]);
            }
        }
    }
    (columns, rows)
}

fn sys_sql_modules(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "definition",
        "uses_ansi_nulls",
        "uses_quoted_identifier",
        "is_schema_bound",
        "uses_database_collation",
        "is_recompiled",
        "null_on_null_input",
        "execute_as_principal_id",
    ]);
    let mut rows: Vec<(i32, Vec<SqlValue>)> = Vec::new();

    for v in catalog.list_views_in_db(db, None) {
        rows.push((
            v.object_id,
            vec![
                SqlValue::I32(v.object_id),
                // ADM: a view guarda só o corpo após AS; sys.sql_modules devolve o texto completo (Script as ALTER).
                s(if v.definition_sql.trim_start().to_ascii_lowercase().starts_with("create") {
                    v.definition_sql
                } else {
                    v.full_text()
                }),
                SqlValue::Bool(true),
                SqlValue::Bool(true),
                SqlValue::Bool(v.is_schema_bound),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Null,
            ],
        ));
    }

    for p in catalog.list_procedures_in_db(db, None) {
        let def = if p.definition_sql.is_empty() {
            p.body_sql
        } else {
            p.definition_sql
        };
        rows.push((
            p.object_id,
            vec![
                SqlValue::I32(p.object_id),
                s(def),
                SqlValue::Bool(true),
                SqlValue::Bool(true),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Null,
            ],
        ));
    }

    for f in catalog.list_functions_in_db(db, None) {
        let def = if f.definition_sql.is_empty() {
            f.body_sql
        } else {
            f.definition_sql
        };
        rows.push((
            f.object_id,
            vec![
                SqlValue::I32(f.object_id),
                s(def),
                SqlValue::Bool(true),
                SqlValue::Bool(true),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Null,
            ],
        ));
    }

    for tr in catalog.list_triggers_in_db(db, None) {
        let def = if tr.definition_sql.is_empty() {
            tr.body_sql
        } else {
            tr.definition_sql
        };
        rows.push((
            tr.object_id,
            vec![
                SqlValue::I32(tr.object_id),
                s(def),
                SqlValue::Bool(true),
                SqlValue::Bool(true),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Null,
            ],
        ));
    }

    rows.sort_by_key(|(oid, _)| *oid);
    (columns, rows.into_iter().map(|(_, r)| r).collect())
}

fn sys_procedures(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "is_ms_shipped",
        "is_auto_executed",
        "is_execution_replicated",
    ]);
    let rows = catalog
        .list_procedures_in_db(db, None)
        .into_iter()
        .map(|p| {
            let sid = schema_id_of(catalog, db, &p.schema);
            vec![
                s(p.name),
                SqlValue::I32(p.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("P"),
                s("SQL_STORED_PROCEDURE"),
                s(format_timestamp_ms(p.created_at_ms)),
                s(format_timestamp_ms(p.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_views(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "is_ms_shipped",
        "is_replicated",
        "has_replication_filter",
        "with_check_option",
    ]);
    let rows = catalog
        .list_views_in_db(db, None)
        .into_iter()
        .map(|v| {
            let sid = schema_id_of(catalog, db, &v.schema);
            vec![
                s(v.name),
                SqlValue::I32(v.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("V"),
                s("VIEW"),
                s(format_timestamp_ms(v.created_at_ms)),
                s(format_timestamp_ms(v.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_triggers(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "parent_class",
        "parent_class_desc",
        "parent_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "is_ms_shipped",
        "is_disabled",
        "is_not_for_replication",
        "is_instead_of_trigger",
    ]);
    let rows = catalog
        .list_triggers_in_db(db, None)
        .into_iter()
        .map(|tr| {
            let parent_id = catalog
                .get_object_id(db, &tr.table_schema, &tr.table_name)
                .unwrap_or(0);
            vec![
                s(tr.name),
                SqlValue::I32(tr.object_id),
                SqlValue::I8(1),
                s("OBJECT_OR_COLUMN"),
                SqlValue::I32(parent_id),
                s("TR"),
                s("SQL_TRIGGER"),
                s(format_timestamp_ms(tr.created_at_ms)),
                s(format_timestamp_ms(tr.modified_at_ms)),
                SqlValue::Bool(false),
                SqlValue::Bool(tr.is_disabled),
                SqlValue::Bool(false),
                SqlValue::Bool(tr.timing == TriggerTiming::InsteadOf),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_sequences(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "start_value",
        "increment",
        "minimum_value",
        "maximum_value",
        "is_cycling",
        "is_cached",
        "cache_size",
        "system_type_id",
        "user_type_id",
        "precision",
        "scale",
        "current_value",
        "is_exhausted",
    ]);
    let rows = catalog
        .list_sequences_in_db(db, None)
        .into_iter()
        .map(|seq| {
            let sid = schema_id_of(catalog, db, &seq.schema);
            let type_id = system_type_id_for_name(&seq.data_type) as i32;
            let (_, prec, scale) = parse_type_attributes(&seq.data_type);
            let is_exhausted = if seq.is_cycling || !seq.has_generated {
                false
            } else if seq.increment > 0 {
                seq.current_value
                    .checked_add(seq.increment)
                    .map(|n| n > seq.max_value)
                    .unwrap_or(true)
            } else {
                seq.current_value
                    .checked_add(seq.increment)
                    .map(|n| n < seq.min_value)
                    .unwrap_or(true)
            };
            vec![
                s(seq.name),
                SqlValue::I32(seq.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("SO"),
                s("SEQUENCE_OBJECT"),
                s(format_timestamp_ms(seq.created_at_ms)),
                s(format_timestamp_ms(seq.modified_at_ms)),
                SqlValue::I64(seq.start_value),
                SqlValue::I64(seq.increment),
                SqlValue::I64(seq.min_value),
                SqlValue::I64(seq.max_value),
                SqlValue::Bool(seq.is_cycling),
                SqlValue::Bool(false),
                SqlValue::Null,
                SqlValue::I32(type_id),
                SqlValue::I32(type_id),
                SqlValue::I16(prec as i16),
                SqlValue::I16(scale as i16),
                SqlValue::I64(seq.current_value),
                SqlValue::Bool(is_exhausted),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_synonyms(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "base_object_name",
    ]);
    let rows = catalog
        .list_synonyms_in_db(db, None)
        .into_iter()
        .map(|syn| {
            let sid = schema_id_of(catalog, db, &syn.schema);
            vec![
                s(syn.name),
                SqlValue::I32(syn.object_id),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("SN"),
                s("SYNONYM"),
                s(format_timestamp_ms(syn.created_at_ms)),
                s(format_timestamp_ms(syn.modified_at_ms)),
                s(syn.target_name),
            ]
        })
        .collect();
    (columns, rows)
}

fn info_schema_tables(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&["TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "TABLE_TYPE"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        rows.push(vec![
            s(db_name.clone()),
            s(t.schema),
            s(t.name),
            s("BASE TABLE"),
        ]);
    }
    for v in catalog.list_views_in_db(db, None) {
        rows.push(vec![
            s(db_name.clone()),
            s(v.schema),
            s(v.name),
            s("VIEW"),
        ]);
    }
    (columns, rows)
}

fn info_schema_columns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "COLUMN_NAME",
        "ORDINAL_POSITION",
        "COLUMN_DEFAULT",
        "IS_NULLABLE",
        "DATA_TYPE",
        "CHARACTER_MAXIMUM_LENGTH",
        "NUMERIC_PRECISION",
        "NUMERIC_SCALE",
        "COLLATION_NAME",
    ]);
    let mut rows = Vec::new();

    for t in catalog.list_tables_in_db(db, None) {
        for (idx, col) in t.columns.iter().enumerate() {
            let base = base_type_name(&col.type_name);
            let (parsed_len, parsed_prec, parsed_scale) = parse_type_attributes(&col.type_name);
            let max_len = if col.max_length != 0 {
                col.max_length
            } else {
                parsed_len
            };
            let prec = if col.precision != 0 {
                col.precision
            } else {
                parsed_prec
            };
            let scale = if col.scale != 0 {
                col.scale
            } else {
                parsed_scale
            };
            let char_max_len = if is_character_type(&col.type_name) {
                if max_len == -1 {
                    SqlValue::I32(-1)
                } else if matches!(base.as_str(), "nchar" | "nvarchar") {
                    SqlValue::I32((max_len / 2) as i32)
                } else {
                    SqlValue::I32(max_len as i32)
                }
            } else {
                SqlValue::Null
            };
            let num_prec = if prec > 0 && !is_character_type(&col.type_name) {
                SqlValue::I16(prec as i16)
            } else {
                SqlValue::Null
            };
            let num_scale = if prec > 0 && !is_character_type(&col.type_name) {
                SqlValue::I16(scale as i16)
            } else {
                SqlValue::Null
            };
            let def_val = match &col.default_expr {
                Some(expr) => s(expr.clone()),
                None => SqlValue::Null,
            };
            let coll_val = if col.collation.is_empty() {
                SqlValue::Null
            } else {
                s(col.collation.clone())
            };
            rows.push(vec![
                s(db_name.clone()),
                s(t.schema.clone()),
                s(t.name.clone()),
                s(col.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                def_val,
                s(if col.nullable { "YES" } else { "NO" }),
                s(base),
                char_max_len,
                num_prec,
                num_scale,
                coll_val,
            ]);
        }
    }

    for v in catalog.list_views_in_db(db, None) {
        for (idx, col) in v.columns.iter().enumerate() {
            let base = base_type_name(&col.type_name);
            let (parsed_len, parsed_prec, parsed_scale) = parse_type_attributes(&col.type_name);
            let max_len = if col.max_length != 0 {
                col.max_length
            } else {
                parsed_len
            };
            let prec = if col.precision != 0 {
                col.precision
            } else {
                parsed_prec
            };
            let scale = if col.scale != 0 {
                col.scale
            } else {
                parsed_scale
            };
            let char_max_len = if is_character_type(&col.type_name) {
                if max_len == -1 {
                    SqlValue::I32(-1)
                } else if matches!(base.as_str(), "nchar" | "nvarchar") {
                    SqlValue::I32((max_len / 2) as i32)
                } else {
                    SqlValue::I32(max_len as i32)
                }
            } else {
                SqlValue::Null
            };
            let num_prec = if prec > 0 && !is_character_type(&col.type_name) {
                SqlValue::I16(prec as i16)
            } else {
                SqlValue::Null
            };
            let num_scale = if prec > 0 && !is_character_type(&col.type_name) {
                SqlValue::I16(scale as i16)
            } else {
                SqlValue::Null
            };
            let coll_val = if col.collation.is_empty() {
                SqlValue::Null
            } else {
                s(col.collation.clone())
            };
            rows.push(vec![
                s(db_name.clone()),
                s(v.schema.clone()),
                s(v.name.clone()),
                s(col.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                SqlValue::Null,
                s(if col.nullable { "YES" } else { "NO" }),
                s(base),
                char_max_len,
                num_prec,
                num_scale,
                coll_val,
            ]);
        }
    }

    (columns, rows)
}

fn info_schema_schemata(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "CATALOG_NAME",
        "SCHEMA_NAME",
        "SCHEMA_OWNER",
        "DEFAULT_CHARACTER_SET_CATALOG",
        "DEFAULT_CHARACTER_SET_SCHEMA",
        "DEFAULT_CHARACTER_SET_NAME",
    ]);
    let rows = catalog
        .list_schemas_in_db(db)
        .into_iter()
        .map(|sc| {
            let owner = match sc.schema_id {
                1 => "dbo",
                2 => "guest",
                3 => "INFORMATION_SCHEMA",
                4 => "sys",
                _ => "dbo",
            };
            vec![
                s(db_name.clone()),
                s(sc.name),
                s(owner),
                SqlValue::Null,
                SqlValue::Null,
                s("iso_1"),
            ]
        })
        .collect();
    (columns, rows)
}

fn info_schema_views(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "VIEW_DEFINITION",
        "CHECK_OPTION",
        "IS_UPDATABLE",
    ]);
    let rows = catalog
        .list_views_in_db(db, None)
        .into_iter()
        .map(|v| {
            vec![
                s(db_name.clone()),
                s(v.schema),
                s(v.name),
                s(v.definition_sql),
                s("NONE"),
                s("NO"),
            ]
        })
        .collect();
    (columns, rows)
}

fn info_schema_routines(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "SPECIFIC_CATALOG",
        "SPECIFIC_SCHEMA",
        "SPECIFIC_NAME",
        "ROUTINE_CATALOG",
        "ROUTINE_SCHEMA",
        "ROUTINE_NAME",
        "ROUTINE_TYPE",
        "DATA_TYPE",
        "ROUTINE_BODY",
        "ROUTINE_DEFINITION",
        "CREATED",
        "LAST_ALTERED",
    ]);
    let mut rows = Vec::new();
    for p in catalog.list_procedures_in_db(db, None) {
        let def = if p.definition_sql.is_empty() {
            p.body_sql
        } else {
            p.definition_sql
        };
        rows.push(vec![
            s(db_name.clone()),
            s(p.schema.clone()),
            s(p.name.clone()),
            s(db_name.clone()),
            s(p.schema),
            s(p.name),
            s("PROCEDURE"),
            SqlValue::Null,
            s("SQL"),
            s(def),
            s(format_timestamp_ms(p.created_at_ms)),
            s(format_timestamp_ms(p.modified_at_ms)),
        ]);
    }
    for f in catalog.list_functions_in_db(db, None) {
        let def = if f.definition_sql.is_empty() {
            f.body_sql
        } else {
            f.definition_sql
        };
        rows.push(vec![
            s(db_name.clone()),
            s(f.schema.clone()),
            s(f.name.clone()),
            s(db_name.clone()),
            s(f.schema),
            s(f.name),
            s("FUNCTION"),
            s(base_type_name(&f.return_type)),
            s("SQL"),
            s(def),
            s(format_timestamp_ms(f.created_at_ms)),
            s(format_timestamp_ms(f.modified_at_ms)),
        ]);
    }
    (columns, rows)
}

fn info_schema_table_constraints(
    catalog: &CatalogManager,
    db: &str,
) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "CONSTRAINT_CATALOG",
        "CONSTRAINT_SCHEMA",
        "CONSTRAINT_NAME",
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "CONSTRAINT_TYPE",
        "IS_DEFERRABLE",
        "INITIALLY_DEFERRED",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            let ctype = match &c.kind {
                ConstraintKind::PrimaryKey { .. } => "PRIMARY KEY",
                ConstraintKind::Unique { .. } => "UNIQUE",
                ConstraintKind::ForeignKey { .. } => "FOREIGN KEY",
                ConstraintKind::Check { .. } => "CHECK",
                ConstraintKind::Default { .. } => continue,
            };
            rows.push(vec![
                s(db_name.clone()),
                s(c.schema.clone()),
                s(c.name.clone()),
                s(db_name.clone()),
                s(t.schema.clone()),
                s(t.name.clone()),
                s(ctype),
                s("NO"),
                s("NO"),
            ]);
        }
    }
    (columns, rows)
}

fn info_schema_key_column_usage(catalog: &CatalogManager, db: &str) -> ViewData {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "CONSTRAINT_CATALOG",
        "CONSTRAINT_SCHEMA",
        "CONSTRAINT_NAME",
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "COLUMN_NAME",
        "ORDINAL_POSITION",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            let cols_of = match &c.kind {
                ConstraintKind::PrimaryKey { columns, .. }
                | ConstraintKind::Unique { columns, .. }
                | ConstraintKind::ForeignKey { columns, .. } => columns,
                _ => continue,
            };
            for (i, col) in cols_of.iter().enumerate() {
                rows.push(vec![
                    s(db_name.clone()),
                    s(c.schema.clone()),
                    s(c.name.clone()),
                    s(db_name.clone()),
                    s(t.schema.clone()),
                    s(t.name.clone()),
                    s(col.clone()),
                    SqlValue::I32((i + 1) as i32),
                ]);
            }
        }
    }
    (columns, rows)
}

fn info_schema_referential_constraints(catalog: &CatalogManager, db: &str) -> ViewData {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "CONSTRAINT_CATALOG",
        "CONSTRAINT_SCHEMA",
        "CONSTRAINT_NAME",
        "UNIQUE_CONSTRAINT_CATALOG",
        "UNIQUE_CONSTRAINT_SCHEMA",
        "UNIQUE_CONSTRAINT_NAME",
        "MATCH_OPTION",
        "UPDATE_RULE",
        "DELETE_RULE",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            if let ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, on_delete, on_update, .. } = &c.kind {
                let uq = catalog.get_table_in_db(db, ref_schema, ref_table).and_then(|rt| {
                    rt.constraints.iter().find(|rc| match &rc.kind {
                        ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => {
                            columns.len() == ref_columns.len()
                                && columns.iter().zip(ref_columns).all(|(a, b)| a.eq_ignore_ascii_case(b))
                        }
                        _ => false,
                    })
                    .map(|rc| (rc.schema.clone(), rc.name.clone()))
                });
                let (us, un) = match uq {
                    Some((a, b)) => (s(a), s(b)),
                    None => (nul(), nul()),
                };
                rows.push(vec![
                    s(db_name.clone()),
                    s(c.schema.clone()),
                    s(c.name.clone()),
                    if matches!(us, SqlValue::Null) { nul() } else { s(db_name.clone()) },
                    us,
                    un,
                    s("SIMPLE"),
                    s(on_update.desc().replace('_', " ")),
                    s(on_delete.desc().replace('_', " ")),
                ]);
            }
        }
    }
    (columns, rows)
}

fn info_schema_check_constraints(catalog: &CatalogManager, db: &str) -> ViewData {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&["CONSTRAINT_CATALOG", "CONSTRAINT_SCHEMA", "CONSTRAINT_NAME", "CHECK_CLAUSE"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            if let ConstraintKind::Check { expr_sql } = &c.kind {
                rows.push(vec![s(db_name.clone()), s(c.schema.clone()), s(c.name.clone()), s(expr_sql.clone())]);
            }
        }
    }
    (columns, rows)
}

fn info_schema_constraint_column_usage(catalog: &CatalogManager, db: &str) -> ViewData {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "TABLE_CATALOG",
        "TABLE_SCHEMA",
        "TABLE_NAME",
        "COLUMN_NAME",
        "CONSTRAINT_CATALOG",
        "CONSTRAINT_SCHEMA",
        "CONSTRAINT_NAME",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            // FK reports the referenced table/columns; others report the owning table.
            let (tsch, tname, cols_of): (String, String, Vec<String>) = match &c.kind {
                ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => {
                    (t.schema.clone(), t.name.clone(), columns.clone())
                }
                ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, .. } => {
                    (ref_schema.clone(), ref_table.clone(), ref_columns.clone())
                }
                ConstraintKind::Default { column, .. } => (t.schema.clone(), t.name.clone(), vec![column.clone()]),
                // ponytail: CHECK column list not extracted from the expression; reports no columns.
                ConstraintKind::Check { .. } => continue,
            };
            for col in cols_of {
                rows.push(vec![
                    s(db_name.clone()),
                    s(tsch.clone()),
                    s(tname.clone()),
                    s(col),
                    s(db_name.clone()),
                    s(c.schema.clone()),
                    s(c.name.clone()),
                ]);
            }
        }
    }
    (columns, rows)
}

// CAT: sys.extended_properties (class 0 database, 1 object/column, 3 schema).
fn sys_extended_properties(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&["class", "class_desc", "major_id", "minor_id", "name", "value"]);
    let rows = catalog
        .list_extended_properties(db)
        .into_iter()
        .map(|p| {
            let desc = match p.class {
                0 => "DATABASE",
                3 => "SCHEMA",
                _ => "OBJECT_OR_COLUMN",
            };
            vec![SqlValue::I8(p.class as i8), s(desc), i32v(p.major_id), i32v(p.minor_id), s(p.name), s(p.value)]
        })
        .collect();
    (columns, rows)
}

/// `master.dbo.spt_values` (type 'L' = lock modes used by `Server.EnumLocks`).
fn sys_spt_values() -> ViewData {
    let columns = cols(&["name", "number", "type", "low", "high", "status"]);
    let names = [
        "NULL", "Sch-S", "Sch-M", "S", "U", "X", "IS", "IU", "IX", "SIU", "SIX", "UIX", "BU", "RangeS-S", "RangeS-U",
        "RangeI-N", "RangeI-S", "RangeI-U", "RangeI-X", "RangeX-S", "RangeX-U", "RangeX-X",
    ];
    let rows = names
        .iter()
        .enumerate()
        .map(|(i, n)| vec![s(*n), i32v(i as i32 + 1), s("L"), nul(), nul(), nul()])
        .collect();
    (columns, rows)
}

fn sys_sysforeignkeys(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&["constid", "fkeyid", "rkeyid", "fkey", "rkey", "keyno"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            if let ConstraintKind::ForeignKey { columns: fc, ref_schema, ref_table, ref_columns, .. } = &c.kind {
                let rt = catalog.get_table_in_db(db, ref_schema, ref_table);
                for (i, col) in fc.iter().enumerate() {
                    let pid = t.columns.iter().position(|x| x.name.eq_ignore_ascii_case(col)).map_or(0, |p| p as i16 + 1);
                    let rid = rt
                        .and_then(|r| ref_columns.get(i).and_then(|rc| r.columns.iter().position(|x| x.name.eq_ignore_ascii_case(rc))))
                        .map_or(0, |p| p as i16 + 1);
                    rows.push(vec![
                        i32v(c.object_id),
                        i32v(t.object_id),
                        i32v(rt.map_or(0, |r| r.object_id)),
                        SqlValue::I16(pid),
                        SqlValue::I16(rid),
                        SqlValue::I16(i as i16 + 1),
                    ]);
                }
            }
        }
    }
    (columns, rows)
}

fn sys_sysconstraints(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&["constid", "id", "colid", "spare1", "status", "actions", "error"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            let status = match &c.kind {
                ConstraintKind::PrimaryKey { .. } => 1,
                ConstraintKind::Unique { .. } => 2,
                ConstraintKind::ForeignKey { .. } => 3,
                ConstraintKind::Check { .. } => 4,
                ConstraintKind::Default { .. } => 5,
            };
            rows.push(vec![i32v(c.object_id), i32v(t.object_id), SqlValue::I16(0), SqlValue::I8(0), i32v(status), i32v(0), i32v(0)]);
        }
    }
    (columns, rows)
}

fn sys_sysindexkeys(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&["id", "indid", "colid", "keyno"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for idx in &t.indexes {
            for (k, ic) in idx.columns.iter().enumerate() {
                let cid = t.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&ic.name)).map_or(0, |p| p as i16 + 1);
                rows.push(vec![i32v(t.object_id), SqlValue::I16(idx.index_id as i16), SqlValue::I16(cid), SqlValue::I16(k as i16 + 1)]);
            }
        }
    }
    (columns, rows)
}

fn info_schema_parameters(catalog: &CatalogManager, db: &str) -> ViewData {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&[
        "SPECIFIC_CATALOG", "SPECIFIC_SCHEMA", "SPECIFIC_NAME", "ORDINAL_POSITION", "PARAMETER_MODE", "IS_RESULT",
        "AS_LOCATOR", "PARAMETER_NAME", "DATA_TYPE", "CHARACTER_MAXIMUM_LENGTH", "CHARACTER_OCTET_LENGTH",
        "NUMERIC_PRECISION", "NUMERIC_PRECISION_RADIX", "NUMERIC_SCALE",
        "USER_DEFINED_TYPE_CATALOG", "USER_DEFINED_TYPE_SCHEMA", "USER_DEFINED_TYPE_NAME",
    ]);
    let mut rows = Vec::new();
    let mut add = |schema: &str, name: &str, params: &[crate::ParamMeta]| {
        for (i, p) in params.iter().enumerate() {
            let plain = p.type_name.trim().replace(['[', ']'], "");
            let (type_schema, type_name) = plain.rsplit_once('.').map_or((None, plain.as_str()), |(sch, n)| (Some(sch), n));
            let user_type = catalog.find_user_type(db, type_schema, type_name);
            // Tipo do usuário: DATA_TYPE é o tipo base, ou `table type`.
            let declared = user_type.filter(|ty| !ty.is_table_type && !ty.base_type.is_empty()).map_or(p.type_name.as_str(), |ty| ty.base_type.as_str());
            let base = if user_type.is_some_and(|ty| ty.is_table_type) { "table type".into() } else { base_type_name(declared) };
            let (ml, prec, sc) = parse_type_attributes(declared);
            let chr = is_character_type(declared);
            let clen = if !chr { nul() } else if ml == -1 { i32v(-1) } else if matches!(base.as_str(), "nchar" | "nvarchar") { i32v(ml as i32 / 2) } else { i32v(ml as i32) };
            let octet = if !chr { nul() } else if ml == -1 { i32v(-1) } else { i32v(ml as i32) };
            rows.push(vec![
                s(db_name.clone()), s(schema), s(name), i32v(i as i32 + 1),
                s(if p.is_output { "INOUT" } else { "IN" }), s("NO"), s("NO"), s(p.name.clone()), s(base),
                clen, octet,
                if !chr && prec > 0 { SqlValue::I8(prec as i8) } else { nul() },
                if !chr && prec > 0 { SqlValue::I16(10) } else { nul() },
                if !chr && prec > 0 { i32v(sc as i32) } else { nul() },
                user_type.map_or_else(nul, |_| s(db_name.clone())),
                user_type.map_or_else(nul, |ty| s(ty.schema.clone())),
                user_type.map_or_else(nul, |ty| s(ty.name.clone())),
            ]);
        }
    };
    for p in catalog.list_procedures_in_db(db, None) {
        add(&p.schema, &p.name, &p.params);
    }
    for f in catalog.list_functions_in_db(db, None) {
        add(&f.schema, &f.name, &f.params);
    }
    (columns, rows)
}

fn info_schema_constraint_table_usage(catalog: &CatalogManager, db: &str) -> ViewData {
    let db_name = canonical_db_name(catalog, db);
    let columns = cols(&["TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "CONSTRAINT_CATALOG", "CONSTRAINT_SCHEMA", "CONSTRAINT_NAME"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            rows.push(vec![s(db_name.clone()), s(t.schema.clone()), s(t.name.clone()), s(db_name.clone()), s(c.schema.clone()), s(c.name.clone())]);
        }
    }
    (columns, rows)
}

fn sys_stats(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&[
        "object_id",
        "name",
        "stats_id",
        "auto_created",
        "user_created",
        "no_recompute",
        "has_filter",
        "filter_definition",
        "is_temporary",
        "is_incremental",
        "has_persisted_sample",
        "stats_generation_method",
        "stats_generation_method_desc",
        "auto_drop",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for idx in &t.indexes {
            rows.push(vec![
                i32v(t.object_id),
                s(idx.name.clone()),
                i32v(idx.index_id),
                b0(),
                b0(),
                b0(),
                SqlValue::Bool(idx.filter_expr.is_some()),
                idx.filter_expr.clone().map(SqlValue::String).unwrap_or(SqlValue::Null),
                b0(),
                b0(),
                b0(),
                i32v(0),
                s("SYSTEM"),
                b0(),
            ]);
        }
    }
    (columns, rows)
}

fn sys_stats_columns(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&["object_id", "stats_id", "stats_column_id", "column_id"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for idx in &t.indexes {
            for (k, ic) in idx.columns.iter().enumerate() {
                let col_id = t
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&ic.name))
                    .map(|p| (p + 1) as i32)
                    .unwrap_or(0);
                rows.push(vec![i32v(t.object_id), i32v(idx.index_id), i32v((k + 1) as i32), i32v(col_id)]);
            }
        }
    }
    (columns, rows)
}

fn sys_allocation_units(catalog: &CatalogManager, db: &str) -> ViewData {
    let columns = cols(&[
        "allocation_unit_id",
        "type",
        "type_desc",
        "container_id",
        "data_space_id",
        "total_pages",
        "used_pages",
        "data_pages",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let skey = catalog
            .storage_key_for(db, &t.schema, &t.name)
            .unwrap_or_else(|| t.storage_key.clone());
        let pages = catalog.storage_ref().table_pages(&skey).map(|p| p.len() as i64).unwrap_or(1);
        rows.push(vec![
            SqlValue::I64(t.object_id as i64),
            i8v(1),
            s("IN_ROW_DATA"),
            SqlValue::I64(t.object_id as i64),
            i32v(1),
            SqlValue::I64(pages),
            SqlValue::I64(pages),
            SqlValue::I64(pages),
        ]);
    }
    (columns, rows)
}

fn sys_sysindexes(catalog: &CatalogManager, db: &str, count: &dyn Fn(&str) -> i64) -> ViewData {
    let columns = cols(&[
        "id",
        "status",
        "first",
        "indid",
        "root",
        "minlen",
        "keycnt",
        "groupid",
        "dpages",
        "reserved",
        "used",
        "rowcnt",
        "rowmodctr",
        "reserved3",
        "reserved4",
        "xmaxlen",
        "maxirow",
        "OrigFillFactor",
        "StatVersion",
        "reserved2",
        "FirstIAM",
        "impid",
        "lockflags",
        "pgmodctr",
        "keys",
        "name",
        "statblob",
        "maxlen",
        "rows",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let skey = catalog
            .storage_key_for(db, &t.schema, &t.name)
            .unwrap_or_else(|| t.storage_key.clone());
        let row_cnt = count(&skey);
        let pages = catalog.storage_ref().table_pages(&skey).map(|p| p.len() as i32).unwrap_or(1);
        let mk = |indid: i32, name: SqlValue, keycnt: i16| {
            vec![
                i32v(t.object_id),
                i32v(0),
                SqlValue::Bytes(vec![0; 6]),
                SqlValue::I16(indid as i16),
                SqlValue::Bytes(vec![0; 6]),
                SqlValue::I16(0),
                SqlValue::I16(keycnt),
                SqlValue::I16(1),
                i32v(pages),
                i32v(pages),
                i32v(pages),
                SqlValue::I64(row_cnt),
                i32v(0),
                i32v(0),
                SqlValue::I16(0),
                SqlValue::I16(0),
                SqlValue::I16(0),
                SqlValue::I8(0),
                i32v(0),
                i32v(0),
                SqlValue::Bytes(vec![0; 6]),
                SqlValue::I16(0),
                i32v(0),
                i32v(0),
                nul(),
                name,
                nul(),
                SqlValue::I16(0),
                SqlValue::I32(row_cnt as i32),
            ]
        };
        if !t.indexes.iter().any(|i| i.is_clustered) {
            rows.push(mk(0, nul(), 0));
        }
        for idx in &t.indexes {
            rows.push(mk(idx.index_id, s(idx.name.clone()), idx.columns.len() as i16));
        }
    }
    (columns, rows)
}

fn sys_master_files(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "database_id",
        "file_id",
        "type",
        "type_desc",
        "name",
        "physical_name",
        "state",
        "state_desc",
        "size",
        "max_size",
        "growth",
        "data_space_id",
    ]);
    let data_dir = catalog.data_dir().display().to_string();
    let mut rows = Vec::new();
    for d in catalog.list_databases() {
        rows.push(vec![
            SqlValue::I32(d.database_id),
            SqlValue::I32(1),
            SqlValue::I8(0),
            s("ROWS"),
            s(d.name.clone()),
            s(format!("{}/casdata.db", data_dir)),
            SqlValue::I8(0),
            s("ONLINE"),
            SqlValue::I32(1024),
            SqlValue::I32(-1),
            SqlValue::I32(128),
            SqlValue::I32(1),
        ]);
        rows.push(vec![
            SqlValue::I32(d.database_id),
            SqlValue::I32(2),
            SqlValue::I8(1),
            s("LOG"),
            s(format!("{}_log", d.name)),
            s(format!("{}/caswal.log", data_dir)),
            SqlValue::I8(0),
            s("ONLINE"),
            SqlValue::I32(256),
            SqlValue::I32(-1),
            SqlValue::I32(64),
            SqlValue::I32(0),
        ]);
    }
    (columns, rows)
}

fn sys_sysfiles(catalog: &CatalogManager, db: &str) -> ViewData {
    let (names, rows) = sys_database_files(catalog, db);
    let order = ["file_id", "data_space_id", "size", "max_size", "growth", "state", "name", "physical_name"]
        .map(|name| names.iter().position(|column| column == name).expect("coluna de sys.database_files"));
    let rows = rows.into_iter().map(|row| order.iter().map(|&i| row[i].clone()).collect()).collect();
    (cols(&["fileid", "groupid", "size", "maxsize", "growth", "status", "name", "filename"]), rows)
}

fn sys_systypes(catalog: &CatalogManager, db: &str) -> ViewData {
    let (mut names, mut rows) = sys_types(catalog, db);
    let legacy = [("xtype", "system_type_id"), ("xusertype", "user_type_id"), ("uid", "schema_id"), ("length", "max_length"),
        ("prec", "precision"), ("tdefault", "default_object_id"), ("domain", "rule_object_id"), ("allownulls", "is_nullable"), ("collation", "collation_name")]
        .map(|(old, new)| (old, names.iter().position(|column| column == new).expect("coluna de sys.types")));
    for (old, i) in legacy {
        names.push(old.into());
        for row in &mut rows { row.push(row[i].clone()); }
    }
    (names, rows)
}

/// Texto dos módulos em partes de 4000 caracteres, como no SQL Server.
fn sys_syscomments(catalog: &CatalogManager, db: &str) -> ViewData {
    let mut rows = Vec::new();
    for module in sys_sql_modules(catalog, db).1 {
        let text = match &module[1] { SqlValue::String(text) => Some(text.chars().collect::<Vec<_>>()), _ => None };
        let parts: Vec<SqlValue> = text.as_ref().map_or_else(|| vec![SqlValue::Null], |text| text.chunks(4000).map(|part| s(part.iter().collect::<String>())).collect());
        for (i, part) in parts.into_iter().enumerate() {
            rows.push(vec![
                module[0].clone(), SqlValue::I16(1), SqlValue::I16(i as i16 + 1), SqlValue::I16(if text.is_some() { 0 } else { 1 }), nul(),
                SqlValue::I16(if text.is_some() { 2 } else { 6 }), SqlValue::I16(0), SqlValue::Bool(text.is_none()), b0(), part,
            ]);
        }
    }
    (cols(&["id", "number", "colid", "status", "ctext", "texttype", "language", "encrypted", "compressed", "text"]), rows)
}

fn sys_database_files(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let db_name = canonical_db_name(catalog, db);
    let data_dir = catalog.data_dir().display().to_string();
    let columns = cols(&[
        "file_id",
        "type",
        "type_desc",
        "name",
        "physical_name",
        "state",
        "state_desc",
        "size",
        "max_size",
        "growth",
        "data_space_id",
    ]);
    let rows = vec![
        vec![
            SqlValue::I32(1),
            SqlValue::I8(0),
            s("ROWS"),
            s(db_name.clone()),
            s(format!("{}/casdata.db", data_dir)),
            SqlValue::I8(0),
            s("ONLINE"),
            SqlValue::I32(1024),
            SqlValue::I32(-1),
            SqlValue::I32(128),
            SqlValue::I32(1),
        ],
        vec![
            SqlValue::I32(2),
            SqlValue::I8(1),
            s("LOG"),
            s(format!("{}_log", db_name)),
            s(format!("{}/caswal.log", data_dir)),
            SqlValue::I8(0),
            s("ONLINE"),
            SqlValue::I32(256),
            SqlValue::I32(-1),
            SqlValue::I32(64),
            SqlValue::I32(0),
        ],
    ];
    (columns, rows)
}

fn empty_view(col_names: &[&str]) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    (cols(col_names), Vec::new())
}

/// Amostra local, mantida fora do catálogo persistido e do log Raft.
pub struct HaStatus {
    pub group_id: [u8; 16],
    pub node_id: u64,
    pub leader: Option<u64>,
    pub term: u64,
    pub committed: Option<u64>,
    pub quorum_committed: Option<u64>,
    pub applied: Option<u64>,
    pub quorum_recent: Option<bool>,
    pub replicas: Vec<HaReplica>,
}

pub struct HaReplica {
    pub id: u64,
    pub server_name: Option<String>,
    pub raft_addr: String,
    pub voter: bool,
    pub connected: Option<bool>,
    pub replicated: Option<u64>,
    pub entries_behind: Option<u64>,
    pub log_lost: Option<bool>,
}

pub fn hadr_columns(view: &str) -> Option<&'static [(&'static str, SqlType)]> {
    use SqlType::{BigInt, Bit, DateTime, Int, NVarChar, SmallInt, TinyInt, UniqueIdentifier, VarBinary, VarChar};
    const DESC: SqlType = NVarChar { max: Some(60) };
    const QUORUM_DESC: SqlType = VarChar { max: Some(50) };
    const REPLICA_NAME: SqlType = NVarChar { max: Some(256) };
    const LSN: SqlType = SqlType::Numeric { precision: 25, scale: 0 };
    Some(match view {
        "availability_groups" => &[
            ("group_id", UniqueIdentifier), ("name", NVarChar { max: Some(128) }), ("resource_id", NVarChar { max: Some(40) }),
            ("resource_group_id", NVarChar { max: Some(40) }), ("failure_condition_level", Int), ("health_check_timeout", Int),
            ("automated_backup_preference", TinyInt), ("automated_backup_preference_desc", DESC), ("version", SmallInt),
            ("basic_features", Bit), ("dtc_support", Bit), ("db_failover", Bit), ("is_distributed", Bit),
            ("cluster_type", TinyInt), ("cluster_type_desc", DESC),
        ],
        "availability_replicas" => &[
            ("replica_id", UniqueIdentifier), ("group_id", UniqueIdentifier), ("replica_metadata_id", Int),
            ("replica_server_name", REPLICA_NAME), ("owner_sid", VarBinary { max: Some(85) }), ("endpoint_url", REPLICA_NAME),
            ("availability_mode", TinyInt), ("availability_mode_desc", DESC), ("failover_mode", TinyInt), ("failover_mode_desc", DESC),
        ],
        "availability_databases_cluster" => &[
            ("group_id", UniqueIdentifier), ("group_database_id", UniqueIdentifier), ("database_name", NVarChar { max: Some(128) }),
        ],
        "availability_group_listeners" => &[
            ("group_id", UniqueIdentifier), ("listener_id", NVarChar { max: Some(36) }), ("dns_name", NVarChar { max: Some(63) }),
            ("port", Int), ("is_conformant", Bit), ("ip_configuration_string_from_cluster", NVarChar { max: None }),
            ("is_distributed_network_name", Bit),
        ],
        "availability_group_listener_ip_addresses" => &[
            ("listener_id", NVarChar { max: Some(36) }), ("ip_address", NVarChar { max: Some(48) }),
            ("ip_subnet_mask", NVarChar { max: Some(15) }), ("is_dhcp", Bit), ("network_subnet_ip", NVarChar { max: Some(48) }),
            ("network_subnet_prefix_length", Int), ("network_subnet_ipv4_mask", NVarChar { max: Some(45) }),
            ("state", TinyInt), ("state_desc", DESC),
        ],
        "availability_read_only_routing_lists" => &[
            ("replica_id", UniqueIdentifier), ("routing_priority", Int), ("read_only_replica_id", UniqueIdentifier),
        ],
        "dm_hadr_availability_group_states" => &[
            ("group_id", UniqueIdentifier), ("primary_replica", VarChar { max: Some(128) }), ("primary_recovery_health", TinyInt),
            ("primary_recovery_health_desc", DESC), ("secondary_recovery_health", TinyInt), ("secondary_recovery_health_desc", DESC),
            ("synchronization_health", TinyInt), ("synchronization_health_desc", DESC),
        ],
        "dm_hadr_availability_replica_states" => &[
            ("replica_id", UniqueIdentifier), ("group_id", UniqueIdentifier), ("is_local", Bit), ("role", TinyInt), ("role_desc", DESC),
            ("operational_state", TinyInt), ("operational_state_desc", DESC), ("connected_state", TinyInt), ("connected_state_desc", DESC),
            ("recovery_health", TinyInt), ("recovery_health_desc", DESC), ("synchronization_health", TinyInt), ("synchronization_health_desc", DESC),
            ("current_configuration_commit_start_time_utc", DateTime), ("raft_node_id", BigInt), ("raft_term", BigInt),
            ("raft_is_voter", Bit), ("raft_committed_index", BigInt), ("raft_applied_index", BigInt), ("raft_log_lost", Bit),
        ],
        "dm_hadr_availability_replica_cluster_states" => &[
            ("replica_id", UniqueIdentifier), ("replica_server_name", REPLICA_NAME), ("group_id", UniqueIdentifier),
            ("join_state", TinyInt), ("join_state_desc", DESC),
        ],
        "dm_hadr_database_replica_states" => &[
            ("database_id", Int), ("group_id", UniqueIdentifier), ("replica_id", UniqueIdentifier), ("group_database_id", UniqueIdentifier),
            ("is_local", Bit), ("is_primary_replica", Bit), ("synchronization_state", TinyInt), ("synchronization_state_desc", DESC),
            ("is_commit_participant", Bit), ("synchronization_health", TinyInt), ("synchronization_health_desc", DESC),
            ("database_state", TinyInt), ("database_state_desc", DESC), ("is_suspended", Bit), ("last_hardened_lsn", LSN),
            ("last_redone_lsn", LSN), ("quorum_commit_lsn", LSN), ("log_send_queue_size", BigInt), ("redo_queue_size", BigInt),
            ("secondary_lag_seconds", BigInt), ("raft_entries_behind", BigInt),
        ],
        "dm_hadr_cluster" => &[
            ("cluster_name", NVarChar { max: Some(128) }), ("quorum_type", TinyInt), ("quorum_type_desc", QUORUM_DESC),
            ("quorum_state", TinyInt), ("quorum_state_desc", QUORUM_DESC),
        ],
        "dm_hadr_cluster_members" => &[
            ("member_name", REPLICA_NAME), ("member_type", TinyInt), ("member_type_desc", DESC),
            ("member_state", TinyInt), ("member_state_desc", DESC), ("number_of_quorum_votes", Int),
        ],
        _ => return None,
    })
}

/// As colunas `*_lsn` expõem índices Raft quando existe uma fronteira correspondente.
pub fn hadr_rows(catalog: &CatalogManager, view: &str, ha: &HaStatus) -> Vec<Vec<SqlValue>> {
    let null = || SqlValue::Null;
    let coded = |value: Option<(u8, &str)>| value.map_or([SqlValue::Null, SqlValue::Null], |(code, desc)| [SqlValue::I8(code as i8), s(desc)]);
    let index = |value: Option<u64>| value.and_then(|value| i64::try_from(value).ok()).map_or(SqlValue::Null, SqlValue::I64);
    let lsn = |value: Option<u64>| value.map_or(SqlValue::Null, |value| SqlValue::Decimal { value: i128::from(value), scale: 0 });
    let created = catalog.availability_group();
    let group_id = created.map_or(ha.group_id, |group| group.id.into_bytes());
    let group = SqlValue::Guid(group_id);
    let derived = |tag, id: u64| {
        let mut guid = group_id;
        guid[0] ^= tag;
        for (byte, id_byte) in guid[8..].iter_mut().zip(id.to_be_bytes()) { *byte ^= id_byte; }
        SqlValue::Guid(guid)
    };
    let server_name = |replica: &HaReplica| created.and_then(|group| group.replica(replica.id)).map(|known| known.name.as_str())
        .or(replica.server_name.as_deref()).map_or(SqlValue::Null, s);
    let health = |replica: &HaReplica| match (replica.log_lost, replica.connected, replica.entries_behind) {
        (Some(true), _, _) | (_, Some(false), _) => Some((0, "NOT_HEALTHY")),
        (_, Some(true), Some(0)) => Some((2, "HEALTHY")),
        (_, Some(true), Some(_)) => Some((1, "PARTIALLY_HEALTHY")),
        _ => None,
    };
    match view {
        "availability_groups" => vec![vec![
            group, s(created.map_or("casSQL Raft", |group| group.name.as_str())), null(), null(), null(), null(), null(), null(), null(),
            SqlValue::Bool(false), SqlValue::Bool(false), SqlValue::Bool(false), SqlValue::Bool(false), SqlValue::I8(2), s("EXTERNAL"),
        ]],
        "availability_replicas" => ha.replicas.iter().map(|replica| {
            let mut row = vec![derived(1, replica.id), group.clone(), i32::try_from(replica.id).ok().map_or(SqlValue::Null, SqlValue::I32), server_name(replica), null(), s(format!("TCP://{}", replica.raft_addr))];
            row.extend(coded(Some(if replica.voter { (1, "SYNCHRONOUS_COMMIT") } else { (0, "ASYNCHRONOUS_COMMIT") })));
            row.extend(coded(Some(if replica.voter { (0, "AUTOMATIC") } else { (1, "MANUAL") })));
            row
        }).collect(),
        "dm_hadr_availability_group_states" => {
            let primary = ha.replicas.iter().find(|replica| Some(replica.id) == ha.leader);
            let worst = ha.replicas.iter().map(health).min_by_key(|state| state.map(|(code, _)| code)).flatten();
            let mut row = vec![group, primary.map_or(SqlValue::Null, server_name), null(), null(), null(), null()];
            row.extend(coded(worst));
            vec![row]
        }
        "dm_hadr_availability_replica_states" => ha.replicas.iter().map(|replica| {
            let local = replica.id == ha.node_id;
            let mut row = vec![derived(1, replica.id), group.clone(), SqlValue::Bool(local)];
            row.extend(coded(Some(if ha.leader.is_none() { (0, "RESOLVING") } else if ha.leader == Some(replica.id) { (1, "PRIMARY") } else { (2, "SECONDARY") })));
            row.extend(coded(local.then_some((2, "ONLINE"))));
            row.extend(coded(replica.connected.map(|up| if up { (1, "CONNECTED") } else { (0, "DISCONNECTED") })));
            row.extend(coded(None));
            row.extend(coded(health(replica)));
            row.extend([null(), index(Some(replica.id)), index(Some(ha.term)), SqlValue::Bool(replica.voter),
                index(ha.committed.filter(|_| local)), index(ha.applied.filter(|_| local)), replica.log_lost.map_or(SqlValue::Null, SqlValue::Bool)]);
            row
        }).collect(),
        "dm_hadr_database_replica_states" => catalog.list_databases().iter()
            .filter(|db| db.database_id == 1 || db.database_id > 4)
            .flat_map(|db| ha.replicas.iter().map(|replica| {
                let local = replica.id == ha.node_id;
                let state = match (replica.log_lost, replica.connected, replica.entries_behind) {
                    (Some(true), _, _) | (_, Some(false), _) => Some((0, "NOT SYNCHRONIZING")),
                    (_, Some(true), Some(0)) if replica.voter => Some((2, "SYNCHRONIZED")),
                    (_, Some(true), Some(_)) => Some((1, "SYNCHRONIZING")),
                    _ => None,
                };
                let mut row = vec![SqlValue::I32(db.database_id), group.clone(), derived(1, replica.id), derived(2, db.database_id as u64),
                    SqlValue::Bool(local), ha.leader.map_or(SqlValue::Null, |id| SqlValue::Bool(id == replica.id))];
                row.extend(coded(state));
                row.push(null());
                row.extend(coded(health(replica)));
                row.extend(coded(local.then_some((db.state.code(), db.state.desc()))));
                row.extend([SqlValue::Bool(false), lsn(replica.replicated), lsn(ha.applied.filter(|_| local)), lsn(ha.quorum_committed),
                    null(), null(), null(), index(replica.entries_behind)]);
                row
            })).collect(),
        "availability_databases_cluster" if created.is_some() => catalog.list_databases().iter().filter(|db| db.database_id > 4)
            .map(|db| vec![group.clone(), derived(2, db.database_id as u64), s(db.name.clone())]).collect(),
        "availability_group_listeners" => created.and_then(|group| group.listener.as_ref()).into_iter().map(|listener| vec![
            group.clone(), s(listener.id.to_string()), s(listener.name.clone()), SqlValue::I32(listener.port.into()), SqlValue::Bool(true), null(), SqlValue::Bool(false),
        ]).collect(),
        "availability_group_listener_ip_addresses" => created.and_then(|group| group.listener.as_ref()).into_iter()
            .flat_map(|listener| listener.ips.iter().map(move |(ip, mask)| {
                let prefix = mask.map_or(SqlValue::Null, |mask| SqlValue::I32(u32::from(mask).count_ones() as i32));
                let mask = mask.map_or(SqlValue::Null, |mask| s(mask.to_string()));
                vec![s(listener.id.to_string()), s(ip.to_string()), mask.clone(), SqlValue::Bool(false), null(), prefix, mask, null(), null()]
            })).collect(),
        "availability_read_only_routing_lists" => created.into_iter().flat_map(|group| group.replicas.iter().flat_map(move |replica| {
            replica.routing_list.iter().enumerate().flat_map(move |(level, names)| names.iter().filter_map(move |name| {
                Some((replica.node, level as i32 + 1, group.named(name)?.node))
            }))
        })).map(|(from, priority, to)| vec![derived(1, from), SqlValue::I32(priority), derived(1, to)]).collect(),
        "dm_hadr_availability_replica_cluster_states" => created.into_iter().flat_map(|known| &known.replicas).map(|replica| {
            let mut row = vec![derived(1, replica.node), s(replica.name.clone()), group.clone()];
            row.extend(coded(Some(if replica.joined { (1, "JOINED_STANDALONE") } else { (0, "NOT_JOINED") })));
            row
        }).collect(),
        "dm_hadr_cluster" => {
            let mut row = vec![s("casSQL Raft"), SqlValue::I8(0), s("NODE_MAJORITY")];
            row.extend(coded(ha.quorum_recent.filter(|recent| *recent).map(|_| (1, "NORMAL_QUORUM"))));
            vec![row]
        }
        "dm_hadr_cluster_members" => ha.replicas.iter().map(|replica| {
            let mut row = vec![server_name(replica), SqlValue::I8(0), s("CLUSTER_NODE")];
            row.extend(coded(replica.connected.map(|up| if up { (1, "UP") } else { (0, "DOWN") })));
            row.push(SqlValue::I32(i32::from(replica.voter)));
            row
        }).collect(),
        _ => Vec::new(),
    }
}

fn sys_endpoints(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "endpoint_id",
        "principal_id",
        "protocol",
        "protocol_desc",
        "type",
        "type_desc",
        "state",
        "state_desc",
        "is_admin_endpoint",
    ]);
    let mut rows = vec![vec![
        s("TSQL Default TCP"),
        SqlValue::I32(4),
        SqlValue::I32(1),
        SqlValue::I8(2),
        s("TCP"),
        SqlValue::I8(2),
        s("TSQL"),
        SqlValue::I8(0),
        s("STARTED"),
        SqlValue::Bool(false),
    ]];
    if let Some(endpoint) = broker_endpoint(catalog) { rows.push(broker_endpoint_row(endpoint)); }
    (columns, rows)
}

fn sys_tcp_endpoints(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "endpoint_id",
        "principal_id",
        "protocol",
        "protocol_desc",
        "type",
        "type_desc",
        "state",
        "state_desc",
        "is_admin_endpoint",
        "port",
        "is_dynamic_port",
        "ip_address",
    ]);
    let mut rows = vec![vec![
        s("TSQL Default TCP"),
        SqlValue::I32(4),
        SqlValue::I32(1),
        SqlValue::I8(2),
        s("TCP"),
        SqlValue::I8(2),
        s("TSQL"),
        SqlValue::I8(0),
        s("STARTED"),
        SqlValue::Bool(false),
        SqlValue::I32(1433),
        SqlValue::Bool(false),
        SqlValue::Null,
    ]];
    if let Some(endpoint) = broker_endpoint(catalog) {
        let mut row = broker_endpoint_row(endpoint);
        row.extend([SqlValue::I32(i32::from(endpoint.listen.port())), SqlValue::Bool(false), s(endpoint.listen.ip().to_string())]);
        rows.push(row);
    }
    (columns, rows)
}

fn broker_endpoint(catalog: &CatalogManager) -> Option<&crate::BrokerEndpointMeta> {
    catalog.get_database("master")?.broker.as_ref()?.endpoint.as_ref()
}

fn broker_endpoint_row(endpoint: &crate::BrokerEndpointMeta) -> Vec<SqlValue> {
    let (state, desc) = endpoint.state.catalog();
    vec![s(&endpoint.name), SqlValue::I32(endpoint.id), SqlValue::I32(endpoint.principal_id), SqlValue::I8(2), s("TCP"),
        SqlValue::I8(3), s("SERVICE_BROKER"), SqlValue::I8(state), s(desc), SqlValue::Bool(false)]
}

fn sys_broker_endpoint(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let rows = broker_endpoint(catalog).into_iter().map(|endpoint| {
        let mut row = broker_endpoint_row(endpoint);
        row.extend([SqlValue::Bool(false), SqlValue::I32(10), SqlValue::I8(4), s("CERTIFICATE"), SqlValue::Null, SqlValue::I8(2), s("AES")]);
        row
    }).collect();
    (cols(&["name", "endpoint_id", "principal_id", "protocol", "protocol_desc", "type", "type_desc", "state", "state_desc",
        "is_admin_endpoint", "is_message_forwarding_enabled", "message_forwarding_size", "connection_auth", "connection_auth_desc",
        "certificate_id", "encryption_algorithm", "encryption_algorithm_desc"]), rows)
}

fn sys_database_mirroring_endpoints() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    empty_view(&[
        "name",
        "endpoint_id",
        "principal_id",
        "protocol",
        "protocol_desc",
        "type",
        "type_desc",
        "state",
        "state_desc",
        "is_admin_endpoint",
        "role",
        "role_desc",
        "is_encryption_enabled",
        "connection_auth",
        "connection_auth_desc",
        "certificate_id",
        "encryption_algorithm",
        "encryption_algorithm_desc",
    ])
}

fn sys_database_mirroring(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "database_id",
        "mirroring_guid",
        "mirroring_state",
        "mirroring_state_desc",
        "mirroring_role",
        "mirroring_role_desc",
        "mirroring_role_sequence",
        "mirroring_safety_level",
        "mirroring_safety_level_desc",
        "mirroring_safety_sequence",
        "mirroring_partner_name",
        "mirroring_partner_instance",
        "mirroring_witness_name",
        "mirroring_witness_state",
        "mirroring_witness_state_desc",
        "mirroring_failover_lsn",
        "mirroring_connection_timeout",
        "mirroring_redo_queue",
        "mirroring_redo_queue_type",
        "mirroring_end_of_log_lsn",
        "mirroring_replication_lsn",
    ]);
    let rows = catalog
        .list_databases()
        .into_iter()
        .map(|d| {
            let mut r = vec![SqlValue::I32(d.database_id)];
            r.resize(columns.len(), SqlValue::Null);
            r
        })
        .collect();
    (columns, rows)
}

fn sys_database_recovery_status(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "database_id",
        "database_guid",
        "family_guid",
        "last_log_backup_lsn",
        "recovery_fork_guid",
        "first_recovery_fork_guid",
        "fork_point_lsn",
    ]);
    let rows = catalog
        .list_databases()
        .into_iter()
        .map(|d| {
            vec![
                SqlValue::I32(d.database_id),
                SqlValue::Guid([0u8; 16]),
                SqlValue::Guid([0u8; 16]),
                SqlValue::Null,
                SqlValue::Guid([0u8; 16]),
                SqlValue::Guid([0u8; 16]),
                SqlValue::Null,
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_servers() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "server_id",
        "name",
        "product",
        "provider",
        "data_source",
        "location",
        "provider_string",
        "catalog",
        "connect_timeout",
        "query_timeout",
        "is_linked",
        "is_remote_login_enabled",
        "is_rpc_out_enabled",
        "is_data_access_enabled",
        "is_collation_compatible",
        "uses_remote_collation",
        "collation_name",
        "lazy_schema_validation",
        "is_system",
        "is_publisher",
        "is_subscriber",
        "is_distributor",
        "is_nonsql_subscriber",
        "is_remote_proc_transaction_promotion_enabled",
        "modify_date",
    ]);
    let rows = vec![vec![
        SqlValue::I32(0),
        s("CASSQL"),
        s("SQL Server"),
        s("SQLNCLI"),
        s("CASSQL"),
        SqlValue::Null,
        SqlValue::Null,
        SqlValue::Null,
        SqlValue::I32(0),
        SqlValue::I32(0),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(true),
        SqlValue::Bool(true),
        SqlValue::Bool(false),
        SqlValue::Bool(true),
        SqlValue::Null,
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        SqlValue::Bool(false),
        s("2026-01-01 00:00:00"),
    ]];
    (columns, rows)
}

fn sys_system_views() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "object_id",
        "principal_id",
        "schema_id",
        "parent_object_id",
        "type",
        "type_desc",
        "create_date",
        "modify_date",
        "is_ms_shipped",
    ]);
    let rows = SUPPORTED_VIEWS
        .iter()
        .enumerate()
        .map(|(i, (sc, vw))| {
            let sid = if sc.eq_ignore_ascii_case("sys") { 4 } else { 3 };
            vec![
                s(*vw),
                SqlValue::I32(-1000 - i as i32),
                SqlValue::Null,
                SqlValue::I32(sid),
                SqlValue::I32(0),
                s("V"),
                s("VIEW"),
                s("2026-01-01 00:00:00"),
                s("2026-01-01 00:00:00"),
                SqlValue::Bool(true),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_parameters(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "name",
        "parameter_id",
        "system_type_id",
        "user_type_id",
        "max_length",
        "precision",
        "scale",
        "is_output",
        "is_cursor_ref",
        "has_default_value",
        "is_xml_document",
        "default_value",
        "is_readonly",
        "is_nullable",
    ]);
    let attributes = |declared: &str| {
        let (schema, name) = declared.rsplit_once('.').map_or((None, declared), |(s, n)| (Some(s), n));
        let alias = catalog.find_user_type(db, schema, name).filter(|t| !t.is_table_type && t.clr.is_none());
        if alias.is_none() && name.eq_ignore_ascii_case("sysname") && schema.is_none_or(|s| s.eq_ignore_ascii_case("sys")) {
            return (231, 256, 256, 0, 0);
        }
        let base = alias.map_or(declared, |t| t.base_type.as_str());
        let tid = system_type_id_for_name(base) as i32;
        let (ml, prec, sc) = parse_type_attributes(base);
        (tid, alias.map_or(tid, |t| t.object_id), ml, prec, sc)
    };
    let mut rows = Vec::new();
    for p in catalog.list_procedures_in_db(db, None) {
        for (idx, param) in p.params.iter().enumerate() {
            let (tid, utid, ml, prec, sc) = attributes(&param.type_name);
            rows.push(vec![
                SqlValue::I32(p.object_id),
                s(param.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                SqlValue::I8(tid as i8),
                SqlValue::I32(utid),
                SqlValue::I16(ml),
                SqlValue::I8(prec as i8),
                SqlValue::I8(sc as i8),
                SqlValue::Bool(param.is_output),
                SqlValue::Bool(false),
                SqlValue::Bool(param.default_sql.is_some()),
                SqlValue::Bool(false),
                param.default_sql.clone().map(SqlValue::String).unwrap_or(SqlValue::Null),
                SqlValue::Bool(false),
                SqlValue::Bool(true),
            ]);
        }
    }
    // CAT: funções também têm parâmetros (SMO UserDefinedFunction.Parameters).
    for f in catalog.list_functions_in_db(db, None) {
        if f.kind == crate::FunctionKind::Scalar {
            let (tid, utid, ml, prec, sc) = attributes(&f.return_type);
            rows.push(vec![SqlValue::I32(f.object_id), s(""), SqlValue::I32(0), SqlValue::I8(tid as i8), SqlValue::I32(utid),
                SqlValue::I16(ml), SqlValue::I8(prec as i8), SqlValue::I8(sc as i8), SqlValue::Bool(true), SqlValue::Bool(false),
                SqlValue::Bool(false), SqlValue::Bool(false), SqlValue::Null, SqlValue::Bool(false), SqlValue::Bool(true)]);
        }
        for (idx, param) in f.params.iter().enumerate() {
            let (tid, utid, ml, prec, sc) = attributes(&param.type_name);
            rows.push(vec![
                SqlValue::I32(f.object_id),
                s(param.name.clone()),
                SqlValue::I32((idx + 1) as i32),
                SqlValue::I8(tid as i8),
                SqlValue::I32(utid),
                SqlValue::I16(ml),
                SqlValue::I8(prec as i8),
                SqlValue::I8(sc as i8),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Bool(param.default_sql.is_some()),
                SqlValue::Bool(false),
                param.default_sql.clone().map(SqlValue::String).unwrap_or(SqlValue::Null),
                SqlValue::Bool(false),
                SqlValue::Bool(true),
            ]);
        }
    }
    (columns, rows)
}

fn sys_identity_columns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "name",
        "column_id",
        "seed_value",
        "increment_value",
        "last_value",
        "is_not_for_replication",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for (idx, c) in t.columns.iter().enumerate() {
            if c.is_identity {
                rows.push(vec![
                    SqlValue::I32(t.object_id),
                    s(c.name.clone()),
                    SqlValue::I32((idx + 1) as i32),
                    SqlValue::I64(c.identity_seed),
                    SqlValue::I64(c.identity_increment),
                    if c.identity_has_generated { SqlValue::I64(c.identity_current) } else { SqlValue::Null },
                    SqlValue::Bool(false),
                ]);
            }
        }
    }
    (columns, rows)
}

fn sys_foreign_key_columns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "constraint_object_id",
        "constraint_column_id",
        "parent_object_id",
        "parent_column_id",
        "referenced_object_id",
        "referenced_column_id",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for c in &t.constraints {
            if let ConstraintKind::ForeignKey {
                columns: fk_cols,
                ref_schema,
                ref_table,
                ref_columns,
                ..
            } = &c.kind
            {
                let ref_tbl = catalog.get_table_in_db(db, ref_schema, ref_table);
                let ref_oid = ref_tbl.map(|rt| rt.object_id).unwrap_or(0);
                for (i, fk_col) in fk_cols.iter().enumerate() {
                    let parent_cid = t
                        .columns
                        .iter()
                        .position(|col| col.name.eq_ignore_ascii_case(fk_col))
                        .map(|p| (p + 1) as i32)
                        .unwrap_or(1);
                    let ref_cid = ref_tbl
                        .and_then(|rt| {
                            ref_columns.get(i).and_then(|rc| {
                                rt.columns
                                    .iter()
                                    .position(|col| col.name.eq_ignore_ascii_case(rc))
                                    .map(|p| (p + 1) as i32)
                            })
                        })
                        .unwrap_or(1);
                    rows.push(vec![
                        SqlValue::I32(c.object_id),
                        SqlValue::I32((i + 1) as i32),
                        SqlValue::I32(t.object_id),
                        SqlValue::I32(parent_cid),
                        SqlValue::I32(ref_oid),
                        SqlValue::I32(ref_cid),
                    ]);
                }
            }
        }
    }
    (columns, rows)
}

fn sys_filegroups() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "data_space_id",
        "type",
        "type_desc",
        "is_default",
        "is_system",
        "filegroup_guid",
        "log_filegroup_id",
        "is_read_only",
        "is_autogrow_all_files",
    ]);
    let rows = vec![vec![
        s("PRIMARY"),
        SqlValue::I32(1),
        s("FG"),
        s("ROWS_FILEGROUP"),
        SqlValue::Bool(true),
        SqlValue::Bool(false),
        SqlValue::Null,
        SqlValue::Null,
        SqlValue::Bool(false),
        SqlValue::Bool(false),
    ]];
    (columns, rows)
}

fn sys_data_spaces() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&["name", "data_space_id", "type", "type_desc", "is_default", "is_system"]);
    let rows = vec![vec![
        s("PRIMARY"),
        SqlValue::I32(1),
        s("FG"),
        s("ROWS_FILEGROUP"),
        SqlValue::Bool(true),
        SqlValue::Bool(false),
    ]];
    (columns, rows)
}

fn sys_dm_os_windows_info() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "windows_release",
        "windows_service_pack_level",
        "windows_sku",
        "os_language_version",
    ]);
    let rows = vec![vec![
        s("10.0"),
        s(""),
        SqlValue::I32(4),
        SqlValue::I32(1033),
    ]];
    (columns, rows)
}

fn sys_sysdatabases(catalog: &CatalogManager) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "name",
        "dbid",
        "sid",
        "mode",
        "status",
        "status2",
        "crdate",
        "cmptlevel",
        "filename",
        "version",
    ]);
    let data_dir = catalog.data_dir().display().to_string();
    let rows = catalog
        .list_databases()
        .into_iter()
        .map(|d| {
            vec![
                s(d.name),
                SqlValue::I16(d.database_id as i16),
                SqlValue::Bytes(vec![0x01]),
                SqlValue::I16(0),
                SqlValue::I32(0),
                SqlValue::I32(0),
                s(format_timestamp_ms(d.created_at_ms)),
                SqlValue::I16(d.compatibility_level as i16),
                s(format!("{}/casdata.db", data_dir)),
                SqlValue::I16(cassql_core::version::DATABASE_INTERNAL_VERSION as i16),
            ]
        })
        .collect();
    (columns, rows)
}

fn sys_sysobjects(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&["name", "id", "xtype", "uid", "type", "crdate"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        rows.push(vec![
            s(t.name),
            SqlValue::I32(t.object_id),
            s("U "),
            SqlValue::I16(schema_id_of(catalog, db, &t.schema) as i16),
            s("U "),
            s(format_timestamp_ms(t.created_at_ms)),
        ]);
    }
    for v in catalog.list_views_in_db(db, None) {
        rows.push(vec![
            s(v.name),
            SqlValue::I32(v.object_id),
            s("V "),
            SqlValue::I16(schema_id_of(catalog, db, &v.schema) as i16),
            s("V "),
            s(format_timestamp_ms(v.created_at_ms)),
        ]);
    }
    for p in catalog.list_procedures_in_db(db, None) {
        rows.push(vec![
            s(p.name),
            SqlValue::I32(p.object_id),
            s("P "),
            SqlValue::I16(schema_id_of(catalog, db, &p.schema) as i16),
            s("P "),
            s(format_timestamp_ms(p.created_at_ms)),
        ]);
    }
    (columns, rows)
}

fn sys_syscolumns(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&["name", "id", "xtype", "colid", "length", "prec", "scale", "isnullable"]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        for (idx, c) in t.columns.iter().enumerate() {
            let tid = system_type_id_for_name(&c.type_name);
            let (ml, prec, sc) = parse_type_attributes(&c.type_name);
            rows.push(vec![
                s(c.name.clone()),
                SqlValue::I32(t.object_id),
                SqlValue::I8(tid as i8),
                SqlValue::I16((idx + 1) as i16),
                SqlValue::I16(ml),
                SqlValue::I16(prec as i16),
                SqlValue::I32(sc as i32),
                SqlValue::I32(if c.nullable { 1 } else { 0 }),
            ]);
        }
    }
    (columns, rows)
}

fn sys_sysusers() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&["uid", "status", "name", "sid", "islogin", "issqluser"]);
    let rows = vec![vec![
        SqlValue::I16(1),
        SqlValue::I16(0),
        s("dbo"),
        SqlValue::Bytes(vec![0x01]),
        SqlValue::I32(1),
        SqlValue::I32(1),
    ]];
    (columns, rows)
}

fn sys_partitions(catalog: &CatalogManager, db: &str, count: &dyn Fn(&str) -> i64) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "partition_id",
        "object_id",
        "index_id",
        "partition_number",
        "hobt_id",
        "rows",
        "filestream_filegroup_id",
        "data_compression",
        "data_compression_desc",
        "xml_compression",
        "xml_compression_desc",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let skey = catalog
            .storage_key_for(db, &t.schema, &t.name)
            .unwrap_or_else(|| t.storage_key.clone());
        let row_cnt = count(&skey);
        let heap = (!t.indexes.iter().any(|i| i.is_clustered)).then_some((0, row_cnt));
        let indexes = t.indexes.iter().filter(|i| !i.is_disabled || i.is_clustered).map(|i| {
            let n = if i.filter_expr.is_some() {
                t.storage_index(i).and_then(|m| catalog.storage_ref().get_index(&m.name)).map_or(0, |index| index.len() as i64)
            } else { row_cnt };
            (i.index_id, n)
        });
        for (index_id, n) in heap.into_iter().chain(indexes) {
            // As linhas da tabela ficam no id dela, o `container_id` de `sys.allocation_units`.
            let partition_id = i64::from(t.object_id) | if index_id > 1 { i64::from(index_id) << 32 } else { 0 };
            rows.push(vec![
                SqlValue::I64(partition_id),
                SqlValue::I32(t.object_id),
                SqlValue::I32(index_id),
                SqlValue::I32(1),
                SqlValue::I64(partition_id),
                SqlValue::I64(n),
                SqlValue::I16(0),
                SqlValue::I8(0),
                s("NONE"),
                SqlValue::Bool(false),
                s("OFF"),
            ]);
        }
    }
    (columns, rows)
}

fn sys_dm_db_partition_stats(catalog: &CatalogManager, db: &str, count: &dyn Fn(&str) -> i64) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "partition_id",
        "object_id",
        "index_id",
        "partition_number",
        "in_row_data_page_count",
        "in_row_used_page_count",
        "in_row_reserved_page_count",
        "lob_used_page_count",
        "lob_reserved_page_count",
        "row_overflow_used_page_count",
        "row_overflow_reserved_page_count",
        "used_page_count",
        "reserved_page_count",
        "row_count",
    ]);
    let mut rows = Vec::new();
    for t in catalog.list_tables_in_db(db, None) {
        let skey = catalog
            .storage_key_for(db, &t.schema, &t.name)
            .unwrap_or_else(|| t.storage_key.clone());
        let row_cnt = count(&skey);
        let pages = catalog.storage_ref().table_pages(&skey).map(|p| p.len() as i64).unwrap_or(1);
        rows.push(vec![
            SqlValue::I64(t.object_id as i64),
            SqlValue::I32(t.object_id),
            SqlValue::I32(0),
            SqlValue::I32(1),
            SqlValue::I64(pages),
            SqlValue::I64(pages),
            SqlValue::I64(pages),
            SqlValue::I64(0),
            SqlValue::I64(0),
            SqlValue::I64(0),
            SqlValue::I64(0),
            SqlValue::I64(pages),
            SqlValue::I64(pages),
            SqlValue::I64(row_cnt),
        ]);
    }
    (columns, rows)
}

/// Os 34 idiomas do SQL Server 2022 (`langid`, `dateformat`, `datefirst`, `name`, `alias`, `lcid`).
/// ponytail: sem `months`/`days` localizados (vazios); o SSMS so usa nome/alias/id na lista de idiomas.
pub const SQL_LANGUAGES: &[(i16, &str, u8, &str, &str, i32)] = &[
    (0, "mdy", 7, "us_english", "English", 1033),
    (1, "dmy", 1, "Deutsch", "German", 1031),
    (2, "dmy", 1, "Français", "French", 1036),
    (3, "ymd", 7, "日本語", "Japanese", 1041),
    (4, "dmy", 1, "Dansk", "Danish", 1030),
    (5, "dmy", 1, "Español", "Spanish", 3082),
    (6, "dmy", 1, "Italiano", "Italian", 1040),
    (7, "dmy", 1, "Nederlands", "Dutch", 1043),
    (8, "dmy", 1, "Norsk", "Norwegian", 2068),
    (9, "dmy", 7, "Português", "Portuguese", 2070),
    (10, "dmy", 1, "Suomi", "Finnish", 1035),
    (11, "ymd", 1, "Svenska", "Swedish", 1053),
    (12, "dmy", 1, "čeština", "Czech", 1029),
    (13, "ymd", 1, "magyar", "Hungarian", 1038),
    (14, "dmy", 1, "polski", "Polish", 1045),
    (15, "dmy", 1, "română", "Romanian", 1048),
    (16, "ymd", 1, "hrvatski", "Croatian", 1050),
    (17, "dmy", 1, "slovenčina", "Slovak", 1051),
    (18, "dmy", 1, "slovenski", "Slovenian", 1060),
    (19, "dmy", 1, "ελληνικά", "Greek", 1032),
    (20, "dmy", 1, "български", "Bulgarian", 1026),
    (21, "dmy", 1, "русский", "Russian", 1049),
    (22, "dmy", 1, "Türkçe", "Turkish", 1055),
    (23, "dmy", 1, "British", "British English", 2057),
    (24, "dmy", 1, "eesti", "Estonian", 1061),
    (25, "ymd", 1, "latviešu", "Latvian", 1062),
    (26, "ymd", 1, "lietuvių", "Lithuanian", 1063),
    (27, "dmy", 7, "Português (Brasil)", "Brazilian", 1046),
    (28, "ymd", 7, "繁體中文", "Traditional Chinese", 1028),
    (29, "ymd", 7, "한국어", "Korean", 1042),
    (30, "ymd", 7, "简体中文", "Simplified Chinese", 2052),
    (31, "dmy", 1, "Arabic", "Arabic", 1025),
    (32, "dmy", 7, "ไทย", "Thai", 1054),
    (33, "mdy", 1, "norsk (bokmål)", "Bokmål", 1044),
];

fn sys_syslanguages() -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&["langid", "dateformat", "datefirst", "upgrade", "name", "alias", "months", "shortmonths", "days", "lcid", "msglangid"]);
    let rows = SQL_LANGUAGES
        .iter()
        .map(|&(id, fmt, first, name, alias, lcid)| {
            vec![SqlValue::I16(id), s(fmt), SqlValue::I8(first as i8), i32v(0), s(name), s(alias), s(""), s(""), s(""), i32v(lcid), SqlValue::I16(lcid as i16)]
        })
        .collect();
    (columns, rows)
}

fn sys_trigger_events(catalog: &CatalogManager, db: &str) -> (Vec<String>, Vec<Vec<SqlValue>>) {
    let columns = cols(&[
        "object_id",
        "type",
        "type_desc",
        "is_first",
        "is_last",
        "event_group_type",
        "event_group_type_desc",
        "is_trigger_event",
    ]);
    let mut rows = Vec::new();
    for tr in catalog.list_triggers_in_db(db, None) {
        for ev in &tr.events {
            let (ev_type, ev_desc) = match ev {
                TriggerEvent::Insert => (1i32, "INSERT"),
                TriggerEvent::Update => (2i32, "UPDATE"),
                TriggerEvent::Delete => (3i32, "DELETE"),
            };
            rows.push(vec![
                SqlValue::I32(tr.object_id),
                SqlValue::I32(ev_type),
                s(ev_desc),
                SqlValue::Bool(false),
                SqlValue::Bool(false),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Bool(true),
            ]);
        }
    }
    (columns, rows)
}

#[cfg(test)]
mod driver_compat_tests {
    use super::*;
    use crate::{ColumnMeta, ExtendedPropertyMeta, TriggerMeta};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn tmp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cassql_sysviews_compat_{}_{}_{}",
            std::process::id(),
            label,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn hadr_catalogo_tipado_nao_inventa_grupo_listener_ou_adesao() {
        let dir = tmp_dir("hadr_metadata");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        let status = HaStatus { group_id: [7; 16], node_id: 1, leader: Some(1), term: 1, committed: Some(1),
            quorum_committed: Some(1), applied: Some(1), quorum_recent: Some(true), replicas: vec![HaReplica {
                id: 1, server_name: Some("no-1".into()), raft_addr: "127.0.0.1:16001".into(), voter: true,
                connected: Some(true), replicated: Some(1), entries_behind: Some(0), log_lost: None,
            }] };
        for (view, key, ty) in [
            ("availability_databases_cluster", "group_database_id", SqlType::UniqueIdentifier),
            ("availability_group_listeners", "listener_id", SqlType::NVarChar { max: Some(36) }),
            ("availability_group_listener_ip_addresses", "ip_subnet_mask", SqlType::NVarChar { max: Some(15) }),
            ("availability_read_only_routing_lists", "routing_priority", SqlType::Int),
            ("dm_hadr_availability_replica_cluster_states", "join_state", SqlType::TinyInt),
        ] {
            assert!(is_system_view("sys", view));
            let (names, rows) = query_system_view(&cat, "master", "sys", view).unwrap();
            let columns = hadr_columns(view).unwrap();
            assert!(columns.contains(&(key, ty)), "{view}");
            assert!(names.iter().map(String::as_str).eq(columns.iter().map(|(name, _)| *name)));
            assert!(rows.is_empty() && hadr_rows(&cat, view, &status).is_empty(), "{view}");
        }
        let replica = |node, joined, list: &str| crate::AvailabilityReplicaMeta { node, name: format!("no{node}"), joined,
            routing_url: Some(format!("TCP://no{node}:1434")), routing_list: vec![vec![list.into()]], ..Default::default() };
        let group = crate::AvailabilityGroupMeta { id: uuid::Uuid::from_bytes([9; 16]), name: "ag".into(), replicas: vec![replica(1, true, "no2"), replica(2, false, "NO1")],
            listener: Some(crate::AvailabilityListenerMeta { id: uuid::Uuid::from_bytes([8; 16]), name: "l".into(), port: 1500, restarts: 0,
                ips: vec![("127.0.0.1".parse().unwrap(), Some("255.0.0.0".parse().unwrap())), ("::1".parse().unwrap(), None)] }) };
        cat.set_availability_group(Some(group.clone())).unwrap();
        drop(cat);
        let cat = CatalogManager::open(dir.clone()).unwrap();
        assert_eq!(cat.availability_group(), Some(&group), "o grupo sobrevive à reabertura");
        for (view, count) in [("availability_groups", 1), ("availability_replicas", 1), ("availability_group_listeners", 1), ("availability_group_listener_ip_addresses", 2),
            ("availability_read_only_routing_lists", 2), ("dm_hadr_availability_replica_cluster_states", 2)] {
            let rows = hadr_rows(&cat, view, &status);
            assert_eq!(rows.len(), count, "{view}");
            assert!(rows.iter().all(|row| row.len() == hadr_columns(view).unwrap().len()), "{view}");
        }
        assert_eq!(hadr_rows(&cat, "availability_groups", &status)[0][..2], [SqlValue::Guid([9; 16]), s("ag")]);
        drop(cat);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn hadr_mostra_nos_lider_e_atraso_e_nao_inventa_o_que_nao_sabe() {
        let dir = tmp_dir("hadr");
        let cat = CatalogManager::open(dir.clone()).unwrap();
        let cell = |status: &HaStatus, view: &str, row: usize, column: &str| {
            let columns = hadr_columns(view).unwrap();
            let rows = hadr_rows(&cat, view, status);
            assert!(rows.iter().all(|row| row.len() == columns.len()), "{view}");
            rows[row][columns.iter().position(|(name, _)| *name == column).unwrap()].clone()
        };
        let views = ["availability_groups", "availability_replicas", "dm_hadr_availability_group_states", "dm_hadr_availability_replica_states",
            "dm_hadr_database_replica_states", "dm_hadr_cluster", "dm_hadr_cluster_members"];
        for view in views {
            let (names, rows) = query_system_view(&cat, "master", "sys", view).unwrap();
            assert!(rows.is_empty(), "{view} fora do cluster");
            assert!(names.iter().map(String::as_str).eq(hadr_columns(view).unwrap().iter().map(|(name, _)| *name)));
        }
        let replica = |id, connected, replicated, entries_behind| HaReplica { id, server_name: Some(format!("no-{id}")),
            raft_addr: format!("127.0.0.1:{id}"), voter: id != 3, connected, replicated, entries_behind, log_lost: None };
        let mut status = HaStatus { group_id: [7; 16], node_id: 1, leader: Some(1), term: 4, committed: Some(90),
            quorum_committed: Some(90), applied: Some(90), quorum_recent: Some(true), replicas: vec![
                replica(1, Some(true), None, Some(0)), replica(2, Some(true), Some(83), Some(7)), replica(3, Some(false), Some(80), None),
            ] };
        for view in views { cell(&status, view, 0, hadr_columns(view).unwrap()[0].0); }
        let replicas = "dm_hadr_availability_replica_states";
        let databases = "dm_hadr_database_replica_states";
        assert_eq!(cell(&status, "availability_groups", 0, "cluster_type"), SqlValue::I8(2));
        assert_eq!(cell(&status, "availability_groups", 0, "cluster_type_desc"), s("EXTERNAL"));
        assert_eq!(cell(&status, "dm_hadr_availability_group_states", 0, "primary_replica"), s("no-1"));
        assert_eq!(cell(&status, replicas, 0, "raft_term"), SqlValue::I64(4));
        assert_eq!(cell(&status, replicas, 0, "raft_committed_index"), SqlValue::I64(90));
        assert_eq!(cell(&status, replicas, 1, "raft_applied_index"), SqlValue::Null);
        assert_eq!(cell(&status, replicas, 1, "role_desc"), s("SECONDARY"));
        assert_eq!(cell(&status, replicas, 2, "connected_state_desc"), s("DISCONNECTED"));
        assert_eq!(cell(&status, replicas, 2, "raft_is_voter"), SqlValue::Bool(false));
        assert_eq!(cell(&status, databases, 0, "synchronization_state_desc"), s("SYNCHRONIZED"));
        assert_eq!(cell(&status, databases, 1, "raft_entries_behind"), SqlValue::I64(7));
        assert_eq!(cell(&status, databases, 1, "last_hardened_lsn"), SqlValue::Decimal { value: 83, scale: 0 });
        assert_eq!(cell(&status, databases, 2, "raft_entries_behind"), SqlValue::Null);
        assert_eq!(cell(&status, replicas, 1, "raft_log_lost"), SqlValue::Null);
        status.replicas[1].log_lost = Some(true);
        assert_eq!(cell(&status, replicas, 1, "raft_log_lost"), SqlValue::Bool(true));
        assert_eq!(cell(&status, replicas, 1, "synchronization_health_desc"), s("NOT_HEALTHY"));
        assert_eq!(cell(&status, databases, 1, "synchronization_state_desc"), s("NOT SYNCHRONIZING"));

        // Visto do seguidor depois da troca de líder: o papel acompanha e o progresso alheio fica NULL.
        (status.node_id, status.leader, status.term, status.quorum_recent) = (3, Some(2), 5, None);
        status.quorum_committed = Some(u64::MAX);
        status.replicas = vec![replica(1, None, None, None), replica(2, Some(true), None, None), replica(3, Some(true), None, Some(0))];
        assert_eq!(cell(&status, "dm_hadr_availability_group_states", 0, "primary_replica"), s("no-2"));
        assert_eq!(cell(&status, "dm_hadr_cluster", 0, "quorum_state"), SqlValue::Null);
        assert_eq!(cell(&status, replicas, 0, "connected_state_desc"), SqlValue::Null);
        assert_eq!(cell(&status, replicas, 1, "synchronization_health_desc"), SqlValue::Null);
        assert_eq!(cell(&status, replicas, 2, "is_local"), SqlValue::Bool(true));
        assert_eq!(cell(&status, databases, 1, "synchronization_state_desc"), SqlValue::Null);
        assert_eq!(cell(&status, databases, 1, "raft_entries_behind"), SqlValue::Null);
        assert_eq!(cell(&status, databases, 2, "raft_entries_behind"), SqlValue::I64(0));
        assert_eq!(cell(&status, databases, 0, "last_hardened_lsn"), SqlValue::Null);
        assert_eq!(cell(&status, databases, 0, "quorum_commit_lsn"), SqlValue::Decimal { value: i128::from(u64::MAX), scale: 0 });
        drop(cat);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_smo_and_dbeaver_catalog_views_and_columns() {
        let dir = tmp_dir("smo_dbeaver");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();

        cat.create_table(
            "dbo",
            "Orders",
            vec![ColumnMeta::new("OrderId", "int", false, true)],
        )
        .unwrap();
        let trig = cat
            .create_trigger(TriggerMeta {
                external: None,
                object_id: 0,
                database: "master".into(),
                schema: "dbo".into(),
                name: "trg_Orders_All".into(),
                table_schema: "dbo".into(),
                table_name: "Orders".into(),
                timing: TriggerTiming::After,
                events: vec![
                    TriggerEvent::Insert,
                    TriggerEvent::Update,
                    TriggerEvent::Delete,
                ],
                body_sql: "SELECT 1".into(),
                definition_sql:
                    "CREATE TRIGGER dbo.trg_Orders_All ON dbo.Orders AFTER INSERT, UPDATE, DELETE AS SELECT 1"
                        .into(),
                is_disabled: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            })
            .unwrap();

        // 1. sys.tables has is_external = false
        let (tcols, trows) = query_system_view(&cat, "master", "sys", "tables").unwrap();
        let ext_idx = tcols
            .iter()
            .position(|c| c == "is_external")
            .expect("sys.tables missing is_external");
        assert_eq!(trows.len(), 1);
        assert_eq!(trows[0][ext_idx], SqlValue::Bool(false));

        // 2. sys.server_assembly_modules
        assert!(is_system_view("sys", "server_assembly_modules"));
        let (sam_cols, sam_rows) =
            query_system_view(&cat, "master", "sys", "server_assembly_modules").unwrap();
        assert_eq!(
            sam_cols,
            vec![
                "object_id",
                "assembly_id",
                "assembly_class",
                "assembly_method",
                "execute_as_principal_id"
            ]
        );
        assert!(sam_rows.is_empty());

        // 3. dbo.sysjobs_view
        assert!(is_system_view("dbo", "sysjobs_view"));
        let (job_cols, job_rows) =
            query_system_view(&cat, "msdb", "dbo", "sysjobs_view").unwrap();
        assert!(job_cols.contains(&"job_id".to_string()));
        assert!(job_cols.contains(&"name".to_string()));
        assert!(job_cols.contains(&"category_id".to_string()));
        assert_eq!(job_cols.len(), 19);
        assert!(job_rows.is_empty());

        // 4. sys.table_types
        assert!(is_system_view("sys", "table_types"));
        let (tt_cols, tt_rows) =
            query_system_view(&cat, "master", "sys", "table_types").unwrap();
        assert!(tt_cols.contains(&"type_table_object_id".to_string()));
        assert!(tt_cols.contains(&"is_memory_optimized".to_string()));
        assert_eq!(tt_cols.len(), 17);
        assert!(tt_rows.is_empty());

        // 5. sys.trigger_events dynamically reflects real trigger events
        assert!(is_system_view("sys", "trigger_events"));
        let (te_cols, te_rows) =
            query_system_view(&cat, "master", "sys", "trigger_events").unwrap();
        assert_eq!(
            te_cols,
            vec![
                "object_id",
                "type",
                "type_desc",
                "is_first",
                "is_last",
                "event_group_type",
                "event_group_type_desc",
                "is_trigger_event"
            ]
        );
        assert_eq!(te_rows.len(), 3);
        assert_eq!(te_rows[0][0], SqlValue::I32(trig.object_id));
        assert_eq!(te_rows[0][1], SqlValue::I32(1));
        assert_eq!(te_rows[0][2], SqlValue::String("INSERT".into()));
        assert_eq!(te_rows[0][7], SqlValue::Bool(true));
        assert_eq!(te_rows[1][1], SqlValue::I32(2));
        assert_eq!(te_rows[1][2], SqlValue::String("UPDATE".into()));
        assert_eq!(te_rows[2][1], SqlValue::I32(3));
        assert_eq!(te_rows[2][2], SqlValue::String("DELETE".into()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // CAT: views/colunas que o SMO consulta ao fazer Script()/EnumLocks, extended properties persistidas.
    #[test]
    fn cat_smo_probe_views_exist_and_extended_properties_persist() {
        let dir = tmp_dir("cat_smo");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_table("dbo", "T", vec![ColumnMeta::new("Id", "int", false, true)]).unwrap();

        for (sc, vw) in [
            ("sys", "numbered_procedures"),
            ("sys", "sql_expression_dependencies"),
            ("sys", "system_parameters"),
            ("sys", "spt_values"),
            ("sys", "sysforeignkeys"),
            ("sys", "dm_tran_active_transactions"),
            ("sys", "dm_io_virtual_file_stats"),
            ("INFORMATION_SCHEMA", "PARAMETERS"),
            ("INFORMATION_SCHEMA", "CONSTRAINT_TABLE_USAGE"),
        ] {
            assert!(is_system_view(sc, vw), "{sc}.{vw} not registered");
            assert!(query_system_view(&cat, "master", sc, vw).is_some(), "{sc}.{vw} not resolvable");
        }
        let (c, r) = query_system_view(&cat, "master", "sys", "spt_values").unwrap();
        assert!(c.contains(&"number".to_string()));
        assert!(r.iter().any(|row| row[1] == SqlValue::I32(5) && row[2] == SqlValue::String("L".into())));

        let oid = cat.get_object_id("master", "dbo", "T").unwrap();
        let p = ExtendedPropertyMeta {
            database: "master".into(),
            class: 1,
            major_id: oid,
            minor_id: 1,
            name: "MS_Description".into(),
            value: "d1".into(),
        };
        cat.add_extended_property(p.clone()).unwrap();
        assert!(cat.add_extended_property(p.clone()).is_err()); // 15233
        cat.update_extended_property(ExtendedPropertyMeta { value: "d2".into(), ..p.clone() }).unwrap();
        drop(cat);

        let cat = CatalogManager::open(dir.clone()).unwrap(); // persistido
        let (_, rows) = query_system_view(&cat, "master", "sys", "extended_properties").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][5], SqlValue::String("d2".into()));
        let mut cat = cat;
        cat.drop_extended_property(&p).unwrap();
        assert!(cat.drop_extended_property(&p).is_err()); // 15217
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cat_parameters_cover_functions() {
        let dir = tmp_dir("cat_params");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_function(crate::FunctionMeta {
            external: None,
            return_columns: Vec::new(),
            null_on_null_input: None,
            object_id: 0,
            database: "master".into(),
            schema: "dbo".into(),
            name: "f1".into(),
            kind: crate::FunctionKind::Scalar,
            params: vec![crate::ParamMeta { name: "@x".into(), type_name: "int".into(), default_sql: None, is_output: false }],
            return_type: "int".into(),
            body_sql: "RETURN @x".into(),
            definition_sql: "CREATE FUNCTION dbo.f1(@x int) RETURNS int AS BEGIN RETURN @x END".into(),
            created_at_ms: 0,
            modified_at_ms: 0,
        })
        .unwrap();
        let (_, rows) = query_system_view(&cat, "master", "sys", "parameters").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(&rows[0][1..3], [SqlValue::String(String::new()), SqlValue::I32(0)]);
        assert_eq!(rows[0][8], SqlValue::Bool(true));
        assert_eq!(&rows[1][1..3], [SqlValue::String("@x".into()), SqlValue::I32(1)]);
        assert_eq!(rows[1][8], SqlValue::Bool(false));
        let (_, ip) = query_system_view(&cat, "master", "INFORMATION_SCHEMA", "PARAMETERS").unwrap();
        assert_eq!(ip.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // CAT2: tipos definidos pelo usuário (alias + table type), ALTER SEQUENCE, persistência.
    #[test]
    fn cat2_user_types_and_alter_sequence() {
        use crate::{SequenceMeta, UserTypeMeta};
        let dir = tmp_dir("cat2_types");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        let mk = |name: &str, base: &str, table: bool| UserTypeMeta {
            object_id: 0,
            table_object_id: 0,
            database: "master".into(),
            schema: "dbo".into(),
            name: name.into(),
            base_type: base.into(),
            not_null: !table,
            is_table_type: table,
            columns: if table { vec![ColumnMeta::new("Id", "int", false, false)] } else { vec![] },
            constraints: vec![],
            created_at_ms: 0,
            clr: None,
        };
        let alias = cat.create_user_type_in_db("master", mk("tipo1", "varchar(20)", false)).unwrap();
        let tt = cat.create_user_type_in_db("master", mk("tt1", "", true)).unwrap();
        assert!(tt.table_object_id > 0 && tt.table_object_id != tt.object_id);
        assert!(cat.create_user_type_in_db("master", mk("tipo1", "int", false)).is_err()); // 2714
        assert!(cat.create_user_type_in_db("master", mk("int", "int", false)).is_err()); // nome de tipo de sistema

        // coluna declarada com o alias resolve para o tipo base, NOT NULL do alias, user_type_id do alias
        let mut col = ColumnMeta::new("c", "tipo1", true, false);
        col.apply_user_type(&alias, false);
        assert_eq!(col.type_name, "varchar(20)");
        assert!(!col.nullable);
        let mut col2 = ColumnMeta::new("d", "tipo1", true, false);
        col2.apply_user_type(&alias, true); // NULL explícito
        assert!(col2.nullable);
        cat.create_table("dbo", "T", vec![col, col2]).unwrap();

        let (_, types) = query_system_view(&cat, "master", "sys", "types").unwrap();
        let user: Vec<_> = types.iter().filter(|r| r[10] == SqlValue::Bool(true)).collect();
        assert_eq!(user.len(), 2);
        let (_, cols) = query_system_view(&cat, "master", "sys", "columns").unwrap();
        assert!(cols.iter().any(|r| r[1] == SqlValue::String("c".into()) && r[4] == SqlValue::I32(alias.object_id)));
        // colunas do table type ficam penduradas no objeto interno
        assert!(cols.iter().any(|r| r[0] == SqlValue::I32(tt.table_object_id) && r[1] == SqlValue::String("Id".into())));
        let (_, ttypes) = query_system_view(&cat, "master", "sys", "table_types").unwrap();
        assert_eq!(ttypes.len(), 1);
        assert_eq!(ttypes[0][15], SqlValue::I32(tt.table_object_id));

        let mut ponto = mk("Ponto", "", false);
        ponto.not_null = false;
        ponto.clr = Some(crate::ClrUserTypeMeta { assembly_id: 1024, class: "Ponto".into(),
            assembly_qualified_name: "Ponto, Exemplo".into(), maximum: 9, fixed_length: true, byte_ordered: true, native: true });
        let ponto = cat.create_user_type_in_db("master", ponto).unwrap();
        assert!(crate::has_clr_types());
        let mut posicao = ColumnMeta::new("posicao", "Ponto", true, false);
        posicao.apply_user_type(&ponto, false);
        cat.create_table("dbo", "Pontos", vec![posicao]).unwrap();
        let (_, assembly_types) = query_system_view(&cat, "master", "sys", "assembly_types").unwrap();
        assert_eq!(&assembly_types[0][..3], &[s("Ponto"), SqlValue::I32(240), SqlValue::I32(ponto.object_id)]);
        let (_, columns) = query_system_view(&cat, "master", "sys", "columns").unwrap();
        assert!(columns.iter().any(|row| row[1] == s("posicao") && row[3..6] == [SqlValue::I32(240), SqlValue::I32(ponto.object_id), SqlValue::I16(9)]));
        assert!(cat.drop_user_type_in_db("master", "dbo", "Ponto").is_err());
        cat.drop_table("dbo", "Pontos").unwrap();
        cat.create_function(crate::FunctionMeta { object_id: 0, database: "master".into(), schema: "dbo".into(), name: "usa_ponto".into(),
            kind: crate::FunctionKind::Scalar, params: vec![crate::ParamMeta { name: "@p".into(), type_name: "[dbo].[Ponto]".into(),
            default_sql: None, is_output: false }], return_type: "int".into(), body_sql: String::new(), definition_sql: String::new(),
            created_at_ms: 0, modified_at_ms: 0, external: None, return_columns: Vec::new(), null_on_null_input: None }).unwrap();
        assert!(matches!(cat.drop_user_type_in_db("master", "dbo", "Ponto"), Err(cassql_core::CasError::Sql { number: 3732, .. })));
        cat.drop_function("dbo", "usa_ponto").unwrap();
        cat.drop_user_type_in_db("master", "dbo", "Ponto").unwrap();

        // DROP do alias em uso falha; do table type passa
        assert!(cat.drop_user_type_in_db("master", "dbo", "tipo1").is_err()); // 3732
        cat.drop_user_type_in_db("master", "dbo", "tt1").unwrap();

        // ALTER SEQUENCE: RESTART WITH + INCREMENT + CYCLE, valores e persistência
        cat.create_sequence(SequenceMeta {
            object_id: 0,
            database: "master".into(),
            schema: "dbo".into(),
            name: "q".into(),
            data_type: "int".into(),
            start_value: 1,
            increment: 1,
            min_value: 1,
            max_value: 10,
            current_value: 1,
            is_cycling: false,
            has_generated: false,
            created_at_ms: 0,
            modified_at_ms: 0,
        })
        .unwrap();
        assert_eq!(cat.next_sequence_value("dbo", "q").unwrap(), 1);
        cat.alter_sequence_in_db("master", "dbo", "q", Some(Some(5)), Some(2), None, None, Some(true)).unwrap();
        assert_eq!(cat.next_sequence_value("dbo", "q").unwrap(), 5);
        assert_eq!(cat.next_sequence_value("dbo", "q").unwrap(), 7);
        assert!(cat.alter_sequence_in_db("master", "dbo", "q", None, Some(0), None, None, None).is_err()); // 11703
        assert!(cat.alter_sequence_in_db("master", "dbo", "q", Some(Some(99)), None, None, None, None).is_err()); // 11705
        assert!(cat.alter_sequence_in_db("master", "dbo", "nx", None, None, None, None, None).is_err());
        drop(cat);

        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        assert!(cat.get_user_type_in_db("master", "dbo", "tipo1").is_some());
        assert!(cat.get_user_type_in_db("master", "dbo", "tt1").is_none());
        let s = cat.get_sequence("dbo", "q").unwrap();
        assert_eq!((s.increment, s.is_cycling), (2, true));
        assert_eq!(cat.next_sequence_value("dbo", "q").unwrap(), 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SQL Server 2025: o SMO 181 (SSMS 21/22) consulta estas colunas sem `IF EXISTS` quando o servidor é 17.x.
    #[test]
    fn sql2025_colunas_de_vetor_e_bloqueio_otimizado() {
        let dir = tmp_dir("sql2025_cols");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_table(
            "dbo",
            "Docs",
            vec![
                ColumnMeta::new("Id", "int", false, true),
                ColumnMeta::new("Emb", "vector(3)", true, false),
                ColumnMeta::new("Emb2", "vector(1536, float32)", true, false),
            ],
        )
        .unwrap();

        let (c, rows) = query_system_view(&cat, "master", "sys", "columns").unwrap();
        let pos = |n: &str| c.iter().position(|x| x == n).unwrap_or_else(|| panic!("sys.columns sem {n}"));
        let (name, dims, bt, desc) = (pos("name"), pos("vector_dimensions"), pos("vector_base_type"), pos("vector_base_type_desc"));
        let linha = |n: &str| rows.iter().find(|r| r[name] == SqlValue::String(n.into())).unwrap();
        assert_eq!((linha("Id")[dims].clone(), linha("Id")[bt].clone(), linha("Id")[desc].clone()), (SqlValue::Null, SqlValue::Null, SqlValue::Null));
        assert_eq!((linha("Emb")[dims].clone(), linha("Emb")[bt].clone(), linha("Emb")[desc].clone()), (SqlValue::I32(3), SqlValue::I8(0), SqlValue::String("float32".into())));
        assert_eq!(linha("Emb2")[dims], SqlValue::I32(1536));
        // `sys.all_columns` usa a mesma origem; toda linha tem o mesmo número de valores que de colunas.
        let (ca, ra) = query_system_view(&cat, "master", "sys", "all_columns").unwrap();
        assert!(ca.iter().any(|x| x == "vector_dimensions"));
        assert!(ra.iter().all(|r| r.len() == ca.len()));
        assert!(rows.iter().all(|r| r.len() == c.len()));

        let (dc, dr) = query_system_view(&cat, "master", "sys", "databases").unwrap();
        let lock = dc.iter().position(|x| x == "is_optimized_locking_on").expect("sys.databases sem is_optimized_locking_on");
        assert!(dr.iter().all(|r| r.len() == dc.len() && r[lock] == SqlValue::Bool(false)));
        assert!(!dr.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
