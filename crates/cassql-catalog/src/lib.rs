pub mod system_views;

use cassql_core::{CasError, CasResult};
use cassql_storage::{ColumnDef, IndexKind, IndexMeta, StorageManager, TableDef};
use cassql_types::SqlType;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

pub use system_views::{
    is_system_view, list_system_views, query_system_tvf, query_system_view, system_type_id_for_name,
    SystemTypeInfo,
    SYSTEM_TYPES,
};

pub const DEFAULT_COLLATION: &str = "SQL_Latin1_General_CP1_CI_AS";
/// Nível dos bancos novos (CREATE DATABASE, sistema recém-criado): 170 no SQL Server 2025.
pub const DEFAULT_COMPATIBILITY_LEVEL: u8 = cassql_core::version::DEFAULT_COMPATIBILITY_LEVEL;
const FIRST_USER_DATABASE_ID: i32 = 5;
const FIRST_USER_SCHEMA_ID: i32 = 5;
const FIRST_USER_OBJECT_ID: i32 = 100_001;

fn default_collation() -> String {
    DEFAULT_COLLATION.to_string()
}

/// Default do serde: banco gravado sem o campo vem de versão anterior e mantém o nível dela (160).
fn legacy_compatibility_level() -> u8 {
    cassql_core::version::LEGACY_COMPATIBILITY_LEVEL
}

fn default_identity_seed() -> i64 {
    1
}

fn default_identity_increment() -> i64 {
    1
}

fn default_true() -> bool {
    true
}

fn default_dbo() -> String {
    "dbo".to_string()
}

fn default_master() -> String {
    "master".to_string()
}

fn default_bigint() -> String {
    "bigint".to_string()
}

fn default_next_db_id() -> i32 {
    FIRST_USER_DATABASE_ID
}

fn default_next_object_id() -> i32 {
    FIRST_USER_OBJECT_ID
}

pub fn now_epoch_ms() -> i64 {
    cassql_core::det::now_utc().timestamp_millis().max(0)
}

/// Formats a Unix epoch millisecond timestamp as UTC `YYYY-MM-DD HH:MM:SS.mmm` using std only.
pub fn format_timestamp_ms(epoch_ms: i64) -> String {
    let secs = epoch_ms.div_euclid(1000);
    let millis = epoch_ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        year, m, d, hour, minute, second, millis
    )
}

/// Parses SQL Server type metadata (max_length, precision, scale) from a type declaration string.
pub fn parse_type_attributes(type_name: &str) -> (i16, u8, u8) {
    let trimmed = type_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let (base, params) = match lower.find('(') {
        Some(idx) => {
            let b = lower[..idx].trim();
            let rest = lower[idx + 1..].trim_end_matches(')').trim();
            (b, Some(rest))
        }
        None => (lower.as_str(), None),
    };

    match base {
        "bit" => (1, 1, 0),
        "tinyint" => (1, 3, 0),
        "smallint" => (2, 5, 0),
        "int" | "integer" => (4, 10, 0),
        "bigint" => (8, 19, 0),
        "smallmoney" => (4, 10, 4),
        "money" => (8, 19, 4),
        "real" => (4, 24, 0),
        "float" => {
            let n: u8 = params.and_then(|p| p.trim().parse().ok()).unwrap_or(53);
            if n <= 24 {
                (4, 24, 0)
            } else {
                (8, 53, 0)
            }
        }
        "decimal" | "numeric" => {
            let (p, s) = if let Some(pstr) = params {
                let mut parts = pstr.split(',');
                let p = parts
                    .next()
                    .and_then(|x| x.trim().parse::<u8>().ok())
                    .unwrap_or(18);
                let s = parts
                    .next()
                    .and_then(|x| x.trim().parse::<u8>().ok())
                    .unwrap_or(0);
                (p, s)
            } else {
                (18, 0)
            };
            let max_len = match p {
                1..=9 => 5,
                10..=19 => 9,
                20..=28 => 13,
                _ => 17,
            };
            (max_len, p, s)
        }
        "char" | "varchar" | "binary" | "varbinary" => {
            let len = match params {
                Some("max") => -1i16,
                Some(n) => n.trim().parse::<i16>().unwrap_or(1),
                None => 1,
            };
            (len, 0, 0)
        }
        "nchar" | "nvarchar" => {
            let len = match params {
                Some("max") => -1i16,
                Some(n) => n
                    .trim()
                    .parse::<i16>()
                    .map(|v| v.saturating_mul(2))
                    .unwrap_or(2),
                None => 2,
            };
            (len, 0, 0)
        }
        "date" => (3, 10, 0),
        "time" => {
            let s = params.and_then(|p| p.trim().parse().ok()).unwrap_or(7);
            let len = match s {
                0..=2 => 3,
                3..=4 => 4,
                _ => 5,
            };
            (len, if s == 0 { 8 } else { 9 + s }, s)
        }
        "datetime" => (8, 23, 3),
        "smalldatetime" => (4, 16, 0),
        "datetime2" => {
            let s = params.and_then(|p| p.trim().parse().ok()).unwrap_or(7);
            let len = match s {
                0..=2 => 6,
                3..=4 => 7,
                _ => 8,
            };
            (len, if s == 0 { 19 } else { 20 + s }, s)
        }
        "datetimeoffset" => {
            let s = params.and_then(|p| p.trim().parse().ok()).unwrap_or(7);
            let len = match s {
                0..=2 => 8,
                3..=4 => 9,
                _ => 10,
            };
            (len, if s == 0 { 26 } else { 27 + s }, s)
        }
        "uniqueidentifier" => (16, 0, 0),
        "xml" => (-1, 0, 0),
        "json" => (-1, 0, 0),
        // vector(n): cabecalho de 8 bytes + 4 por float32.
        "vector" => {
            let n: i16 = params.and_then(|p| p.split(',').next()).and_then(|p| p.trim().parse().ok()).unwrap_or(0);
            (8 + 4 * n, 0, 0)
        }
        "timestamp" | "rowversion" => (8, 0, 0),
        "image" | "text" | "ntext" => (16, 0, 0),
        _ => (0, 0, 0),
    }
}

pub fn is_character_type(type_name: &str) -> bool {
    let lower = type_name.trim().to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or("").trim();
    matches!(base, "char" | "varchar" | "nchar" | "nvarchar" | "text" | "ntext")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DatabaseState {
    #[default]
    Online,
    Restoring,
    Recovering,
    RecoveryPending,
    Suspect,
    Emergency,
    Offline,
}

impl DatabaseState {
    pub fn code(self) -> u8 {
        match self {
            DatabaseState::Online => 0,
            DatabaseState::Restoring => 1,
            DatabaseState::Recovering => 2,
            DatabaseState::RecoveryPending => 3,
            DatabaseState::Suspect => 4,
            DatabaseState::Emergency => 5,
            DatabaseState::Offline => 6,
        }
    }

    pub fn desc(self) -> &'static str {
        match self {
            DatabaseState::Online => "ONLINE",
            DatabaseState::Restoring => "RESTORING",
            DatabaseState::Recovering => "RECOVERING",
            DatabaseState::RecoveryPending => "RECOVERY_PENDING",
            DatabaseState::Suspect => "SUSPECT",
            DatabaseState::Emergency => "EMERGENCY",
            DatabaseState::Offline => "OFFLINE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RecoveryModel {
    #[default]
    Full,
    BulkLogged,
    Simple,
}

impl RecoveryModel {
    pub fn code(self) -> u8 {
        match self {
            RecoveryModel::Full => 1,
            RecoveryModel::BulkLogged => 2,
            RecoveryModel::Simple => 3,
        }
    }

    pub fn desc(self) -> &'static str {
        match self {
            RecoveryModel::Full => "FULL",
            RecoveryModel::BulkLogged => "BULK_LOGGED",
            RecoveryModel::Simple => "SIMPLE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaMeta {
    pub schema_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub name: String,
    #[serde(default = "default_principal_id")]
    pub principal_id: i32,
}

fn default_principal_id() -> i32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatabaseMeta {
    pub database_id: i32,
    pub name: String,
    #[serde(default = "legacy_compatibility_level")]
    pub compatibility_level: u8,
    #[serde(default = "default_collation")]
    pub collation_name: String,
    #[serde(default)]
    pub state: DatabaseState,
    #[serde(default)]
    pub recovery_model: RecoveryModel,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub is_read_only: bool,
    // ADM: MULTI_USER | SINGLE_USER | RESTRICTED_USER (ALTER DATABASE SET ...); lido por sys.databases.
    #[serde(default = "default_user_access")]
    pub user_access: String,
    #[serde(default)]
    pub is_system: bool,
    #[serde(default)]
    pub schemas: Vec<SchemaMeta>,
    #[serde(default = "default_next_schema_id")]
    pub next_schema_id: i32,
}

fn default_next_schema_id() -> i32 {
    FIRST_USER_SCHEMA_ID
}

fn default_user_access() -> String {
    "MULTI_USER".to_string()
}

impl DatabaseMeta {
    fn new(
        database_id: i32,
        name: impl Into<String>,
        recovery_model: RecoveryModel,
        compatibility_level: u8,
        collation_name: impl Into<String>,
        is_system: bool,
        created_at_ms: i64,
    ) -> Self {
        let db_name = name.into();
        let schemas = default_schemas(&db_name);
        Self {
            database_id,
            name: db_name,
            compatibility_level,
            collation_name: collation_name.into(),
            state: DatabaseState::Online,
            recovery_model,
            created_at_ms,
            is_read_only: false,
            user_access: default_user_access(),
            is_system,
            schemas,
            next_schema_id: FIRST_USER_SCHEMA_ID,
        }
    }

    fn ensure_builtin_schemas(&mut self) {
        for builtin in default_schemas(&self.name) {
            if !self
                .schemas
                .iter()
                .any(|s| s.name.eq_ignore_ascii_case(&builtin.name))
            {
                self.schemas.push(builtin);
            }
        }
        let max_id = self
            .schemas
            .iter()
            .map(|s| s.schema_id)
            .max()
            .unwrap_or(FIRST_USER_SCHEMA_ID - 1);
        if self.next_schema_id <= max_id {
            self.next_schema_id = max_id + 1;
        }
    }
}

fn default_schemas(db_name: &str) -> Vec<SchemaMeta> {
    vec![
        SchemaMeta {
            schema_id: 1,
            database: db_name.to_string(),
            name: "dbo".to_string(),
            principal_id: 1,
        },
        SchemaMeta {
            schema_id: 2,
            database: db_name.to_string(),
            name: "guest".to_string(),
            principal_id: 2,
        },
        SchemaMeta {
            schema_id: 3,
            database: db_name.to_string(),
            name: "INFORMATION_SCHEMA".to_string(),
            principal_id: 3,
        },
        SchemaMeta {
            schema_id: 4,
            database: db_name.to_string(),
            name: "sys".to_string(),
            principal_id: 4,
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub is_pk: bool,
    #[serde(default)]
    pub is_identity: bool,
    #[serde(default = "default_identity_seed")]
    pub identity_seed: i64,
    #[serde(default = "default_identity_increment")]
    pub identity_increment: i64,
    #[serde(default)]
    pub identity_current: i64,
    #[serde(default)]
    pub identity_has_generated: bool,
    #[serde(default)]
    pub default_expr: Option<String>,
    #[serde(default)]
    pub computed_expr: Option<String>,
    #[serde(default)]
    pub is_persisted: bool,
    #[serde(default)]
    pub max_length: i16,
    #[serde(default)]
    pub precision: u8,
    #[serde(default)]
    pub scale: u8,
    #[serde(default = "default_collation")]
    pub collation: String,
    /// CAT2: alias type (`CREATE TYPE x FROM base`) declared for the column; `type_name` already holds the base type.
    #[serde(default)]
    pub user_type: Option<String>,
}

impl Default for ColumnMeta {
    fn default() -> Self {
        Self {
            name: String::new(),
            type_name: "int".to_string(),
            nullable: true,
            is_pk: false,
            is_identity: false,
            identity_seed: 1,
            identity_increment: 1,
            identity_current: 0,
            identity_has_generated: false,
            default_expr: None,
            computed_expr: None,
            is_persisted: false,
            max_length: 0,
            precision: 0,
            scale: 0,
            collation: DEFAULT_COLLATION.to_string(),
            user_type: None,
        }
    }
}

impl ColumnMeta {
    /// CAT2: points the column at alias type `ut` (base type, size and nullability default come from the alias).
    pub fn apply_user_type(&mut self, ut: &UserTypeMeta, explicit_null: bool) {
        let (len, prec, scale) = parse_type_attributes(&ut.base_type);
        self.type_name = ut.base_type.clone();
        self.max_length = len;
        self.precision = prec;
        self.scale = scale;
        if ut.not_null && !explicit_null && !self.is_identity {
            self.nullable = false;
        }
        self.user_type = Some(ut.name.clone());
    }

    pub fn new(
        name: impl Into<String>,
        type_name: impl Into<String>,
        nullable: bool,
        is_pk: bool,
    ) -> Self {
        let type_name_s = type_name.into();
        let (max_length, precision, scale) = parse_type_attributes(&type_name_s);
        let collation = if is_character_type(&type_name_s) {
            DEFAULT_COLLATION.to_string()
        } else {
            String::new()
        };
        Self {
            name: name.into(),
            type_name: type_name_s,
            nullable: if is_pk { false } else { nullable },
            is_pk,
            max_length,
            precision,
            scale,
            collation,
            ..Default::default()
        }
    }

    pub fn with_identity(mut self, seed: i64, increment: i64) -> Self {
        self.is_identity = true;
        self.identity_seed = seed;
        self.identity_increment = increment;
        self.identity_current = 0;
        self.identity_has_generated = false;
        self.nullable = false;
        self
    }

    pub fn with_default(mut self, expr: impl Into<String>) -> Self {
        self.default_expr = Some(expr.into());
        self
    }

    pub fn with_computed(mut self, expr: impl Into<String>, persisted: bool) -> Self {
        self.computed_expr = Some(expr.into());
        self.is_persisted = persisted;
        self
    }

    /// Coluna de texto sem collation declarada herda a do banco.
    pub fn normalize_type_metadata(&mut self, db_collation: &str) {
        let (parsed_len, parsed_prec, parsed_scale) = parse_type_attributes(&self.type_name);
        if self.max_length == 0 {
            self.max_length = parsed_len;
        }
        if self.precision == 0 {
            self.precision = parsed_prec;
        }
        if self.scale == 0 {
            self.scale = parsed_scale;
        }
        if is_character_type(&self.type_name) {
            if self.collation.is_empty() {
                self.collation = db_collation.to_string();
            }
        } else {
            // Non-character columns have NULL collation in SQL Server
            self.collation.clear();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReferentialAction {
    #[default]
    NoAction,
    Cascade,
    SetNull,
    SetDefault,
}

impl ReferentialAction {
    pub fn code(self) -> u8 {
        match self {
            ReferentialAction::NoAction => 0,
            ReferentialAction::Cascade => 1,
            ReferentialAction::SetNull => 2,
            ReferentialAction::SetDefault => 3,
        }
    }

    pub fn desc(self) -> &'static str {
        match self {
            ReferentialAction::NoAction => "NO_ACTION",
            ReferentialAction::Cascade => "CASCADE",
            ReferentialAction::SetNull => "SET_NULL",
            ReferentialAction::SetDefault => "SET_DEFAULT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConstraintKind {
    PrimaryKey {
        columns: Vec<String>,
        #[serde(default = "default_true")]
        is_clustered: bool,
    },
    Unique {
        columns: Vec<String>,
        #[serde(default)]
        is_clustered: bool,
    },
    ForeignKey {
        columns: Vec<String>,
        ref_schema: String,
        ref_table: String,
        ref_columns: Vec<String>,
        #[serde(default)]
        on_delete: ReferentialAction,
        #[serde(default)]
        on_update: ReferentialAction,
    },
    Check {
        expr_sql: String,
    },
    Default {
        column: String,
        expr_sql: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConstraintMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub name: String,
    #[serde(default = "default_dbo")]
    pub schema: String,
    #[serde(default)]
    pub table_name: String,
    pub kind: ConstraintKind,
    #[serde(default)]
    pub is_disabled: bool,
    #[serde(default)]
    pub is_not_trusted: bool,
    #[serde(default)]
    pub is_system_named: bool,
    #[serde(default)]
    pub created_at_ms: i64,
}

impl ConstraintMeta {
    pub fn primary_key(
        name: impl Into<String>,
        schema: impl Into<String>,
        table_name: impl Into<String>,
        columns: Vec<String>,
        is_clustered: bool,
    ) -> Self {
        Self {
            object_id: 0,
            database: String::new(),
            name: name.into(),
            schema: schema.into(),
            table_name: table_name.into(),
            kind: ConstraintKind::PrimaryKey {
                columns,
                is_clustered,
            },
            is_disabled: false,
            is_not_trusted: false,
            is_system_named: false,
            created_at_ms: now_epoch_ms(),
        }
    }

    pub fn unique(
        name: impl Into<String>,
        schema: impl Into<String>,
        table_name: impl Into<String>,
        columns: Vec<String>,
        is_clustered: bool,
    ) -> Self {
        Self {
            object_id: 0,
            database: String::new(),
            name: name.into(),
            schema: schema.into(),
            table_name: table_name.into(),
            kind: ConstraintKind::Unique {
                columns,
                is_clustered,
            },
            is_disabled: false,
            is_not_trusted: false,
            is_system_named: false,
            created_at_ms: now_epoch_ms(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn foreign_key(
        name: impl Into<String>,
        schema: impl Into<String>,
        table_name: impl Into<String>,
        columns: Vec<String>,
        ref_schema: impl Into<String>,
        ref_table: impl Into<String>,
        ref_columns: Vec<String>,
        on_delete: ReferentialAction,
        on_update: ReferentialAction,
    ) -> Self {
        Self {
            object_id: 0,
            database: String::new(),
            name: name.into(),
            schema: schema.into(),
            table_name: table_name.into(),
            kind: ConstraintKind::ForeignKey {
                columns,
                ref_schema: ref_schema.into(),
                ref_table: ref_table.into(),
                ref_columns,
                on_delete,
                on_update,
            },
            is_disabled: false,
            is_not_trusted: false,
            is_system_named: false,
            created_at_ms: now_epoch_ms(),
        }
    }

    pub fn check(
        name: impl Into<String>,
        schema: impl Into<String>,
        table_name: impl Into<String>,
        expr_sql: impl Into<String>,
    ) -> Self {
        Self {
            object_id: 0,
            database: String::new(),
            name: name.into(),
            schema: schema.into(),
            table_name: table_name.into(),
            kind: ConstraintKind::Check {
                expr_sql: expr_sql.into(),
            },
            is_disabled: false,
            is_not_trusted: false,
            is_system_named: false,
            created_at_ms: now_epoch_ms(),
        }
    }

    pub fn default_constraint(
        name: impl Into<String>,
        schema: impl Into<String>,
        table_name: impl Into<String>,
        column: impl Into<String>,
        expr_sql: impl Into<String>,
    ) -> Self {
        Self {
            object_id: 0,
            database: String::new(),
            name: name.into(),
            schema: schema.into(),
            table_name: table_name.into(),
            kind: ConstraintKind::Default {
                column: column.into(),
                expr_sql: expr_sql.into(),
            },
            is_disabled: false,
            is_not_trusted: false,
            is_system_named: false,
            created_at_ms: now_epoch_ms(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexColumnMeta {
    pub name: String,
    #[serde(default)]
    pub is_descending: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexCatalogMeta {
    #[serde(default)]
    pub index_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub name: String,
    pub schema: String,
    pub table: String,
    #[serde(default)]
    pub is_unique: bool,
    #[serde(default)]
    pub is_clustered: bool,
    #[serde(default)]
    pub is_primary_key: bool,
    #[serde(default)]
    pub is_unique_constraint: bool,
    #[serde(default)]
    pub columns: Vec<IndexColumnMeta>,
    #[serde(default)]
    pub include_columns: Vec<String>,
    #[serde(default)]
    pub filter_expr: Option<String>,
    #[serde(default)]
    pub is_disabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnMeta>,
    #[serde(default)]
    pub constraints: Vec<ConstraintMeta>,
    #[serde(default)]
    pub indexes: Vec<IndexCatalogMeta>,
    #[serde(default)]
    pub storage_key: String,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_map: Option<Box<TablePartitionMap>>,
}

impl TableMeta {
    /// O índice `idx` como fica no armazenamento.
    pub fn storage_index(&self, idx: &IndexCatalogMeta) -> Option<IndexMeta> {
        let names: Vec<String> = idx.columns.iter().map(|c| c.name.clone()).collect();
        let places: Vec<usize> = names.iter().filter_map(|n| self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(n))).collect();
        if places.is_empty() {
            return None;
        }
        let kind = if idx.filter_expr.is_some() {
            IndexKind::Filtered
        } else if idx.is_unique {
            IndexKind::Unique
        } else if idx.is_clustered {
            IndexKind::Clustered
        } else {
            IndexKind::Nonclustered
        };
        Some(IndexMeta::new(format!("{}::{}", self.storage_key, idx.name), self.storage_key.clone(), names, places, kind))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TablePartitionMap {
    pub version: u64,
    pub key_column: String,
    pub ranges: Vec<PartitionRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartitionRange {
    pub start: i64,
    pub end: i64,
    pub group_id: u64,
}

impl TablePartitionMap {
    /// Seleciona um grupo somente para a versão de catálogo usada pela operação.
    pub fn group_for_key(&self, version: u64, key: i32) -> Option<u64> {
        if version != self.version {
            return None;
        }
        let key = i64::from(key);
        self.ranges.iter()
            .find(|range| range.start <= key && key < range.end)
            .map(|range| range.group_id)
    }

    fn uses_column(&self, name: &str) -> bool {
        self.key_column.eq_ignore_ascii_case(name)
    }

    fn validate<'a>(&self, table: &'a TableMeta) -> CasResult<&'a str> {
        let end = i64::from(i32::MAX) + 1;
        let mut next = i64::from(i32::MIN);
        for range in &self.ranges {
            if range.start != next || range.end <= range.start || range.end > end || range.group_id == 0 {
                return Err(CasError::Invalid("Mapa de partição exige intervalos contíguos, ordenados e grupos positivos".into()));
            }
            next = range.end;
        }
        if self.version == 0 || next != end {
            return Err(CasError::Invalid("Mapa de partição exige versão positiva e cobertura de todo o domínio INT".into()));
        }
        let column = table.columns.iter()
            .find(|column| {
                column.name.eq_ignore_ascii_case(&self.key_column)
                    && SqlType::from_name(&column.type_name) == Some(SqlType::Int)
                    && !column.nullable
                    && !column.is_identity
                    && column.computed_expr.is_none()
            })
            .filter(|column| {
                table.constraints.iter().any(|constraint| {
                    !constraint.is_disabled && matches!(&constraint.kind,
                        ConstraintKind::PrimaryKey { columns, .. }
                        if matches!(columns.as_slice(), [name] if name.eq_ignore_ascii_case(&column.name)))
                })
            })
            .ok_or_else(|| CasError::Invalid("Partição exige chave primária INT simples, não nula e informada pelo cliente".into()))?;
        Ok(&column.name)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    pub definition_sql: String,
    #[serde(default)]
    pub columns: Vec<ColumnMeta>,
    #[serde(default)]
    pub is_schema_bound: bool,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamMeta {
    pub name: String,
    pub type_name: String,
    #[serde(default)]
    pub default_sql: Option<String>,
    #[serde(default)]
    pub is_output: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcedureMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub params: Vec<ParamMeta>,
    #[serde(default)]
    pub body_sql: String,
    #[serde(default)]
    pub definition_sql: String,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionKind {
    Scalar,
    InlineTable,
    MultiStatementTable,
}

impl FunctionKind {
    pub fn sql_type_code(self) -> &'static str {
        match self {
            FunctionKind::Scalar => "FN",
            FunctionKind::InlineTable => "IF",
            FunctionKind::MultiStatementTable => "TF",
        }
    }

    pub fn sql_type_desc(self) -> &'static str {
        match self {
            FunctionKind::Scalar => "SQL_SCALAR_FUNCTION",
            FunctionKind::InlineTable => "SQL_INLINE_TABLE_VALUED_FUNCTION",
            FunctionKind::MultiStatementTable => "SQL_TABLE_VALUED_FUNCTION",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    pub kind: FunctionKind,
    #[serde(default)]
    pub params: Vec<ParamMeta>,
    pub return_type: String,
    #[serde(default)]
    pub body_sql: String,
    #[serde(default)]
    pub definition_sql: String,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerTiming {
    After,
    InsteadOf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TriggerMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    pub table_schema: String,
    pub table_name: String,
    pub timing: TriggerTiming,
    #[serde(default)]
    pub events: Vec<TriggerEvent>,
    #[serde(default)]
    pub body_sql: String,
    #[serde(default)]
    pub definition_sql: String,
    #[serde(default)]
    pub is_disabled: bool,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequenceMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    #[serde(default = "default_bigint")]
    pub data_type: String,
    pub start_value: i64,
    pub increment: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub current_value: i64,
    #[serde(default)]
    pub is_cycling: bool,
    #[serde(default)]
    pub has_generated: bool,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynonymMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    pub target_name: String,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

/// CAT2: user-defined type. Alias (`CREATE TYPE x FROM base [NOT NULL]`): `base_type` set, `is_table_type` false.
/// Table type (`CREATE TYPE x AS TABLE (...)`): `columns`/`constraints` set, `is_table_type` true.
/// `object_id` doubles as `user_type_id`; `table_object_id` is the internal table object (`sys.table_types.type_table_object_id`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserTypeMeta {
    #[serde(default)]
    pub object_id: i32,
    #[serde(default)]
    pub table_object_id: i32,
    #[serde(default = "default_master")]
    pub database: String,
    pub schema: String,
    pub name: String,
    #[serde(default)]
    pub base_type: String,
    #[serde(default)]
    pub not_null: bool,
    #[serde(default)]
    pub is_table_type: bool,
    #[serde(default)]
    pub columns: Vec<ColumnMeta>,
    #[serde(default)]
    pub constraints: Vec<ConstraintMeta>,
    #[serde(default)]
    pub created_at_ms: i64,
}

/// Full portable database metadata snapshot for backup/restore (`cassql-backup`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatabaseSnapshot {
    pub database: DatabaseMeta,
    pub schemas: Vec<SchemaMeta>,
    pub tables: Vec<TableMeta>,
    pub views: Vec<ViewMeta>,
    pub procedures: Vec<ProcedureMeta>,
    pub functions: Vec<FunctionMeta>,
    pub triggers: Vec<TriggerMeta>,
    pub sequences: Vec<SequenceMeta>,
    pub synonyms: Vec<SynonymMeta>,
}

/// RT2: imagem de um objeto do catalogo (e dos triggers da tabela) para desfazer DDL no ROLLBACK.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DdlSnap {
    /// O nome é também de uma tabela, em que o comando não mexe e que não travou: o undo não a toca.
    #[serde(default)]
    keep_table: bool,
    db: String,
    key: String,
    table: Option<TableMeta>,
    view: Option<ViewMeta>,
    procedure: Option<ProcedureMeta>,
    function: Option<FunctionMeta>,
    trigger: Option<TriggerMeta>,
    sequence: Option<SequenceMeta>,
    synonym: Option<SynonymMeta>,
    user_type: Option<UserTypeMeta>,
    table_triggers: Vec<TriggerMeta>,
    schemas: Option<Vec<SchemaMeta>>,
}

/// RT2: resultado de `CatalogManager::ddl_restore`.
#[derive(Debug, Clone, Default)]
pub struct DdlRestored {
    /// A tabela voltou ao catalogo e o storage foi recriado vazio: reinserir linhas e reconstruir indices.
    pub recreated: bool,
    pub table: Option<TableMeta>,
    /// Armazenamento que saiu do catálogo. Quem chama decide se o apaga: quando o undo é refeito, pode ser o dos dados confirmados.
    pub replaced: Option<String>,
}

/// CAT: extended property (`sp_addextendedproperty`, `sys.extended_properties`). `class`: 0 database, 1 object/column,
/// 3 schema. `major_id`/`minor_id` follow SQL Server (object_id / column_id, schema_id).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtendedPropertyMeta {
    pub database: String,
    pub class: i32,
    pub major_id: i32,
    pub minor_id: i32,
    pub name: String,
    pub value: String,
}

/// Versão do formato lógico do `catalog_meta.json`. 0 = gravado antes do SQL Server 2025 (campo ausente);
/// 1 = `tempdb`/`model`/`msdb` já foram levados ao nível de compatibilidade padrão. A v0.1.1 ignora o campo.
const CATALOG_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CatalogFile {
    #[serde(default)]
    catalog_version: u32,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pending_storage_drops: BTreeSet<String>,
    #[serde(default)]
    extended_properties: Vec<ExtendedPropertyMeta>,
    #[serde(default)]
    databases: HashMap<String, DatabaseMeta>,
    #[serde(default)]
    tables: HashMap<String, TableMeta>,
    #[serde(default)]
    views: HashMap<String, ViewMeta>,
    #[serde(default)]
    procedures: HashMap<String, ProcedureMeta>,
    #[serde(default)]
    functions: HashMap<String, FunctionMeta>,
    #[serde(default)]
    triggers: HashMap<String, TriggerMeta>,
    #[serde(default)]
    sequences: HashMap<String, SequenceMeta>,
    #[serde(default)]
    synonyms: HashMap<String, SynonymMeta>,
    #[serde(default)]
    user_types: HashMap<String, UserTypeMeta>, // CAT2
    #[serde(default = "default_next_db_id")]
    next_database_id: i32,
    #[serde(default = "default_next_object_id")]
    next_object_id: i32,
}

pub const PENDING_RESTORE: &str = "restore.pending.json";
pub const RESTORE_FILES: [&str; 4] = ["casdata.db", "catalog.json", "indexes.json", "catalog_meta.json"];

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingRestoreSwap {
    pub id: uuid::Uuid,
    pub files: Vec<(String, bool)>,
}

pub fn sync_restore_dir(_dir: &Path) -> CasResult<()> {
    #[cfg(unix)]
    std::fs::File::open(_dir)?.sync_all()?;
    Ok(())
}

#[cfg(windows)]
pub fn move_restore_file(src: &Path, dst: &Path, replace: bool) -> CasResult<()> {
    if replace {
        cassql_core::replace::replace_file_durable(src, dst)?;
        return Ok(());
    }
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_WRITE_THROUGH: u32 = 8;
    let wide = |path: &Path| -> CasResult<Vec<u16>> {
        let mut buf: Vec<_> = path.as_os_str().encode_wide().collect();
        if buf.contains(&0) {
            return Err(CasError::Invalid("Caminho de RESTORE inválido".into()));
        }
        buf.push(0);
        Ok(buf)
    };
    let (src, dst) = (wide(src)?, wide(dst)?);
    let flags = MOVEFILE_WRITE_THROUGH;
    // SAFETY: os dois buffers UTF-16 terminados em zero continuam vivos durante a chamada síncrona.
    if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn move_restore_file(src: &Path, dst: &Path, replace: bool) -> CasResult<()> {
    if replace {
        cassql_core::replace::replace_file_durable(src, dst)?;
    } else {
        std::fs::rename(src, dst)?;
    }
    Ok(())
}

fn regular_file(path: &Path) -> CasResult<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Ok(_) => Err(CasError::Storage("Arquivo de RESTORE inválido".into())),
        Err(e) => Err(e.into()),
    }
}

/// O marcador existe até o ponto de confirmação. Antes disso prevalece a versão anterior.
pub fn recover_pending_restore(dir: &Path) -> CasResult<()> {
    cassql_core::version::refuse_newer_format(dir)?;
    let marker = dir.join(PENDING_RESTORE);
    if !regular_file(&marker)? {
        return Ok(());
    }
    let guard = std::fs::File::open(&marker)?;
    guard.try_lock().map_err(|e| CasError::Storage(format!("RESTORE em andamento: {e}")))?;
    let pending: PendingRestoreSwap = serde_json::from_reader(&guard)?;
    let rollback = dir.join(format!(".restore-rollback-{}", pending.id));
    if !rollback.symlink_metadata()?.is_dir() {
        return Err(CasError::Storage("Diretório de reversão inválido".into()));
    }
    cassql_core::version::refuse_newer_format(&rollback)?;
    let names: Vec<_> = pending.files.iter().map(|(name, _)| name.as_str()).collect();
    let valid = names.split_last().is_some_and(|(state, rest)| {
        state.strip_prefix("restore_state_").and_then(|s| s.strip_suffix(".json"))
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
            && (rest == ["casdata.db", "catalog.json", "catalog_meta.json", "extended_catalog.json"]
                || rest == ["casdata.db", "catalog.json", "indexes.json", "catalog_meta.json", "extended_catalog.json"])
    });
    if !valid {
        return Err(CasError::Storage("Lista de arquivos de RESTORE inválida".into()));
    }
    for (name, existed) in pending.files.iter().rev() {
        let dst = dir.join(name);
        let saved = rollback.join(name);
        let present = regular_file(&dst)?;
        if *existed {
            if regular_file(&saved)? {
                move_restore_file(&saved, &dst, true)?;
            } else if !present {
                return Err(CasError::Storage(format!("Original ausente no RESTORE: {name}")));
            }
        } else if present {
            move_restore_file(&dst, &saved, false)?;
        }
    }
    sync_restore_dir(dir)?;
    move_restore_file(&marker, &rollback.join(PENDING_RESTORE), false)?;
    drop(guard);
    sync_restore_dir(dir)?;
    for (name, existed) in &pending.files {
        if !existed {
            let _ = std::fs::remove_file(rollback.join(name));
        }
    }
    let _ = std::fs::remove_file(rollback.join(PENDING_RESTORE));
    if let Err(e) = std::fs::remove_dir(&rollback) {
        tracing::warn!(error = %e, "Falha ao limpar reversão do RESTORE");
    }
    Ok(())
}

pub fn table_label(cat: &CatalogManager, key: &str) -> String {
    cat.find_table_by_storage_key(key).map_or(key.to_string(), |t| format!("{}.{}.{}", t.database, t.schema, t.name))
}

/// O catálogo e os índices são gravados em arquivos diferentes, e uma queda entre os dois os deixa em desacordo. Vale o catálogo:
/// índice que ele não tem sai do armazenamento, e o que falta, difere ou ficou vazio é refeito a partir das linhas. Sem
/// divergência, nenhuma tabela é lida. Devolve um aviso por índice único refeito sobre chaves repetidas.
pub fn reconcile_indexes(cat: &mut CatalogManager) -> CasResult<Vec<String>> {
    let short = |index: &IndexMeta| index.name.strip_prefix(&format!("{}::", index.table)).unwrap_or(&index.name).to_string();
    let mut wanted: BTreeMap<String, IndexMeta> = cat.list_databases().iter().flat_map(|d| cat.tables_in_db(&d.name))
        .filter(|t| cat.storage_ref().has_table(&t.storage_key))
        .flat_map(|t| t.indexes.iter().filter_map(|idx| t.storage_index(idx)))
        .map(|index| (index.name.clone(), index)).collect();
    // Fora do filtro as linhas podem repetir a chave, e o índice guarda todas.
    let filtered: BTreeSet<String> = cat.list_databases().iter().flat_map(|d| cat.tables_in_db(&d.name))
        .flat_map(|t| t.indexes.iter().filter(|idx| idx.filter_expr.is_some()).map(|idx| format!("{}::{}", t.storage_key, idx.name))).collect();
    let mut rebuild = BTreeSet::new();
    let mut stored = cat.storage_ref().list_indexes();
    stored.sort_by(|a, b| a.name.cmp(&b.name));
    for stored in stored {
        if !wanted.get(&stored.name).is_some_and(|w| w.same_definition(&stored)) {
            cat.storage().drop_index(&stored.name)?;
            tracing::warn!(table = %table_label(cat, &stored.table), index = %short(&stored), columns = %stored.columns.join(", "), unique = stored.is_unique(), "Índice removido: não está no catálogo ou tem outra definição");
            continue;
        }
        wanted.remove(&stored.name);
        if cat.storage_ref().get_index(&stored.name).is_some_and(|index| index.is_empty()) {
            rebuild.insert(stored.table);
        }
    }
    for index in wanted.values() {
        rebuild.insert(index.table.clone());
        cat.storage().create_index(index.clone())?;
    }
    rebuild.retain(|table| cat.storage_ref().table_pages(table).is_ok_and(|pages| !pages.is_empty()));
    cat.storage().rebuild_indexes_from_heap(Some(&rebuild))?;
    let mut changed = cat.storage().take_rebuilt_indexes();
    changed.extend(wanted.keys().cloned());
    let mut warnings = Vec::new();
    for name in changed {
        let Some(index) = cat.storage_ref().get_index(&name) else { continue };
        let (table, short) = (table_label(cat, &index.meta.table), short(&index.meta));
        if cat.storage_ref().is_unreadable(&index.meta.table) {
            tracing::warn!(%table, index = %short, "Índice não refeito: a tabela tem dados ilegíveis");
            continue;
        }
        if wanted.contains_key(&name) {
            tracing::warn!(%table, index = %short, rows = index.len(), "Índice criado: estava no catálogo e faltava no armazenamento");
        } else if !index.is_empty() {
            tracing::info!(%table, index = %short, rows = index.len(), "Índice refeito a partir das linhas");
        }
        let repeated = if index.meta.is_unique() && !filtered.contains(&name) { index.repeated_keys() } else { 0 };
        if repeated > 0 {
            tracing::warn!(%table, index = %short, repeated, "Índice único com chaves repetidas: as linhas continuam na tabela, e só as novas repetições são recusadas");
            warnings.push(format!("Índice único '{short}' da tabela '{table}' com {repeated} chaves repetidas: as linhas continuam na tabela, e só as novas repetições são recusadas."));
        }
    }
    Ok(warnings)
}

pub struct CatalogManager {
    data_dir: PathBuf,
    // Ver `plan_table_change`.
    planning: bool,
    current_db: String,
    databases: HashMap<String, DatabaseMeta>,
    tables: HashMap<String, TableMeta>,
    pending_storage_drops: BTreeSet<String>,
    views: HashMap<String, ViewMeta>,
    procedures: HashMap<String, ProcedureMeta>,
    functions: HashMap<String, FunctionMeta>,
    triggers: HashMap<String, TriggerMeta>,
    sequences: HashMap<String, SequenceMeta>,
    synonyms: HashMap<String, SynonymMeta>,
    user_types: HashMap<String, UserTypeMeta>, // CAT2
    next_database_id: i32,
    next_object_id: i32,
    storage: StorageManager,
    extended_properties: Vec<ExtendedPropertyMeta>,
    /// Fim da faixa já gravada, por ID de banco e de tabela. O catálogo em memória mantém o último valor entregue.
    identity_reserved: HashMap<(i32, i32), i64>,
    identity_dirty: bool,
    /// DDL ou IDENTITY mudou na memória e ainda não chegou ao disco. `planning` não conta: é ensaio ou desfazer.
    catalog_dirty: bool,
}

impl Drop for CatalogManager {
    fn drop(&mut self) {
        let _ = self.flush_identity_exact();
    }
}

impl CatalogManager {
    /// Grava alterações pendentes de catálogo usando as faixas IDENTITY já reservadas.
    pub fn flush_pending(&mut self) -> CasResult<()> {
        if self.catalog_dirty {
            self.persist()?;
        }
        Ok(())
    }

    /// Na parada normal e no backup, grava o valor exato e invalida as reservas anteriores.
    pub fn flush_identity_exact(&mut self) -> CasResult<()> {
        if self.identity_dirty || !self.identity_reserved.is_empty() {
            let reserved = std::mem::take(&mut self.identity_reserved);
            if let Err(error) = self.persist_identity() {
                self.identity_reserved = reserved;
                return Err(error);
            }
            self.identity_dirty = false;
        } else {
            self.flush_pending()?;
        }
        Ok(())
    }

    /// Para o ROLLBACK: só o contador IDENTITY adiado não vale uma gravação, e fica para o próximo COMMIT.
    pub fn flush_ddl(&mut self) -> CasResult<()> {
        if self.catalog_dirty { self.flush_pending() } else { Ok(()) }
    }

    pub fn open(data_dir: PathBuf) -> CasResult<Self> {
        Self::open_with_buffer_pool(data_dir, 256)
    }

    pub fn open_for_restore(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        let path = data_dir.join("catalog_meta.json");
        if path.try_exists()? {
            serde_json::from_slice::<CatalogFile>(&std::fs::read(path)?)?;
        }
        let catalog = Self::open_catalog(data_dir.clone(), buffer_pool_pages)?;
        for table in catalog.tables.values() {
            catalog.storage.table_columns(&table.storage_key)?;
        }
        for (name, field, count) in [
            ("catalog.json", "tables", catalog.storage.list_tables().len()),
            ("indexes.json", "indexes", catalog.storage.list_indexes().len()),
        ] {
            let path = data_dir.join(name);
            if path.try_exists()? {
                let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
                if file[field].as_object().map(|m| m.len()) != Some(count) {
                    return Err(CasError::Storage(format!("Catálogo inválido no RESTORE: {name}")));
                }
            }
        }
        Ok(catalog)
    }

    pub fn open_with_buffer_pool(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        recover_pending_restore(&data_dir)?;
        let mut catalog = Self::open_catalog(data_dir, buffer_pool_pages)?;
        catalog.finish_storage_drops();
        Ok(catalog)
    }

    fn open_catalog(data_dir: PathBuf, buffer_pool_pages: usize) -> CasResult<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let storage = StorageManager::open_with_buffer_pool(data_dir.clone(), buffer_pool_pages)?;
        let path = data_dir.join("catalog_meta.json");
        let existed = path.try_exists()?;
        let cf = if existed {
            let s = std::fs::read_to_string(&path)?;
            serde_json::from_str::<CatalogFile>(&s)?
        } else {
            CatalogFile {
                next_database_id: FIRST_USER_DATABASE_ID,
                next_object_id: FIRST_USER_OBJECT_ID,
                ..Default::default()
            }
        };

        let mut mgr = Self {
            data_dir,
            planning: false,
            current_db: "master".to_string(),
            databases: HashMap::new(),
            tables: HashMap::new(),
            pending_storage_drops: cf.pending_storage_drops,
            views: HashMap::new(),
            procedures: HashMap::new(),
            functions: HashMap::new(),
            triggers: HashMap::new(),
            sequences: HashMap::new(),
            synonyms: HashMap::new(),
            user_types: HashMap::new(),
            next_database_id: cf.next_database_id.max(FIRST_USER_DATABASE_ID),
            next_object_id: cf.next_object_id.max(FIRST_USER_OBJECT_ID),
            storage,
            extended_properties: cf.extended_properties.clone(),
            identity_reserved: HashMap::new(),
            identity_dirty: false, // PERF
            catalog_dirty: false,
        };

        // Re-index databases with lowercase keys
        let from_version = cf.catalog_version;
        for (_, mut db) in cf.databases {
            db.ensure_builtin_schemas();
            mgr.databases.insert(db.name.to_ascii_lowercase(), db);
        }

        // Bootstrap system databases: master(1), tempdb(2), model(3), msdb(4). A migração de nível (tempdb/model/msdb
        // -> padrão) vale só para catálogo anterior ao SQL Server 2025: depois de gravado com `catalog_version` 1, o
        // nível escolhido pelo usuário com ALTER DATABASE é respeitado.
        mgr.bootstrap_system_databases(from_version < CATALOG_VERSION);

        // Re-index tables with normalized db.schema.name keys (migrating legacy catalog_meta.json)
        let mut max_obj_id = mgr.next_object_id - 1;
        for (_, mut tbl) in cf.tables {
            if let Some(map) = &tbl.partition_map {
                map.validate(&tbl)?;
            }
            if tbl.database.is_empty() {
                tbl.database = "master".to_string();
            }
            if tbl.storage_key.is_empty() {
                tbl.storage_key = Self::compute_storage_key(&tbl.database, &tbl.schema, &tbl.name);
            }
            max_obj_id = max_obj_id.max(tbl.object_id);
            for c in &tbl.constraints {
                max_obj_id = max_obj_id.max(c.object_id);
            }
            let key = Self::obj_key(&tbl.database, &tbl.schema, &tbl.name);
            mgr.tables.insert(key, tbl);
        }
        for (_, mut v) in cf.views {
            if v.database.is_empty() {
                v.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(v.object_id);
            let key = Self::obj_key(&v.database, &v.schema, &v.name);
            mgr.views.insert(key, v);
        }
        for (_, mut p) in cf.procedures {
            if p.database.is_empty() {
                p.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(p.object_id);
            let key = Self::obj_key(&p.database, &p.schema, &p.name);
            mgr.procedures.insert(key, p);
        }
        for (_, mut f) in cf.functions {
            if f.database.is_empty() {
                f.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(f.object_id);
            let key = Self::obj_key(&f.database, &f.schema, &f.name);
            mgr.functions.insert(key, f);
        }
        for (_, mut t) in cf.triggers {
            if t.database.is_empty() {
                t.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(t.object_id);
            let key = Self::obj_key(&t.database, &t.schema, &t.name);
            mgr.triggers.insert(key, t);
        }
        for (_, mut s) in cf.sequences {
            if s.database.is_empty() {
                s.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(s.object_id);
            let key = Self::obj_key(&s.database, &s.schema, &s.name);
            mgr.sequences.insert(key, s);
        }
        for (_, mut syn) in cf.synonyms {
            if syn.database.is_empty() {
                syn.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(syn.object_id);
            let key = Self::obj_key(&syn.database, &syn.schema, &syn.name);
            mgr.synonyms.insert(key, syn);
        }
        for (_, mut ut) in cf.user_types {
            if ut.database.is_empty() {
                ut.database = "master".to_string();
            }
            max_obj_id = max_obj_id.max(ut.object_id).max(ut.table_object_id);
            let key = Self::obj_key(&ut.database, &ut.schema, &ut.name);
            mgr.user_types.insert(key, ut);
        }

        if mgr.next_object_id <= max_obj_id {
            mgr.next_object_id = max_obj_id + 1;
        }

        // Assign deterministic object_ids to any migrated legacy tables missing one
        let mut legacy_keys: Vec<String> = mgr
            .tables
            .iter()
            .filter(|(_, t)| t.object_id == 0)
            .map(|(k, _)| k.clone())
            .collect();
        legacy_keys.sort();
        for k in legacy_keys {
            let oid = mgr.alloc_object_id();
            if let Some(t) = mgr.tables.get_mut(&k) {
                t.object_id = oid;
            }
        }

        let max_db_id = mgr
            .databases
            .values()
            .map(|d| d.database_id)
            .max()
            .unwrap_or(FIRST_USER_DATABASE_ID - 1);
        if mgr.next_database_id <= max_db_id {
            mgr.next_database_id = max_db_id + 1;
        }

        // A migração de nível fica só em memória: abrir (checkdb, restore offline, outro processo) não regrava o
        // arquivo; ela é gravada na primeira gravação normal, junto com `catalog_version`.
        if !existed {
            mgr.persist()?;
        }

        Ok(mgr)
    }

    /// Cria os bancos de sistema que faltam e, se `migrate`, sobe tempdb/model/msdb para o nível padrão
    /// (master e bancos de usuário mantêm o nível).
    fn bootstrap_system_databases(&mut self, migrate: bool) {
        let now = now_epoch_ms();
        let system_dbs = [
            (1, "master", RecoveryModel::Simple),
            (2, "tempdb", RecoveryModel::Simple),
            (3, "model", RecoveryModel::Full),
            (4, "msdb", RecoveryModel::Simple),
        ];
        for (id, name, model) in system_dbs {
            let key = name.to_ascii_lowercase();
            let entry = self.databases.entry(key).or_insert_with(|| {
                DatabaseMeta::new(
                    id,
                    name,
                    model,
                    DEFAULT_COMPATIBILITY_LEVEL,
                    DEFAULT_COLLATION,
                    true,
                    now,
                )
            });
            entry.database_id = id;
            entry.is_system = true;
            entry.ensure_builtin_schemas();
            if migrate && name != "master" && entry.compatibility_level < DEFAULT_COMPATIBILITY_LEVEL {
                entry.compatibility_level = DEFAULT_COMPATIBILITY_LEVEL;
            }
        }
    }

    fn alloc_object_id(&mut self) -> i32 {
        let id = self.next_object_id;
        self.next_object_id += 1;
        id
    }

    fn db_key(db: &str) -> String {
        db.trim().to_ascii_lowercase()
    }

    fn obj_key(db: &str, schema: &str, name: &str) -> String {
        format!(
            "{}.{}.{}",
            db.trim().to_ascii_lowercase(),
            schema.trim().to_ascii_lowercase(),
            name.trim().to_ascii_lowercase()
        )
    }

    /// Chave das tabelas gravadas por versão antiga, que não a guardava. As novas usam `new_storage_key`.
    fn compute_storage_key(db: &str, schema: &str, name: &str) -> String {
        if db.eq_ignore_ascii_case("master") {
            format!("{}.{}", schema, name)
        } else {
            format!("{}.{}.{}", db, schema, name)
        }
    }

    /// Chave que nenhuma outra tabela usou: o WAL endereça linhas por ela, e a tabela apagada, renomeada ou desfeita não pode
    /// ser confundida com outra que ocupe o nome. `id` sai do contador de `object_id`, igual em todos os nós do cluster.
    fn new_storage_key(db: &str, schema: &str, name: &str, id: i32) -> String {
        format!("{}#{}", Self::compute_storage_key(db, schema, name), id)
    }

    /// Uma queda entre criar o armazenamento e gravar o catálogo repete o número: a chave que sobrou lá é pulada.
    fn free_storage_key(&mut self, db: &str, schema: &str, name: &str) -> (i32, String) {
        loop {
            let id = self.alloc_object_id();
            let key = Self::new_storage_key(db, schema, name, id);
            if !self.storage.has_table(&key) && !self.pending_storage_drops.contains(&key) {
                return (id, key);
            }
        }
    }

    fn resolve_db_and_schema(&self, db: &str, schema: &str) -> CasResult<(String, String, String)> {
        let db_meta = self.get_database(db).ok_or_else(|| {
            CasError::Sql {
                number: 911,
                message: format!("Database '{}' does not exist.", db),
            }
        })?;
        let schema_meta = db_meta
            .schemas
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(schema))
            .ok_or_else(|| CasError::Sql {
                number: 2760,
                message: format!(
                    "The specified schema name '{}' does not exist in database '{}'.",
                    schema, db_meta.name
                ),
            })?;
        Ok((
            db_meta.name.clone(),
            schema_meta.name.clone(),
            db_meta.collation_name.clone(),
        ))
    }

    fn object_name_exists_in_schema(&self, db: &str, schema: &str, name: &str) -> bool {
        let k = Self::obj_key(db, schema, name);
        self.tables.contains_key(&k)
            || self.views.contains_key(&k)
            || self.procedures.contains_key(&k)
            || self.functions.contains_key(&k)
            || self.triggers.contains_key(&k)
            || self.sequences.contains_key(&k)
            || self.synonyms.contains_key(&k)
    }

    /// Tabela do schema que tem a restrição.
    pub fn constraint_table(&self, db: &str, schema: &str, name: &str) -> Option<TableMeta> {
        self.list_tables_in_db(db, Some(schema)).into_iter().find(|t| t.constraints.iter().any(|c| c.name.eq_ignore_ascii_case(name)))
    }

    /// Objetos e restrições dividem os nomes do schema. O índice só divide os da própria tabela.
    pub fn object_name_taken(&self, db: &str, schema: &str, name: &str) -> bool {
        self.object_name_exists_in_schema(db, schema, name) || self.tables_in_db(db).any(|t|
            t.schema.eq_ignore_ascii_case(schema) && t.constraints.iter().any(|c| c.name.eq_ignore_ascii_case(name)))
    }

    pub fn constraint_name_taken_elsewhere(&self, db: &str, schema: &str, table: &str, name: &str) -> bool {
        self.object_name_exists_in_schema(db, schema, name) || self.tables_in_db(db).any(|t|
            t.schema.eq_ignore_ascii_case(schema) && !t.name.eq_ignore_ascii_case(table)
            && t.constraints.iter().any(|c| c.name.eq_ignore_ascii_case(name)))
    }

    fn constraint_name(
        &self, db: &str, schema: &str, base: &str, generated: bool, reserved: &HashSet<String>,
    ) -> CasResult<String> {
        let taken = |name: &str| reserved.contains(&name.to_ascii_lowercase()) || self.object_name_taken(db, schema, name);
        if !taken(base) {
            return Ok(base.to_string());
        }
        if !generated {
            return Err(CasError::Sql { number: 2714, message: format!("There is already an object named '{base}' in the database.") });
        }
        for i in 1..=u32::MAX {
            let name = format!("{base}_{i}");
            if !taken(&name) {
                return Ok(name);
            }
        }
        Err(CasError::Invalid(format!("Não foi possível gerar nome para a restrição '{base}'.")))
    }

    /// Calcula os nomes de todas as restrições do CREATE antes de criar o armazenamento.
    pub fn prepare_table_constraints(
        &self, db: &str, schema: &str, table: &str, columns: &[ColumnMeta], mut constraints: Vec<ConstraintMeta>,
    ) -> CasResult<Vec<ConstraintMeta>> {
        let mut reserved = HashSet::from([table.to_ascii_lowercase()]);
        if !constraints.iter().any(|c| matches!(c.kind, ConstraintKind::PrimaryKey { .. })) {
            let pk: Vec<_> = columns.iter().filter(|c| c.is_pk).map(|c| c.name.clone()).collect();
            if !pk.is_empty() {
                let clustered = !constraints.iter().any(|c| matches!(c.kind, ConstraintKind::Unique { is_clustered: true, .. }));
                let mut c = ConstraintMeta::primary_key(format!("PK_{table}"), schema, table, pk, clustered);
                c.is_system_named = true;
                constraints.push(c);
            }
        }
        for col in columns {
            if let Some(expr) = col.default_expr.as_ref() {
                if !constraints.iter().any(|c| matches!(&c.kind, ConstraintKind::Default { column, .. } if column.eq_ignore_ascii_case(&col.name))) {
                    let mut c = ConstraintMeta::default_constraint(format!("DF_{table}_{}", col.name), schema, table, &col.name, expr);
                    c.is_system_named = true;
                    constraints.push(c);
                }
            }
        }
        for generated in [false, true] {
            for c in constraints.iter_mut().filter(|c| c.is_system_named == generated) {
                c.name = self.constraint_name(db, schema, &c.name, generated, &reserved)?;
                reserved.insert(c.name.to_ascii_lowercase());
            }
        }
        Ok(constraints)
    }

    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    pub fn current_database(&self) -> &str {
        &self.current_db
    }

    pub fn set_current_database(&mut self, name: &str) -> CasResult<()> {
        let canon = self
            .get_database(name)
            .ok_or_else(|| CasError::Sql {
                number: 911,
                message: format!("Database '{}' does not exist.", name),
            })?
            .name
            .clone();
        self.current_db = canon;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Database CRUD
    // -------------------------------------------------------------------------

    pub fn create_database(&mut self, name: &str) -> CasResult<DatabaseMeta> {
        self.create_database_with_options(name, None, None, None)
    }

    pub fn create_database_with_options(
        &mut self,
        name: &str,
        collation: Option<&str>,
        recovery_model: Option<RecoveryModel>,
        compatibility_level: Option<u8>,
    ) -> CasResult<DatabaseMeta> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CasError::Invalid("database name cannot be empty".into()));
        }
        let key = Self::db_key(trimmed);
        if self.databases.contains_key(&key) {
            return Err(CasError::Sql {
                number: 1801,
                message: format!(
                    "Database '{}' already exists. Choose a different database name.",
                    trimmed
                ),
            });
        }
        let db_id = self.next_database_id;
        self.next_database_id += 1;
        let meta = DatabaseMeta::new(
            db_id,
            trimmed,
            recovery_model.unwrap_or(RecoveryModel::Full),
            compatibility_level.unwrap_or(DEFAULT_COMPATIBILITY_LEVEL),
            collation.unwrap_or(DEFAULT_COLLATION),
            false,
            now_epoch_ms(),
        );
        self.databases.insert(key, meta.clone());
        self.persist()?;
        Ok(meta)
    }

    pub fn drop_database(&mut self, name: &str) -> CasResult<()> {
        let key = Self::db_key(name);
        let db_meta = self.databases.get(&key).ok_or_else(|| CasError::Sql {
            number: 3701,
            message: format!(
                "Cannot drop the database '{}', because it does not exist.",
                name
            ),
        })?;
        if db_meta.is_system {
            return Err(CasError::Sql {
                number: 3708,
                message: format!("Cannot drop the system database '{}'.", db_meta.name),
            });
        }
        let db_canon = db_meta.name.clone();
        let database_id = db_meta.database_id;
        if self.tables.values().any(|table| table.database.eq_ignore_ascii_case(&db_canon) && table.partition_map.is_some()) {
            return Err(CasError::Invalid("O banco com tabelas particionadas não pode ser removido localmente".into()));
        }
        cassql_core::det::ensure_writable()?;
        self.storage.ensure_writable()?;
        let mut next = self.catalog_file();
        next.pending_storage_drops.extend(next.tables.values().filter(|t| t.database.eq_ignore_ascii_case(&db_canon))
            .map(|t| t.storage_key.clone()));
        next.tables.retain(|_, t| !t.database.eq_ignore_ascii_case(&db_canon));
        next.views.retain(|_, v| !v.database.eq_ignore_ascii_case(&db_canon));
        next.procedures.retain(|_, p| !p.database.eq_ignore_ascii_case(&db_canon));
        next.functions.retain(|_, f| !f.database.eq_ignore_ascii_case(&db_canon));
        next.triggers.retain(|_, t| !t.database.eq_ignore_ascii_case(&db_canon));
        next.sequences.retain(|_, s| !s.database.eq_ignore_ascii_case(&db_canon));
        next.synonyms.retain(|_, s| !s.database.eq_ignore_ascii_case(&db_canon));
        next.user_types.retain(|_, t| !t.database.eq_ignore_ascii_case(&db_canon));
        next.extended_properties.retain(|p| !p.database.eq_ignore_ascii_case(&db_canon));
        next.databases.remove(&key);

        // A remoção e a lista exata de chaves a limpar são publicadas juntas, antes de apagar qualquer página.
        let (staged, target) = self.stage_catalog(&next)?;
        cassql_core::replace::replace_file_durable(&staged, &target)?;
        self.pending_storage_drops = next.pending_storage_drops;
        self.databases = next.databases;
        self.tables.retain(|_, t| !t.database.eq_ignore_ascii_case(&db_canon));
        self.identity_reserved.retain(|(db, _), _| *db != database_id);
        self.views = next.views;
        self.procedures = next.procedures;
        self.functions = next.functions;
        self.triggers = next.triggers;
        self.sequences = next.sequences;
        self.synonyms = next.synonyms;
        self.user_types = next.user_types;
        self.extended_properties = next.extended_properties;
        if self.current_db.eq_ignore_ascii_case(&db_canon) {
            self.current_db = "master".to_string();
        }
        self.catalog_dirty = false;
        if let Err(error) = sync_restore_dir(&self.data_dir) {
            self.storage.require_recovery();
            return Err(error);
        }
        self.finish_storage_drops();
        Ok(())
    }

    fn finish_storage_drops(&mut self) {
        if self.pending_storage_drops.is_empty() {
            return;
        }
        for key in &self.pending_storage_drops {
            if self.tables.values().any(|table| &table.storage_key == key) {
                tracing::warn!(%key, "Armazenamento pendente continua referenciado no catálogo");
                return;
            }
            if self.storage.has_table(key) {
                if let Err(error) = self.storage.drop_table(key) {
                    tracing::warn!(%error, "Limpeza de armazenamento de banco adiada");
                    return;
                }
            }
            for index in self.storage.list_table_indexes(key) {
                if let Err(error) = self.storage.drop_index_or_keep(&index.name) {
                    tracing::warn!(%error, "Limpeza de índices de banco adiada");
                    return;
                }
            }
        }
        if let Err(error) = self.storage.commit_flush() {
            tracing::warn!(%error, "Gravação da limpeza de banco adiada");
            return;
        }
        let pending = std::mem::take(&mut self.pending_storage_drops);
        if let Err(error) = self.persist() {
            self.pending_storage_drops = pending;
            tracing::warn!(%error, "Lista de limpeza de banco ainda pendente");
        }
    }

    pub fn list_databases(&self) -> Vec<DatabaseMeta> {
        let mut dbs: Vec<DatabaseMeta> = self.databases.values().cloned().collect();
        dbs.sort_by_key(|d| d.database_id);
        dbs
    }

    pub fn get_database(&self, name: &str) -> Option<&DatabaseMeta> {
        self.databases.get(&Self::db_key(name))
    }

    pub fn database_exists(&self, name: &str) -> bool {
        self.databases.contains_key(&Self::db_key(name))
    }

    pub fn alter_database_state(&mut self, name: &str, state: DatabaseState) -> CasResult<()> {
        let key = Self::db_key(name);
        let db = self
            .databases
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", name)))?;
        db.state = state;
        if state != DatabaseState::Online {
            for table in self.tables.values().filter(|t| t.database.eq_ignore_ascii_case(name)) {
                self.storage.forget_text_rows(&table.storage_key);
            }
        }
        self.persist()
    }

    pub fn alter_database_recovery_model(
        &mut self,
        name: &str,
        model: RecoveryModel,
    ) -> CasResult<()> {
        let key = Self::db_key(name);
        let db = self
            .databases
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", name)))?;
        db.recovery_model = model;
        self.persist()
    }

    // ADM: `ALTER DATABASE x SET READ_ONLY|READ_WRITE / SINGLE_USER|RESTRICTED_USER|MULTI_USER`.
    pub fn alter_database_access(
        &mut self,
        name: &str,
        read_only: bool,
        user_access: &str,
    ) -> CasResult<()> {
        let key = Self::db_key(name);
        let db = self.databases.get_mut(&key).ok_or_else(|| CasError::Sql {
            number: 911,
            message: format!("Database '{}' does not exist.", name),
        })?;
        db.is_read_only = read_only;
        db.user_access = user_access.to_string();
        self.persist()
    }

    /// `ALTER DATABASE x COLLATE c`: persists the database default collation (existing columns keep theirs).
    pub fn alter_database_collation(&mut self, name: &str, collation: &str) -> CasResult<()> {
        let key = Self::db_key(name);
        let db = self.databases.get_mut(&key).ok_or_else(|| CasError::Sql {
            number: 911,
            message: format!("Database '{}' does not exist.", name),
        })?;
        db.collation_name = collation.trim().to_string();
        self.persist()
    }

    /// `ALTER DATABASE old MODIFY NAME = new` / `sp_renamedb`.
    /// Errors: 911 unknown database, 5030 system database (master/model/msdb/tempdb), 1801 new name exists.
    /// Rewrites the database name in every catalog object and re-keys the maps, then persists
    /// `catalog_meta.json` atomically. Row storage (`casdata.db` / `catalog.json` of the storage layer) is a
    /// single shared store keyed by each table's `storage_key`, which is deliberately left unchanged
    /// (there is no per-database folder to move), so no data is copied.
    pub fn rename_database(&mut self, old: &str, new: &str) -> CasResult<DatabaseMeta> {
        let old_key = Self::db_key(old);
        let new_name = new.trim().to_string();
        if new_name.is_empty() {
            return Err(CasError::Invalid("database name cannot be empty".into()));
        }
        let Some(db_meta) = self.databases.get(&old_key) else {
            return Err(CasError::Sql {
                number: 911,
                message: format!("Database '{}' does not exist.", old.trim()),
            });
        };
        let is_system_name = matches!(
            old_key.as_str(),
            "master" | "model" | "msdb" | "tempdb"
        );
        if db_meta.is_system || is_system_name {
            return Err(CasError::Sql {
                number: 5030,
                message: format!(
                    "The database '{}' could not be exclusively locked to perform the operation (system database cannot be renamed).",
                    db_meta.name
                ),
            });
        }
        let new_key = Self::db_key(&new_name);
        if new_key != old_key && self.databases.contains_key(&new_key) {
            return Err(CasError::Sql {
                number: 1801,
                message: format!(
                    "Database '{}' already exists. Choose a different database name.",
                    new_name
                ),
            });
        }
        let old_canon = db_meta.name.clone();

        let mut meta = self.databases.remove(&old_key).expect("checked above");
        meta.name = new_name.clone();
        for s in &mut meta.schemas {
            s.database = new_name.clone();
        }
        self.databases.insert(new_key, meta.clone());

        let belongs = |db: &str| db.eq_ignore_ascii_case(&old_canon);
        let tables = std::mem::take(&mut self.tables);
        for (k, mut t) in tables {
            if belongs(&t.database) {
                t.database = new_name.clone();
                for c in &mut t.constraints {
                    c.database = new_name.clone();
                }
                for i in &mut t.indexes {
                    i.database = new_name.clone();
                }
                self.tables.insert(Self::obj_key(&new_name, &t.schema, &t.name), t);
            } else {
                self.tables.insert(k, t);
            }
        }
        macro_rules! rekey {
            ($map:ident) => {{
                let m = std::mem::take(&mut self.$map);
                for (k, mut o) in m {
                    if belongs(&o.database) {
                        o.database = new_name.clone();
                        self.$map.insert(Self::obj_key(&new_name, &o.schema, &o.name), o);
                    } else {
                        self.$map.insert(k, o);
                    }
                }
            }};
        }
        rekey!(views);
        rekey!(procedures);
        rekey!(functions);
        rekey!(triggers);
        rekey!(sequences);
        rekey!(synonyms);
        rekey!(user_types); // CAT2
        for p in &mut self.extended_properties {
            if belongs(&p.database) {
                p.database = new_name.clone();
            }
        }

        if self.current_db.eq_ignore_ascii_case(&old_canon) {
            self.current_db = new_name;
        }
        self.persist()?;
        Ok(meta)
    }

    /// O SQL Server 2025 aceita 100, 110, ..., 170 (Learn: ALTER DATABASE compatibility level); o resto é 15048. `level`
    /// chega como `i64` para que 256, 1000 ou -170 também caiam no 15048 (não cabem em `u8`). Público para o `ALTER
    /// DATABASE` validar ANTES de aplicar as outras opções do mesmo comando.
    pub fn validate_compatibility_level(level: i64) -> CasResult<u8> {
        // ponytail: a página de erros só traz o modelo de 5 valores ("%d, %d, %d, %d or %d"); o texto com os 8 valores
        // de 2025 é extrapolado desse modelo.
        match u8::try_from(level) {
            Ok(l) if (100..=170).contains(&l) && l.is_multiple_of(10) => Ok(l),
            _ => Err(CasError::Sql {
                number: 15048,
                message: "Valid values of the database compatibility level are 100, 110, 120, 130, 140, 150, 160 or 170.".into(),
            }),
        }
    }

    pub fn alter_database_compatibility_level(&mut self, name: &str, level: i64) -> CasResult<()> {
        let level = Self::validate_compatibility_level(level)?;
        let key = Self::db_key(name);
        let db = self
            .databases
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", name)))?;
        db.compatibility_level = level;
        self.persist()
    }

    // -------------------------------------------------------------------------
    // Schema CRUD
    // -------------------------------------------------------------------------

    pub fn create_schema(&mut self, name: &str) -> CasResult<SchemaMeta> {
        let db = self.current_db.clone();
        self.create_schema_in_db(&db, name)
    }

    pub fn create_schema_in_db(&mut self, db: &str, name: &str) -> CasResult<SchemaMeta> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(CasError::Invalid("schema name cannot be empty".into()));
        }
        let db_key = Self::db_key(db);
        let db_meta = self.databases.get_mut(&db_key).ok_or_else(|| CasError::Sql {
            number: 911,
            message: format!("Database '{}' does not exist.", db),
        })?;
        if db_meta
            .schemas
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(trimmed))
        {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    trimmed
                ),
            });
        }
        let schema_id = db_meta.next_schema_id;
        db_meta.next_schema_id += 1;
        let sm = SchemaMeta {
            schema_id,
            database: db_meta.name.clone(),
            name: trimmed.to_string(),
            principal_id: 1,
        };
        db_meta.schemas.push(sm.clone());
        self.persist()?;
        Ok(sm)
    }

    pub fn drop_schema(&mut self, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_schema_in_db(&db, name)
    }

    pub fn drop_schema_in_db(&mut self, db: &str, name: &str) -> CasResult<()> {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "dbo" | "sys" | "information_schema" | "guest"
        ) {
            return Err(CasError::Sql {
                number: 15151,
                message: format!("Cannot drop built-in schema '{}'.", name),
            });
        }
        let has_objects = self
            .tables
            .values()
            .any(|t| t.database.eq_ignore_ascii_case(db) && t.schema.eq_ignore_ascii_case(name))
            || self
                .views
                .values()
                .any(|v| v.database.eq_ignore_ascii_case(db) && v.schema.eq_ignore_ascii_case(name))
            || self
                .procedures
                .values()
                .any(|p| p.database.eq_ignore_ascii_case(db) && p.schema.eq_ignore_ascii_case(name))
            || self
                .functions
                .values()
                .any(|f| f.database.eq_ignore_ascii_case(db) && f.schema.eq_ignore_ascii_case(name))
            || self
                .triggers
                .values()
                .any(|t| t.database.eq_ignore_ascii_case(db) && t.schema.eq_ignore_ascii_case(name))
            || self
                .sequences
                .values()
                .any(|s| s.database.eq_ignore_ascii_case(db) && s.schema.eq_ignore_ascii_case(name))
            || self
                .synonyms
                .values()
                .any(|s| s.database.eq_ignore_ascii_case(db) && s.schema.eq_ignore_ascii_case(name));
        if has_objects {
            return Err(CasError::Sql {
                number: 3729,
                message: format!(
                    "Cannot drop schema '{}' because it is being referenced by one or more objects.",
                    name
                ),
            });
        }
        let db_key = Self::db_key(db);
        let db_meta = self.databases.get_mut(&db_key).ok_or_else(|| CasError::Sql {
            number: 911,
            message: format!("Database '{}' does not exist.", db),
        })?;
        let pos = db_meta
            .schemas
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| CasError::Sql {
                number: 15151,
                message: format!(
                    "Cannot drop the schema '{}', because it does not exist.",
                    name
                ),
            })?;
        db_meta.schemas.remove(pos);
        self.persist()
    }

    pub fn list_schemas(&self) -> Vec<SchemaMeta> {
        self.list_schemas_in_db(&self.current_db)
    }

    pub fn list_schemas_in_db(&self, db: &str) -> Vec<SchemaMeta> {
        let mut out = self
            .get_database(db)
            .map(|d| d.schemas.clone())
            .unwrap_or_default();
        out.sort_by_key(|s| s.schema_id);
        out
    }

    pub fn get_schema(&self, db: &str, name: &str) -> Option<&SchemaMeta> {
        self.get_database(db)?
            .schemas
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
    }

    pub fn schema_exists(&self, db: &str, name: &str) -> bool {
        self.get_schema(db, name).is_some()
    }

    // -------------------------------------------------------------------------
    // Table CRUD (backward-compatible methods + multi-DB extensions)
    // -------------------------------------------------------------------------

    pub fn create_table(
        &mut self,
        schema: &str,
        name: &str,
        columns: Vec<ColumnMeta>,
    ) -> CasResult<()> {
        let db = self.current_db.clone();
        self.create_table_in_db(&db, schema, name, columns)
            .map(|_| ())
    }

    pub fn create_table_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        columns: Vec<ColumnMeta>,
    ) -> CasResult<TableMeta> {
        self.create_table_with_constraints(db, schema, name, columns, Vec::new())
    }

    pub fn create_table_with_constraints(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        columns: Vec<ColumnMeta>,
        extra_constraints: Vec<ConstraintMeta>,
    ) -> CasResult<TableMeta> {
        self.create_table_with_undo(db, schema, name, columns, extra_constraints, |_| Ok(()))
    }

    /// Executa a preparação do WAL antes de criar o armazenamento ou publicar a tabela.
    pub fn create_table_with_undo(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        mut columns: Vec<ColumnMeta>,
        extra_constraints: Vec<ConstraintMeta>,
        before_storage: impl FnOnce(&str) -> CasResult<()>,
    ) -> CasResult<TableMeta> {
        let (db_canon, schema_canon, db_collation) = self.resolve_db_and_schema(db, schema)?;
        if name.trim().is_empty() {
            return Err(CasError::Invalid("table name cannot be empty".into()));
        }
        if self.object_name_taken(&db_canon, &schema_canon, name) {
            return Err(CasError::Invalid(format!(
                "table exists: {}.{}",
                schema_canon, name
            )));
        }

        // Check duplicate column names (case-insensitive)
        for i in 0..columns.len() {
            for j in (i + 1)..columns.len() {
                if columns[i].name.eq_ignore_ascii_case(&columns[j].name) {
                    return Err(CasError::Sql {
                        number: 2705,
                        message: format!(
                            "Column names in each table must be unique. Column name '{}' in table '{}.{}' is specified more than once.",
                            columns[j].name, schema_canon, name
                        ),
                    });
                }
            }
        }

        for col in &mut columns {
            col.normalize_type_metadata(&db_collation);
        }
        let extra_constraints = self.prepare_table_constraints(&db_canon, &schema_canon, name, &columns, extra_constraints)?;

        let (object_id, storage_key) = self.free_storage_key(&db_canon, &schema_canon, name);
        before_storage(&storage_key)?;
        let cols_def: Vec<ColumnDef> = columns
            .iter()
            .map(|c| ColumnDef {
                name: c.name.clone(),
                type_name: c.type_name.clone(),
                nullable: c.nullable,
            })
            .collect();
        self.storage.create_table(TableDef {
            name: storage_key.clone(),
            columns: cols_def,
            pages: vec![],
        })?;

        let now = now_epoch_ms();
        let mut constraints: Vec<ConstraintMeta> = Vec::new();
        let mut indexes: Vec<IndexCatalogMeta> = Vec::new();

        // Register explicit constraints first
        for mut c in extra_constraints {
            c.object_id = self.alloc_object_id();
            c.database = db_canon.clone();
            c.schema = schema_canon.clone();
            c.table_name = name.to_string();
            if c.created_at_ms == 0 {
                c.created_at_ms = now;
            }
            match &c.kind {
                ConstraintKind::PrimaryKey {
                    columns: pk_cols,
                    is_clustered,
                } => {
                    for pkc in pk_cols {
                        if let Some(col) = columns
                            .iter_mut()
                            .find(|col| col.name.eq_ignore_ascii_case(pkc))
                        {
                            col.is_pk = true;
                            col.nullable = false;
                        }
                    }
                    let idx_id = Self::next_index_id_for(&indexes, *is_clustered);
                    indexes.push(IndexCatalogMeta {
                        index_id: idx_id,
                        database: db_canon.clone(),
                        name: c.name.clone(),
                        schema: schema_canon.clone(),
                        table: name.to_string(),
                        is_unique: true,
                        is_clustered: *is_clustered,
                        is_primary_key: true,
                        is_unique_constraint: false,
                        columns: pk_cols
                            .iter()
                            .map(|cn| IndexColumnMeta {
                                name: cn.clone(),
                                is_descending: false,
                            })
                            .collect(),
                        include_columns: Vec::new(),
                        filter_expr: None,
                        is_disabled: false,
                    });
                }
                ConstraintKind::Unique {
                    columns: uq_cols,
                    is_clustered,
                } => {
                    let idx_id = Self::next_index_id_for(&indexes, *is_clustered);
                    indexes.push(IndexCatalogMeta {
                        index_id: idx_id,
                        database: db_canon.clone(),
                        name: c.name.clone(),
                        schema: schema_canon.clone(),
                        table: name.to_string(),
                        is_unique: true,
                        is_clustered: *is_clustered,
                        is_primary_key: false,
                        is_unique_constraint: true,
                        columns: uq_cols
                            .iter()
                            .map(|cn| IndexColumnMeta {
                                name: cn.clone(),
                                is_descending: false,
                            })
                            .collect(),
                        include_columns: Vec::new(),
                        filter_expr: None,
                        is_disabled: false,
                    });
                }
                _ => {}
            }
            constraints.push(c);
        }

        let meta = TableMeta {
            object_id,
            database: db_canon.clone(),
            schema: schema_canon.clone(),
            name: name.to_string(),
            columns,
            constraints,
            indexes,
            storage_key,
            created_at_ms: now,
            modified_at_ms: now,
            partition_map: None,
        };
        let key = Self::obj_key(&db_canon, &schema_canon, name);
        self.tables.insert(key.clone(), meta.clone());
        if let Err(error) = self.persist() {
            // Quem chama só cria os índices da chave depois: recusada, a tabela não pode ficar valendo sem eles.
            self.tables.remove(&key);
            let _ = self.storage.drop_table(&meta.storage_key);
            return Err(error);
        }
        Ok(meta)
    }

    pub fn drop_table(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_table_in_db(&db, schema, name)
    }

    pub fn drop_table_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        if self.tables.get(&key).is_some_and(|table| table.partition_map.is_some()) {
            return Err(CasError::Invalid("A tabela particionada não pode ser removida localmente".into()));
        }
        if let Some(removed) = self.tables.remove(&key) {
            let triggers = self.triggers.clone();
            // Also drop triggers attached to this table
            self.triggers.retain(|_, tr| {
                !(tr.database.eq_ignore_ascii_case(&removed.database)
                    && tr.table_schema.eq_ignore_ascii_case(&removed.schema)
                    && tr.table_name.eq_ignore_ascii_case(&removed.name))
            });
            // Antes de apagar as linhas: uma queda no meio não pode deixar a tabela no catálogo e já vazia.
            if let Err(error) = self.persist() {
                self.triggers = triggers;
                self.tables.insert(key, removed);
                return Err(error);
            }
            let _ = self.storage.drop_table(&removed.storage_key);
        }
        Ok(())
    }

    pub fn get_table(&self, schema: &str, name: &str) -> Option<&TableMeta> {
        self.get_table_in_db(&self.current_db, schema, name)
    }

    pub fn get_table_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&TableMeta> {
        self.tables.get(&Self::obj_key(db, schema, name))
    }

    /// Persiste a decisão de catálogo já confirmada pelo chamador. Não move dados entre shards.
    pub fn set_partition_map_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        object_id: i32,
        mut map: TablePartitionMap,
    ) -> CasResult<()> {
        cassql_core::det::ensure_writable()?;
        self.storage.ensure_writable()?;
        let key = Self::obj_key(db, schema, name);
        let table = self.tables.get(&key)
            .ok_or_else(|| CasError::NotFound(format!("Tabela '{schema}.{name}' não encontrada")))?;
        if object_id <= 0 || table.object_id != object_id {
            return Err(CasError::Invalid("A identidade da tabela diverge da decisão de partição".into()));
        }
        map.key_column = map.validate(table)?.to_owned();
        if let Some(previous) = &table.partition_map {
            if previous.as_ref() == &map {
                return Ok(());
            }
            if map.version <= previous.version || map.key_column != previous.key_column {
                return Err(CasError::Invalid("A versão do mapa deve avançar sem trocar a chave de partição".into()));
            }
        }

        let map = Box::new(map);
        let mut catalog = self.catalog_file();
        catalog.tables.get_mut(&key).unwrap().partition_map = Some(map.clone());
        let (staged, target) = self.stage_catalog(&catalog)?;
        if let Err(error) = move_restore_file(&staged, &target, true) {
            self.storage.require_recovery();
            return Err(error);
        }
        self.tables.get_mut(&key).unwrap().partition_map = Some(map);
        if let Err(error) = sync_restore_dir(&self.data_dir) {
            self.storage.require_recovery();
            return Err(error);
        }
        self.catalog_dirty = false;
        Ok(())
    }

    pub fn list_tables(&self, schema: Option<&str>) -> Vec<TableMeta> {
        self.list_tables_in_db(&self.current_db, schema)
    }

    pub fn list_tables_in_db(&self, db: &str, schema: Option<&str>) -> Vec<TableMeta> {
        let mut out: Vec<TableMeta> = self
            .tables
            .values()
            .filter(|t| {
                t.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|s| t.schema.eq_ignore_ascii_case(s))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|t| t.object_id);
        out
    }

    /// Como `list_tables_in_db`, sem ordem e sem copiar as tabelas.
    pub fn tables_in_db<'a>(&'a self, db: &'a str) -> impl Iterator<Item = &'a TableMeta> {
        self.tables.values().filter(move |t| t.database.eq_ignore_ascii_case(db))
    }

    pub fn table_exists(&self, schema: &str, name: &str) -> bool {
        self.table_exists_in_db(&self.current_db, schema, name)
    }

    pub fn table_exists_in_db(&self, db: &str, schema: &str, name: &str) -> bool {
        self.tables.contains_key(&Self::obj_key(db, schema, name))
    }

    pub fn storage_key_for(&self, db: &str, schema: &str, table: &str) -> Option<String> {
        self.get_table_in_db(db, schema, table)
            .map(|t| t.storage_key.clone())
    }

    pub fn find_table_by_storage_key(&self, storage_key: &str) -> Option<&TableMeta> {
        self.tables.values().find(|t| t.storage_key == storage_key)
    }

    /// Atomically renames a table (catalog metadata and triggers) within `db` under a single catalog mutation. The storage key
    /// stays the same: rows, indexes, locks, undo and WAL records keep addressing the table by it.
    pub fn rename_table_in_db(
        &mut self,
        db: &str,
        old_schema: &str,
        old_name: &str,
        new_schema: &str,
        new_name: &str,
    ) -> CasResult<(String, String, String, String)> {
        let names = self.rename_table_meta(db, old_schema, old_name, new_schema, new_name)?;
        self.persist()?;
        Ok(names)
    }

    fn rename_table_meta(
        &mut self,
        db: &str,
        old_schema: &str,
        old_name: &str,
        new_schema: &str,
        new_name: &str,
    ) -> CasResult<(String, String, String, String)> {
        let new_trimmed = new_name.trim();
        if new_trimmed.is_empty() {
            return Err(CasError::Invalid("new name cannot be empty".into()));
        }
        let old_key = Self::obj_key(db, old_schema, old_name);
        let old_tbl = self
            .tables
            .get(&old_key)
            .cloned()
            .ok_or_else(|| CasError::NotFound(format!("object '{}.{}' not found", old_schema, old_name)))?;

        let target_schema = if new_schema.trim().is_empty() {
            old_tbl.schema.clone()
        } else {
            new_schema.trim().to_string()
        };
        let target_key = Self::obj_key(&old_tbl.database, &target_schema, new_trimmed);
        if target_key != old_key && self.tables.contains_key(&target_key) {
            return Err(CasError::Invalid(format!(
                "target table '{}.{}' already exists",
                target_schema, new_trimmed
            )));
        }

        let mut new_tbl = old_tbl.clone();
        new_tbl.schema = target_schema.clone();
        new_tbl.name = new_trimmed.to_string();
        new_tbl.modified_at_ms = now_epoch_ms();
        for c in &mut new_tbl.constraints {
            c.schema = target_schema.clone();
            c.table_name = new_trimmed.to_string();
        }
        for idx in &mut new_tbl.indexes {
            idx.schema = target_schema.clone();
            idx.table = new_trimmed.to_string();
        }

        self.tables.remove(&old_key);
        self.tables.insert(target_key, new_tbl);

        for tr in self.triggers.values_mut() {
            if Self::trigger_on(tr, &old_tbl) {
                tr.table_schema = target_schema.clone();
                tr.table_name = new_trimmed.to_string();
            }
        }

        Ok((
            old_tbl.schema,
            old_tbl.name,
            target_schema,
            new_trimmed.to_string(),
        ))
    }

    /// Atomically renames a column in `db` while preserving constraints, indexes, and existing row data.
    pub fn rename_column_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        old_col: &str,
        new_col: &str,
    ) -> CasResult<(String, String, String, String)> {
        let new_trimmed = new_col.trim();
        if new_trimmed.is_empty() {
            return Err(CasError::Invalid("new name cannot be empty".into()));
        }
        let key = Self::obj_key(db, schema, table);
        let tbl = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}' not found", schema, table)))?;
        if tbl.partition_map.as_ref().is_some_and(|map| map.uses_column(old_col)) {
            return Err(CasError::Invalid("A chave de partição não pode ser renomeada localmente".into()));
        }

        if tbl
            .columns
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(new_trimmed) && !c.name.eq_ignore_ascii_case(old_col))
        {
            return Err(CasError::Invalid(format!(
                "column '{}' already exists on '{}.{}'",
                new_trimmed, tbl.schema, tbl.name
            )));
        }
        let Some(col) = tbl
            .columns
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(old_col))
        else {
            return Err(CasError::NotFound(format!(
                "column '{}' not found on '{}.{}'",
                old_col, tbl.schema, tbl.name
            )));
        };
        let old_col_canon = col.name.clone();
        col.name = new_trimmed.to_string();

        for idx in &mut tbl.indexes {
            for ic in &mut idx.columns {
                if ic.name.eq_ignore_ascii_case(&old_col_canon) {
                    ic.name = new_trimmed.to_string();
                }
            }
            for inc in &mut idx.include_columns {
                if inc.eq_ignore_ascii_case(&old_col_canon) {
                    *inc = new_trimmed.to_string();
                }
            }
        }
        for c in &mut tbl.constraints {
            match &mut c.kind {
                ConstraintKind::PrimaryKey { columns, .. }
                | ConstraintKind::Unique { columns, .. }
                | ConstraintKind::ForeignKey { columns, .. } => {
                    for col_name in columns {
                        if col_name.eq_ignore_ascii_case(&old_col_canon) {
                            *col_name = new_trimmed.to_string();
                        }
                    }
                }
                ConstraintKind::Default { column, .. } => {
                    if column.eq_ignore_ascii_case(&old_col_canon) {
                        *column = new_trimmed.to_string();
                    }
                }
                ConstraintKind::Check { .. } => {}
            }
        }
        tbl.modified_at_ms = now_epoch_ms();
        let sch_out = tbl.schema.clone();
        let tbl_out = tbl.name.clone();
        self.persist()?;
        Ok((sch_out, tbl_out, old_col_canon, new_trimmed.to_string()))
    }

    /// Transfers a schema-scoped object (table, view, procedure, function, sequence, synonym, or user type)
    /// from `obj_schema` to `target_schema` within `db` (`ALTER SCHEMA <target> TRANSFER <obj>`).
    pub fn transfer_object_schema_in_db(
        &mut self,
        db: &str,
        target_schema: &str,
        obj_schema: &str,
        obj_name: &str,
    ) -> CasResult<()> {
        let target_canon = self
            .get_database(db)
            .and_then(|d| {
                d.schemas
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(target_schema))
                    .map(|s| s.name.clone())
            })
            .ok_or_else(|| CasError::Sql {
                number: 15151,
                message: format!(
                    "Cannot find the schema '{}', because it does not exist or you do not have permission.",
                    target_schema
                ),
            })?;

        let old_key = Self::obj_key(db, obj_schema, obj_name);
        let taken = self.object_name_taken(db, &target_canon, obj_name);
        let in_use = || CasError::Sql { number: 15530, message: format!("The object with name \"{obj_name}\" already exists.") };

        // 1. Table (updates constraints, triggers and incoming FK refs)
        if let Some(tbl) = self.tables.get(&old_key).cloned() {
            if !tbl.schema.eq_ignore_ascii_case(&target_canon) {
                if taken {
                    return Err(in_use());
                }
                let (old_sch, old_nm, new_sch, _) = self.rename_table_meta(
                    &tbl.database,
                    &tbl.schema,
                    &tbl.name,
                    &target_canon,
                    &tbl.name,
                )?;
                for other in self.tables.values_mut() {
                    if !other.database.eq_ignore_ascii_case(&tbl.database) {
                        continue;
                    }
                    for c in &mut other.constraints {
                        if let ConstraintKind::ForeignKey {
                            ref_schema,
                            ref_table,
                            ..
                        } = &mut c.kind
                        {
                            if ref_schema.eq_ignore_ascii_case(&old_sch)
                                && ref_table.eq_ignore_ascii_case(&old_nm)
                            {
                                *ref_schema = new_sch.clone();
                            }
                        }
                    }
                }
                self.persist()?;
            }
            return Ok(());
        }

        // Helper macro for transferring non-table schema-scoped objects
        macro_rules! transfer_map {
            ($map:ident) => {
                if let Some(cur) = self.$map.get(&old_key).cloned() {
                    if cur.schema.eq_ignore_ascii_case(&target_canon) {
                        return Ok(());
                    }
                    let new_key = Self::obj_key(&cur.database, &target_canon, &cur.name);
                    // O tipo não divide os nomes com os objetos.
                    if self.$map.contains_key(&new_key) || (taken && stringify!($map) != "user_types") {
                        return Err(in_use());
                    }
                    let mut moved = self.$map.remove(&old_key).unwrap();
                    moved.schema = target_canon;
                    self.$map.insert(new_key, moved);
                    self.persist()?;
                    return Ok(());
                }
            };
        }

        transfer_map!(views);
        transfer_map!(procedures);
        transfer_map!(functions);
        transfer_map!(sequences);
        transfer_map!(synonyms);
        transfer_map!(user_types);

        Err(CasError::Sql {
            number: 15151,
            message: format!(
                "Cannot find the object '{}', because it does not exist or you do not have permission.",
                obj_name
            ),
        })
    }

    pub fn storage(&mut self) -> &mut StorageManager {
        &mut self.storage
    }

    pub fn storage_ref(&self) -> &StorageManager {
        &self.storage
    }

    // -------------------------------------------------------------------------
    // ALTER TABLE column operations & IDENTITY generation
    // -------------------------------------------------------------------------

    pub fn alter_table_add_column(
        &mut self,
        schema: &str,
        table: &str,
        column: ColumnMeta,
    ) -> CasResult<()> {
        let db = self.current_db.clone();
        self.alter_table_add_column_in_db(&db, schema, table, column)
    }

    pub fn alter_table_add_column_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        mut column: ColumnMeta,
    ) -> CasResult<()> {
        let db_collation = self
            .get_database(db)
            .map(|d| d.collation_name.clone())
            .unwrap_or_else(|| DEFAULT_COLLATION.to_string());
        let key = Self::obj_key(db, schema, table);
        {
            let tbl = self
                .tables
                .get(&key)
                .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
            if tbl
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&column.name))
            {
                return Err(CasError::Sql {
                    number: 2705,
                    message: format!(
                        "Column '{}' already exists in table '{}.{}'.",
                        column.name, tbl.schema, tbl.name
                    ),
                });
            }
        }
        column.normalize_type_metadata(&db_collation);
        let default_expr = column.default_expr.clone();
        let col_name = column.name.clone();
        let table_name = &self.tables[&key].name;
        let df_name = default_expr.as_ref().map(|_| self.constraint_name(
            db, schema, &format!("DF_{table_name}_{col_name}"), true, &HashSet::new(),
        )).transpose()?;
        let df_oid = if default_expr.is_some() {
            Some(self.alloc_object_id())
        } else {
            None
        };
        let now = now_epoch_ms();
        let tbl = self.tables.get_mut(&key).unwrap();
        tbl.columns.push(column);
        if let (Some(expr), Some(oid), Some(name)) = (default_expr, df_oid, df_name) {
            tbl.constraints.push(ConstraintMeta {
                object_id: oid,
                database: tbl.database.clone(),
                name,
                schema: tbl.schema.clone(),
                table_name: tbl.name.clone(),
                kind: ConstraintKind::Default {
                    column: col_name,
                    expr_sql: expr,
                },
                is_disabled: false,
                is_not_trusted: false,
                is_system_named: true,
                created_at_ms: now,
            });
        }
        tbl.modified_at_ms = now;
        self.persist()
    }

    pub fn alter_table_drop_column(
        &mut self,
        schema: &str,
        table: &str,
        column_name: &str,
    ) -> CasResult<()> {
        let db = self.current_db.clone();
        self.alter_table_drop_column_in_db(&db, schema, table, column_name)
    }

    pub fn alter_table_drop_column_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        column_name: &str,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, table);
        let tbl = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
        if tbl.partition_map.as_ref().is_some_and(|map| map.uses_column(column_name)) {
            return Err(CasError::Invalid("A chave de partição não pode ser removida localmente".into()));
        }
        let pos = tbl
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(column_name))
            .ok_or_else(|| CasError::Sql {
                number: 4924,
                message: format!(
                    "ALTER TABLE DROP COLUMN failed because column '{}' does not exist in table '{}.{}'.",
                    column_name, tbl.schema, tbl.name
                ),
            })?;
        tbl.columns.remove(pos);
        tbl.constraints.retain(|c| {
            !matches!(
                &c.kind,
                ConstraintKind::Default { column, .. }
                if column.eq_ignore_ascii_case(column_name)
            )
        });
        tbl.modified_at_ms = now_epoch_ms();
        self.persist()
    }

    pub fn alter_table_alter_column(
        &mut self,
        schema: &str,
        table: &str,
        column: ColumnMeta,
    ) -> CasResult<()> {
        let db = self.current_db.clone();
        self.alter_table_alter_column_in_db(&db, schema, table, column)
    }

    pub fn alter_table_alter_column_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        mut column: ColumnMeta,
    ) -> CasResult<()> {
        let db_collation = self
            .get_database(db)
            .map(|d| d.collation_name.clone())
            .unwrap_or_else(|| DEFAULT_COLLATION.to_string());
        column.normalize_type_metadata(&db_collation);
        let key = Self::obj_key(db, schema, table);
        let tbl = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
        if tbl.partition_map.as_ref().is_some_and(|map| map.uses_column(&column.name)) {
            return Err(CasError::Invalid("A chave de partição não pode ser alterada localmente".into()));
        }
        let target = tbl
            .columns
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(&column.name))
            .ok_or_else(|| {
                CasError::NotFound(format!("column '{}' on '{}.{}'", column.name, schema, table))
            })?;
        target.type_name = column.type_name;
        target.nullable = column.nullable;
        target.max_length = column.max_length;
        target.precision = column.precision;
        target.scale = column.scale;
        target.collation = column.collation;
        tbl.modified_at_ms = now_epoch_ms();
        self.persist()
    }

    /// Executa `change` sobre a definição de uma tabela sem gravar nada e a devolve como estava: serve para saber como ela
    /// ficaria. O resultado só passa a valer com `replace_table`.
    pub fn plan_table_change<T>(
        &mut self,
        table: &TableMeta,
        change: impl FnOnce(&mut Self) -> CasResult<T>,
    ) -> CasResult<T> {
        let catalog_dirty = self.catalog_dirty;
        self.planning = true;
        let planned = change(self);
        self.planning = false;
        self.catalog_dirty = catalog_dirty;
        self.tables.insert(Self::obj_key(&table.database, &table.schema, &table.name), table.clone());
        planned
    }

    /// Com `true`, o que mudar fica só na memória; `false` grava tudo de uma vez.
    pub fn hold_persist(&mut self, hold: bool) -> CasResult<()> {
        self.planning = hold;
        self.persist()
    }

    pub fn replace_table(&mut self, table: TableMeta) -> CasResult<()> {
        self.tables.insert(Self::obj_key(&table.database, &table.schema, &table.name), table);
        self.persist()
    }

    /// Chave para regravar as linhas da tabela em outro lugar.
    pub fn next_storage_key(&mut self, table: &TableMeta) -> String {
        self.free_storage_key(&table.database, &table.schema, &table.name).1
    }

    /// Allocates and persists the next IDENTITY value for the table's identity column.
    pub fn next_identity(&mut self, schema: &str, table: &str) -> CasResult<i64> {
        let db = self.current_db.clone();
        self.next_identity_in_db(&db, schema, table)
    }

    pub fn next_identity_in_db(&mut self, db: &str, schema: &str, table: &str) -> CasResult<i64> {
        let key = Self::obj_key(db, schema, table);
        let (table_id, at) = self.identity_column(db, &key)?;
        let col = &self.tables[&key].columns[at];
        if col.identity_increment == 0 {
            return Err(CasError::Invalid("IDENTITY increment cannot be 0".into()));
        }
        let next_val = if col.identity_has_generated {
            col.identity_current.checked_add(col.identity_increment).ok_or_else(identity_overflow)?
        } else {
            col.identity_seed
        };
        self.advance_identity(&key, table_id, at, next_val, false)?;
        Ok(next_val)
    }

    /// Reseeds the IDENTITY column of a table (DBCC CHECKIDENT RESEED semantics).
    pub fn reseed_identity(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        new_reseed_value: i64,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, table);
        let (table_id, at) = self.identity_column(db, &key)?;
        self.advance_identity(&key, table_id, at, new_reseed_value, true)
    }

    pub fn reset_identity(&mut self, db: &str, schema: &str, table: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, table);
        let (table_id, at) = self.identity_column(db, &key)?;
        self.store_identity(&key, table_id, at, 0, false, None)
    }

    fn identity_column(&self, db: &str, key: &str) -> CasResult<((i32, i32), usize)> {
        let table = self.tables.get(key).ok_or_else(|| CasError::NotFound(format!("table '{key}'")))?;
        let at = table.columns.iter().position(|col| col.is_identity)
            .ok_or_else(|| CasError::Invalid(format!("table '{key}' does not have an IDENTITY column")))?;
        let database = self.get_database(db).ok_or_else(|| CasError::NotFound(format!("database '{db}'")))?;
        Ok(((database.database_id, table.object_id), at))
    }

    fn advance_identity(&mut self, key: &str, table_id: (i32, i32), at: usize, value: i64, reseed: bool) -> CasResult<()> {
        let col = &self.tables[key].columns[at];
        let (min, max, block) = identity_range(col);
        if !(min..=max).contains(&value) {
            return Err(identity_overflow());
        }
        let increment = i128::from(col.identity_increment);
        if !reseed && self.identity_reserved.get(&table_id).is_some_and(|&end| {
            if increment < 0 { value >= end } else { value <= end }
        }) {
            self.tables.get_mut(key).unwrap().columns[at].identity_current = value;
            self.identity_dirty = true;
            return Ok(());
        }
        let max_steps = if increment < 0 {
            (i128::from(value) - i128::from(min)) / -increment
        } else if increment > 0 {
            (i128::from(max) - i128::from(value)) / increment
        } else {
            0
        };
        let end = (i128::from(value) + increment * max_steps.min(block - 1)) as i64;
        self.store_identity(key, table_id, at, value, true, Some(end))
    }

    fn store_identity(&mut self, key: &str, table_id: (i32, i32), at: usize, value: i64, generated: bool, end: Option<i64>) -> CasResult<()> {
        let col = &mut self.tables.get_mut(key).unwrap().columns[at];
        let previous = (col.identity_current, col.identity_has_generated);
        (col.identity_current, col.identity_has_generated) = (value, generated);
        let previous_end = self.identity_reserved.remove(&table_id);
        self.identity_reserved.extend(end.map(|end| (table_id, end)));
        if let Err(error) = self.persist_identity() {
            let col = &mut self.tables.get_mut(key).unwrap().columns[at];
            (col.identity_current, col.identity_has_generated) = previous;
            self.identity_reserved.remove(&table_id);
            self.identity_reserved.extend(previous_end.map(|end| (table_id, end)));
            return Err(error);
        }
        self.identity_dirty |= end.is_some_and(|end| end != value);
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Constraints CRUD
    // -------------------------------------------------------------------------

    pub fn add_constraint(
        &mut self,
        schema: &str,
        table: &str,
        constraint: ConstraintMeta,
    ) -> CasResult<ConstraintMeta> {
        let db = self.current_db.clone();
        self.add_constraint_in_db(&db, schema, table, constraint)
    }

    pub fn add_constraint_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        mut constraint: ConstraintMeta,
    ) -> CasResult<ConstraintMeta> {
        let key = Self::obj_key(db, schema, table);
        let (db_canon, schema_canon, table_canon) = {
            let tbl = self
                .tables
                .get(&key)
                .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
            (tbl.database.clone(), tbl.schema.clone(), tbl.name.clone())
        };
        constraint.name = self.constraint_name(&db_canon, &schema_canon, &constraint.name, constraint.is_system_named, &HashSet::new())?;

        // Validate referenced table for ForeignKey
        if let ConstraintKind::ForeignKey {
            ref ref_schema,
            ref ref_table,
            ..
        } = constraint.kind
        {
            if !self.table_exists_in_db(&db_canon, ref_schema, ref_table) {
                return Err(CasError::Sql {
                    number: 1767,
                    message: format!(
                        "Foreign key '{}' references invalid table '{}.{}'.",
                        constraint.name, ref_schema, ref_table
                    ),
                });
            }
        }

        let oid = self.alloc_object_id();
        let now = now_epoch_ms();
        constraint.object_id = oid;
        constraint.database = db_canon.clone();
        constraint.schema = schema_canon.clone();
        constraint.table_name = table_canon.clone();
        if constraint.created_at_ms == 0 {
            constraint.created_at_ms = now;
        }

        let tbl = self.tables.get_mut(&key).unwrap();
        match &constraint.kind {
            ConstraintKind::PrimaryKey {
                columns,
                is_clustered,
            } => {
                for pkc in columns {
                    if let Some(col) = tbl
                        .columns
                        .iter_mut()
                        .find(|col| col.name.eq_ignore_ascii_case(pkc))
                    {
                        col.is_pk = true;
                        col.nullable = false;
                    }
                }
                let idx_id = Self::next_index_id_for(&tbl.indexes, *is_clustered);
                tbl.indexes.push(IndexCatalogMeta {
                    index_id: idx_id,
                    database: db_canon,
                    name: constraint.name.clone(),
                    schema: schema_canon,
                    table: table_canon,
                    is_unique: true,
                    is_clustered: *is_clustered,
                    is_primary_key: true,
                    is_unique_constraint: false,
                    columns: columns
                        .iter()
                        .map(|cn| IndexColumnMeta {
                            name: cn.clone(),
                            is_descending: false,
                        })
                        .collect(),
                    include_columns: Vec::new(),
                    filter_expr: None,
                    is_disabled: false,
                });
            }
            ConstraintKind::Unique {
                columns,
                is_clustered,
            } => {
                let idx_id = Self::next_index_id_for(&tbl.indexes, *is_clustered);
                tbl.indexes.push(IndexCatalogMeta {
                    index_id: idx_id,
                    database: db_canon,
                    name: constraint.name.clone(),
                    schema: schema_canon,
                    table: table_canon,
                    is_unique: true,
                    is_clustered: *is_clustered,
                    is_primary_key: false,
                    is_unique_constraint: true,
                    columns: columns
                        .iter()
                        .map(|cn| IndexColumnMeta {
                            name: cn.clone(),
                            is_descending: false,
                        })
                        .collect(),
                    include_columns: Vec::new(),
                    filter_expr: None,
                    is_disabled: false,
                });
            }
            ConstraintKind::Default { column, expr_sql } => {
                if let Some(col) = tbl
                    .columns
                    .iter_mut()
                    .find(|col| col.name.eq_ignore_ascii_case(column))
                {
                    col.default_expr = Some(expr_sql.clone());
                }
            }
            _ => {}
        }

        tbl.constraints.push(constraint.clone());
        tbl.modified_at_ms = now;
        self.persist()?;
        Ok(constraint)
    }

    pub fn drop_constraint(
        &mut self,
        schema: &str,
        table: &str,
        constraint_name: &str,
    ) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_constraint_in_db(&db, schema, table, constraint_name)
    }

    pub fn drop_constraint_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        constraint_name: &str,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, table);
        let tbl = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
        let pos = tbl
            .constraints
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(constraint_name))
            .ok_or_else(|| CasError::Sql {
                number: 3728,
                message: format!("'{}' is not a constraint.", constraint_name),
            })?;
        if tbl.partition_map.is_some() && matches!(tbl.constraints[pos].kind, ConstraintKind::PrimaryKey { .. }) {
            return Err(CasError::Invalid("A chave primária da tabela particionada não pode ser removida localmente".into()));
        }
        let removed = tbl.constraints.remove(pos);
        match removed.kind {
            ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } => {
                tbl.indexes
                    .retain(|i| !i.name.eq_ignore_ascii_case(&removed.name));
            }
            ConstraintKind::Default { column, .. } => {
                if let Some(col) = tbl
                    .columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(&column))
                {
                    col.default_expr = None;
                }
            }
            _ => {}
        }
        tbl.modified_at_ms = now_epoch_ms();
        self.persist()
    }

    pub fn list_constraints(&self, schema: Option<&str>, table: Option<&str>) -> Vec<ConstraintMeta> {
        self.list_constraints_in_db(&self.current_db, schema, table)
    }

    pub fn list_constraints_in_db(
        &self,
        db: &str,
        schema: Option<&str>,
        table: Option<&str>,
    ) -> Vec<ConstraintMeta> {
        let mut out = Vec::new();
        for t in self.list_tables_in_db(db, schema) {
            if let Some(tn) = table {
                if !t.name.eq_ignore_ascii_case(tn) {
                    continue;
                }
            }
            out.extend(t.constraints);
        }
        out.sort_by_key(|c| c.object_id);
        out
    }

    // -------------------------------------------------------------------------
    // Indexes CRUD
    // -------------------------------------------------------------------------

    fn next_index_id_for(indexes: &[IndexCatalogMeta], is_clustered: bool) -> i32 {
        if is_clustered {
            1
        } else {
            let max_nc = indexes
                .iter()
                .map(|i| i.index_id)
                .filter(|&id| id >= 2)
                .max()
                .unwrap_or(1);
            max_nc + 1
        }
    }

    pub fn create_index(&mut self, index: IndexCatalogMeta) -> CasResult<IndexCatalogMeta> {
        let db = self.current_db.clone();
        self.create_index_in_db(&db, index)
    }

    pub fn create_index_in_db(
        &mut self,
        db: &str,
        mut index: IndexCatalogMeta,
    ) -> CasResult<IndexCatalogMeta> {
        let key = Self::obj_key(db, &index.schema, &index.table);
        let tbl = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", index.schema, index.table)))?;
        if tbl
            .indexes
            .iter()
            .any(|i| i.name.eq_ignore_ascii_case(&index.name))
        {
            return Err(CasError::Sql {
                number: 1913,
                message: format!(
                    "The operation failed because an index or statistics with name '{}' already exists on table '{}.{}'.",
                    index.name, tbl.schema, tbl.name
                ),
            });
        }
        if index.is_clustered && tbl.indexes.iter().any(|i| i.is_clustered) {
            return Err(CasError::Sql {
                number: 1902,
                message: format!(
                    "Cannot create more than one clustered index on table '{}.{}'.",
                    tbl.schema, tbl.name
                ),
            });
        }
        for col in &index.columns {
            if !tbl
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&col.name))
            {
                return Err(CasError::Sql {
                    number: 1911,
                    message: format!(
                        "Column name '{}' does not exist in the target table '{}.{}'.",
                        col.name, tbl.schema, tbl.name
                    ),
                });
            }
        }
        index.database = tbl.database.clone();
        index.schema = tbl.schema.clone();
        index.table = tbl.name.clone();
        index.index_id = Self::next_index_id_for(&tbl.indexes, index.is_clustered);
        tbl.indexes.push(index.clone());
        tbl.modified_at_ms = now_epoch_ms();
        self.persist()?;
        Ok(index)
    }

    pub fn drop_index(&mut self, schema: &str, table: &str, index_name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_index_in_db(&db, schema, table, index_name)
    }

    pub fn drop_index_in_db(
        &mut self,
        db: &str,
        schema: &str,
        table: &str,
        index_name: &str,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, table);
        let tbl = self
            .tables
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
        let pos = tbl
            .indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(index_name))
            .ok_or_else(|| CasError::Sql {
                number: 3701,
                message: format!(
                    "Cannot drop the index '{}.{}.{}', because it does not exist.",
                    schema, table, index_name
                ),
            })?;
        tbl.indexes.remove(pos);
        tbl.modified_at_ms = now_epoch_ms();
        self.persist()
    }

    pub fn get_index(
        &self,
        db: &str,
        schema: &str,
        table: &str,
        index_name: &str,
    ) -> Option<&IndexCatalogMeta> {
        self.get_table_in_db(db, schema, table)?
            .indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(index_name))
    }

    pub fn list_indexes(&self, schema: Option<&str>, table: Option<&str>) -> Vec<IndexCatalogMeta> {
        self.list_indexes_in_db(&self.current_db, schema, table)
    }

    pub fn list_indexes_in_db(
        &self,
        db: &str,
        schema: Option<&str>,
        table: Option<&str>,
    ) -> Vec<IndexCatalogMeta> {
        let mut out = Vec::new();
        for t in self.list_tables_in_db(db, schema) {
            if let Some(tn) = table {
                if !t.name.eq_ignore_ascii_case(tn) {
                    continue;
                }
            }
            out.extend(t.indexes);
        }
        out
    }

    // -------------------------------------------------------------------------
    // Views CRUD
    // -------------------------------------------------------------------------

    pub fn create_view(
        &mut self,
        schema: &str,
        name: &str,
        definition_sql: &str,
    ) -> CasResult<ViewMeta> {
        let db = self.current_db.clone();
        self.create_view_in_db(&db, schema, name, definition_sql, Vec::new())
    }

    pub fn create_view_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        definition_sql: &str,
        columns: Vec<ColumnMeta>,
    ) -> CasResult<ViewMeta> {
        let (db_canon, schema_canon, _) = self.resolve_db_and_schema(db, schema)?;
        if self.object_name_taken(&db_canon, &schema_canon, name) {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    name
                ),
            });
        }
        let now = now_epoch_ms();
        let meta = ViewMeta {
            object_id: self.alloc_object_id(),
            database: db_canon.clone(),
            schema: schema_canon.clone(),
            name: name.to_string(),
            definition_sql: definition_sql.to_string(),
            columns,
            is_schema_bound: false,
            created_at_ms: now,
            modified_at_ms: now,
        };
        self.views
            .insert(Self::obj_key(&db_canon, &schema_canon, name), meta.clone());
        self.persist()?;
        Ok(meta)
    }

    pub fn alter_view(
        &mut self,
        schema: &str,
        name: &str,
        definition_sql: &str,
    ) -> CasResult<ViewMeta> {
        let db = self.current_db.clone();
        self.alter_view_in_db(&db, schema, name, definition_sql, None)
    }

    pub fn alter_view_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        definition_sql: &str,
        columns: Option<Vec<ColumnMeta>>,
    ) -> CasResult<ViewMeta> {
        let key = Self::obj_key(db, schema, name);
        let view = self
            .views
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("view '{}.{}'", schema, name)))?;
        view.definition_sql = definition_sql.to_string();
        if let Some(cols) = columns {
            view.columns = cols;
        }
        view.modified_at_ms = now_epoch_ms();
        let cloned = view.clone();
        self.persist()?;
        Ok(cloned)
    }

    pub fn drop_view(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_view_in_db(&db, schema, name)
    }

    pub fn drop_view_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        self.views
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("view '{}.{}'", schema, name)))?;
        self.persist()
    }

    pub fn get_view(&self, schema: &str, name: &str) -> Option<&ViewMeta> {
        self.get_view_in_db(&self.current_db, schema, name)
    }

    pub fn get_view_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&ViewMeta> {
        self.views.get(&Self::obj_key(db, schema, name))
    }

    pub fn list_views(&self, schema: Option<&str>) -> Vec<ViewMeta> {
        self.list_views_in_db(&self.current_db, schema)
    }

    pub fn list_views_in_db(&self, db: &str, schema: Option<&str>) -> Vec<ViewMeta> {
        let mut out: Vec<ViewMeta> = self
            .views
            .values()
            .filter(|v| {
                v.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|s| v.schema.eq_ignore_ascii_case(s))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|v| v.object_id);
        out
    }

    // -------------------------------------------------------------------------
    // Stored Procedures CRUD
    // -------------------------------------------------------------------------

    pub fn create_procedure(&mut self, proc_meta: ProcedureMeta) -> CasResult<ProcedureMeta> {
        let db = self.current_db.clone();
        self.create_procedure_in_db(&db, proc_meta)
    }

    pub fn create_procedure_in_db(
        &mut self,
        db: &str,
        mut proc_meta: ProcedureMeta,
    ) -> CasResult<ProcedureMeta> {
        let (db_canon, schema_canon, _) = self.resolve_db_and_schema(db, &proc_meta.schema)?;
        if self.object_name_taken(&db_canon, &schema_canon, &proc_meta.name) {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    proc_meta.name
                ),
            });
        }
        let now = now_epoch_ms();
        proc_meta.object_id = self.alloc_object_id();
        proc_meta.database = db_canon.clone();
        proc_meta.schema = schema_canon.clone();
        proc_meta.created_at_ms = now;
        proc_meta.modified_at_ms = now;
        if proc_meta.definition_sql.is_empty() && !proc_meta.body_sql.is_empty() {
            proc_meta.definition_sql = format!(
                "CREATE PROCEDURE {}.{} AS {}",
                schema_canon, proc_meta.name, proc_meta.body_sql
            );
        }
        self.procedures.insert(
            Self::obj_key(&db_canon, &schema_canon, &proc_meta.name),
            proc_meta.clone(),
        );
        self.persist()?;
        Ok(proc_meta)
    }

    pub fn alter_procedure(&mut self, proc_meta: ProcedureMeta) -> CasResult<ProcedureMeta> {
        let db = self.current_db.clone();
        self.alter_procedure_in_db(&db, proc_meta)
    }

    pub fn alter_procedure_in_db(
        &mut self,
        db: &str,
        proc_meta: ProcedureMeta,
    ) -> CasResult<ProcedureMeta> {
        let key = Self::obj_key(db, &proc_meta.schema, &proc_meta.name);
        let existing = self.procedures.get_mut(&key).ok_or_else(|| {
            CasError::NotFound(format!("procedure '{}.{}'", proc_meta.schema, proc_meta.name))
        })?;
        existing.params = proc_meta.params;
        existing.body_sql = proc_meta.body_sql;
        existing.definition_sql = proc_meta.definition_sql;
        existing.modified_at_ms = now_epoch_ms();
        let cloned = existing.clone();
        self.persist()?;
        Ok(cloned)
    }

    pub fn drop_procedure(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_procedure_in_db(&db, schema, name)
    }

    pub fn drop_procedure_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        self.procedures
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("procedure '{}.{}'", schema, name)))?;
        self.persist()
    }

    pub fn get_procedure(&self, schema: &str, name: &str) -> Option<&ProcedureMeta> {
        self.get_procedure_in_db(&self.current_db, schema, name)
    }

    pub fn get_procedure_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&ProcedureMeta> {
        self.procedures.get(&Self::obj_key(db, schema, name))
    }

    pub fn list_procedures(&self, schema: Option<&str>) -> Vec<ProcedureMeta> {
        self.list_procedures_in_db(&self.current_db, schema)
    }

    pub fn list_procedures_in_db(&self, db: &str, schema: Option<&str>) -> Vec<ProcedureMeta> {
        let mut out: Vec<ProcedureMeta> = self
            .procedures
            .values()
            .filter(|p| {
                p.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|s| p.schema.eq_ignore_ascii_case(s))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|p| p.object_id);
        out
    }

    // -------------------------------------------------------------------------
    // Functions CRUD
    // -------------------------------------------------------------------------

    pub fn create_function(&mut self, func_meta: FunctionMeta) -> CasResult<FunctionMeta> {
        let db = self.current_db.clone();
        self.create_function_in_db(&db, func_meta)
    }

    pub fn create_function_in_db(
        &mut self,
        db: &str,
        mut func_meta: FunctionMeta,
    ) -> CasResult<FunctionMeta> {
        let (db_canon, schema_canon, _) = self.resolve_db_and_schema(db, &func_meta.schema)?;
        if self.object_name_taken(&db_canon, &schema_canon, &func_meta.name) {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    func_meta.name
                ),
            });
        }
        let now = now_epoch_ms();
        func_meta.object_id = self.alloc_object_id();
        func_meta.database = db_canon.clone();
        func_meta.schema = schema_canon.clone();
        func_meta.created_at_ms = now;
        func_meta.modified_at_ms = now;
        self.functions.insert(
            Self::obj_key(&db_canon, &schema_canon, &func_meta.name),
            func_meta.clone(),
        );
        self.persist()?;
        Ok(func_meta)
    }

    pub fn alter_function(&mut self, func_meta: FunctionMeta) -> CasResult<FunctionMeta> {
        let db = self.current_db.clone();
        self.alter_function_in_db(&db, func_meta)
    }

    pub fn alter_function_in_db(
        &mut self,
        db: &str,
        func_meta: FunctionMeta,
    ) -> CasResult<FunctionMeta> {
        let key = Self::obj_key(db, &func_meta.schema, &func_meta.name);
        let existing = self.functions.get_mut(&key).ok_or_else(|| {
            CasError::NotFound(format!("function '{}.{}'", func_meta.schema, func_meta.name))
        })?;
        existing.kind = func_meta.kind;
        existing.params = func_meta.params;
        existing.return_type = func_meta.return_type;
        existing.body_sql = func_meta.body_sql;
        existing.definition_sql = func_meta.definition_sql;
        existing.modified_at_ms = now_epoch_ms();
        let cloned = existing.clone();
        self.persist()?;
        Ok(cloned)
    }

    pub fn drop_function(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_function_in_db(&db, schema, name)
    }

    pub fn drop_function_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        self.functions
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("function '{}.{}'", schema, name)))?;
        self.persist()
    }

    pub fn get_function(&self, schema: &str, name: &str) -> Option<&FunctionMeta> {
        self.get_function_in_db(&self.current_db, schema, name)
    }

    pub fn get_function_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&FunctionMeta> {
        self.functions.get(&Self::obj_key(db, schema, name))
    }

    pub fn list_functions(&self, schema: Option<&str>) -> Vec<FunctionMeta> {
        self.list_functions_in_db(&self.current_db, schema)
    }

    pub fn list_functions_in_db(&self, db: &str, schema: Option<&str>) -> Vec<FunctionMeta> {
        let mut out: Vec<FunctionMeta> = self
            .functions
            .values()
            .filter(|f| {
                f.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|s| f.schema.eq_ignore_ascii_case(s))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|f| f.object_id);
        out
    }

    // -------------------------------------------------------------------------
    // Triggers CRUD
    // -------------------------------------------------------------------------

    pub fn create_trigger(&mut self, trig_meta: TriggerMeta) -> CasResult<TriggerMeta> {
        let db = self.current_db.clone();
        self.create_trigger_in_db(&db, trig_meta)
    }

    pub fn create_trigger_in_db(
        &mut self,
        db: &str,
        mut trig_meta: TriggerMeta,
    ) -> CasResult<TriggerMeta> {
        let (db_canon, schema_canon, _) = self.resolve_db_and_schema(db, &trig_meta.schema)?;
        if self.object_name_taken(&db_canon, &schema_canon, &trig_meta.name) {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    trig_meta.name
                ),
            });
        }
        // Target must exist as either a table or view
        if !self.table_exists_in_db(&db_canon, &trig_meta.table_schema, &trig_meta.table_name)
            && self
                .get_view_in_db(&db_canon, &trig_meta.table_schema, &trig_meta.table_name)
                .is_none()
        {
            return Err(CasError::Sql {
                number: 8197,
                message: format!(
                    "The object '{}.{}' does not exist or is invalid for this operation.",
                    trig_meta.table_schema, trig_meta.table_name
                ),
            });
        }
        let now = now_epoch_ms();
        trig_meta.object_id = self.alloc_object_id();
        trig_meta.database = db_canon.clone();
        trig_meta.schema = schema_canon.clone();
        trig_meta.created_at_ms = now;
        trig_meta.modified_at_ms = now;
        self.triggers.insert(
            Self::obj_key(&db_canon, &schema_canon, &trig_meta.name),
            trig_meta.clone(),
        );
        self.persist()?;
        Ok(trig_meta)
    }

    pub fn set_trigger_disabled(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        is_disabled: bool,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        let tr = self
            .triggers
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("trigger '{}.{}'", schema, name)))?;
        tr.is_disabled = is_disabled;
        tr.modified_at_ms = now_epoch_ms();
        self.persist()
    }

    pub fn drop_trigger(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_trigger_in_db(&db, schema, name)
    }

    pub fn drop_trigger_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        self.triggers
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("trigger '{}.{}'", schema, name)))?;
        self.persist()
    }

    pub fn get_trigger(&self, schema: &str, name: &str) -> Option<&TriggerMeta> {
        self.get_trigger_in_db(&self.current_db, schema, name)
    }

    pub fn get_trigger_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&TriggerMeta> {
        self.triggers.get(&Self::obj_key(db, schema, name))
    }

    pub fn list_triggers(&self, schema: Option<&str>) -> Vec<TriggerMeta> {
        self.list_triggers_in_db(&self.current_db, schema)
    }

    pub fn list_triggers_in_db(&self, db: &str, schema: Option<&str>) -> Vec<TriggerMeta> {
        let mut out: Vec<TriggerMeta> = self
            .triggers
            .values()
            .filter(|t| {
                t.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|s| t.schema.eq_ignore_ascii_case(s))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|t| t.object_id);
        out
    }

    pub fn list_triggers_for_table(
        &self,
        db: &str,
        table_schema: &str,
        table_name: &str,
    ) -> Vec<TriggerMeta> {
        let mut out: Vec<TriggerMeta> = self
            .triggers
            .values()
            .filter(|t| {
                t.database.eq_ignore_ascii_case(db)
                    && t.table_schema.eq_ignore_ascii_case(table_schema)
                    && t.table_name.eq_ignore_ascii_case(table_name)
            })
            .cloned()
            .collect();
        out.sort_by_key(|t| t.object_id);
        out
    }

    // -------------------------------------------------------------------------
    // Sequences CRUD & NEXT VALUE FOR
    // -------------------------------------------------------------------------

    pub fn create_sequence(&mut self, seq: SequenceMeta) -> CasResult<SequenceMeta> {
        let db = self.current_db.clone();
        self.create_sequence_in_db(&db, seq)
    }

    pub fn create_sequence_in_db(
        &mut self,
        db: &str,
        mut seq: SequenceMeta,
    ) -> CasResult<SequenceMeta> {
        let (db_canon, schema_canon, _) = self.resolve_db_and_schema(db, &seq.schema)?;
        if self.object_name_taken(&db_canon, &schema_canon, &seq.name) {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    seq.name
                ),
            });
        }
        if seq.increment == 0 {
            return Err(CasError::Sql {
                number: 11703,
                message: "The increment value for a sequence object cannot be zero.".into(),
            });
        }
        if seq.min_value > seq.max_value {
            return Err(CasError::Sql {
                number: 11704,
                message: "The minimum value for a sequence object must be less than or equal to the maximum value.".into(),
            });
        }
        if seq.start_value < seq.min_value || seq.start_value > seq.max_value {
            return Err(CasError::Sql {
                number: 11705,
                message: "The start value for a sequence object must be between the minimum and maximum values.".into(),
            });
        }
        let now = now_epoch_ms();
        seq.object_id = self.alloc_object_id();
        seq.database = db_canon.clone();
        seq.schema = schema_canon.clone();
        seq.current_value = seq.start_value;
        seq.has_generated = false;
        seq.created_at_ms = now;
        seq.modified_at_ms = now;
        self.sequences
            .insert(Self::obj_key(&db_canon, &schema_canon, &seq.name), seq.clone());
        self.persist()?;
        Ok(seq)
    }

    pub fn drop_sequence(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_sequence_in_db(&db, schema, name)
    }

    pub fn drop_sequence_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        self.sequences
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("sequence '{}.{}'", schema, name)))?;
        self.persist()
    }

    pub fn get_sequence(&self, schema: &str, name: &str) -> Option<&SequenceMeta> {
        self.get_sequence_in_db(&self.current_db, schema, name)
    }

    pub fn get_sequence_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&SequenceMeta> {
        self.sequences.get(&Self::obj_key(db, schema, name))
    }

    /// CAT2: `ALTER SEQUENCE`. `restart`: None = keep, Some(None) = restart at the START value, Some(Some(n)) = RESTART WITH n.
    #[allow(clippy::too_many_arguments)]
    pub fn alter_sequence_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        restart: Option<Option<i64>>,
        increment_by: Option<i64>,
        min_value: Option<i64>,
        max_value: Option<i64>,
        cycle: Option<bool>,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        let seq = self.sequences.get_mut(&key).ok_or_else(|| CasError::Sql {
            number: 15151,
            message: format!(
                "Cannot alter the sequence '{}', because it does not exist or you do not have permission.",
                name
            ),
        })?;
        let mut n = seq.clone();
        if let Some(v) = increment_by {
            if v == 0 {
                return Err(CasError::Sql {
                    number: 11703,
                    message: "The increment value for a sequence object cannot be zero.".into(),
                });
            }
            n.increment = v;
        }
        if let Some(v) = min_value {
            n.min_value = v;
        }
        if let Some(v) = max_value {
            n.max_value = v;
        }
        if let Some(c) = cycle {
            n.is_cycling = c;
        }
        if n.min_value > n.max_value {
            return Err(CasError::Sql {
                number: 11704,
                message: "The minimum value for a sequence object must be less than or equal to the maximum value.".into(),
            });
        }
        if let Some(r) = restart {
            let v = r.unwrap_or(n.start_value);
            if v < n.min_value || v > n.max_value {
                return Err(CasError::Sql {
                    number: 11705,
                    message: "The start value for a sequence object must be between the minimum and maximum values.".into(),
                });
            }
            n.current_value = v;
            n.has_generated = false;
        }
        n.modified_at_ms = now_epoch_ms();
        *seq = n;
        self.persist()
    }

    // CAT2: user-defined types (alias / table type)
    pub fn create_user_type_in_db(&mut self, db: &str, mut ut: UserTypeMeta) -> CasResult<UserTypeMeta> {
        let (db_canon, schema_canon, db_collation) = self.resolve_db_and_schema(db, &ut.schema)?;
        for col in &mut ut.columns {
            col.normalize_type_metadata(&db_collation);
        }
        let key = Self::obj_key(&db_canon, &schema_canon, &ut.name);
        let builtin = SqlType::from_name(&ut.name).is_some()
            || matches!(ut.name.to_ascii_lowercase().as_str(), "text" | "ntext" | "image" | "geography" | "geometry" | "hierarchyid");
        if self.user_types.contains_key(&key) || builtin {
            return Err(CasError::Sql {
                number: 2714,
                message: format!("There is already an object named '{}' in the database.", ut.name),
            });
        }
        ut.object_id = self.alloc_object_id();
        ut.table_object_id = if ut.is_table_type { self.alloc_object_id() } else { 0 };
        ut.database = db_canon.clone();
        ut.schema = schema_canon;
        ut.created_at_ms = now_epoch_ms();
        self.user_types.insert(key, ut.clone());
        self.persist()?;
        Ok(ut)
    }

    pub fn drop_user_type_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        let ut = self.user_types.get(&key).ok_or_else(|| CasError::Sql {
            number: 3701,
            message: format!("Cannot drop type '{}', because it does not exist or you do not have permission.", name),
        })?;
        let uname = ut.name.clone();
        let used = self.tables.values().any(|t| {
            t.database.eq_ignore_ascii_case(db)
                && t.columns.iter().any(|c| c.user_type.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(&uname)))
        });
        if used {
            return Err(CasError::Sql {
                number: 3732,
                message: format!("Cannot drop type '{}' because it is currently in use.", name),
            });
        }
        self.user_types.remove(&key);
        self.persist()
    }

    pub fn get_user_type_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&UserTypeMeta> {
        self.user_types.get(&Self::obj_key(db, schema, name))
    }

    /// Resolves `[schema.]name` (schema defaults to dbo) against user types of `db`.
    pub fn find_user_type(&self, db: &str, schema: Option<&str>, name: &str) -> Option<&UserTypeMeta> {
        self.get_user_type_in_db(db, schema.unwrap_or("dbo"), name)
    }

    pub fn list_user_types_in_db(&self, db: &str) -> Vec<UserTypeMeta> {
        let mut out: Vec<UserTypeMeta> = self
            .user_types
            .values()
            .filter(|t| t.database.eq_ignore_ascii_case(db))
            .cloned()
            .collect();
        out.sort_by_key(|t| t.object_id);
        out
    }

    pub fn list_sequences(&self, schema: Option<&str>) -> Vec<SequenceMeta> {
        self.list_sequences_in_db(&self.current_db, schema)
    }

    pub fn list_sequences_in_db(&self, db: &str, schema: Option<&str>) -> Vec<SequenceMeta> {
        let mut out: Vec<SequenceMeta> = self
            .sequences
            .values()
            .filter(|s| {
                s.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|sc| s.schema.eq_ignore_ascii_case(sc))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|s| s.object_id);
        out
    }

    pub fn next_sequence_value(&mut self, schema: &str, name: &str) -> CasResult<i64> {
        let db = self.current_db.clone();
        self.next_sequence_value_in_db(&db, schema, name)
    }

    pub fn next_sequence_value_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
    ) -> CasResult<i64> {
        cassql_core::det::ensure_writable()?;
        let key = Self::obj_key(db, schema, name);
        let seq = self
            .sequences
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("sequence '{}.{}'", schema, name)))?;
        let val = if !seq.has_generated {
            // CAT2: current_value is the next value to hand out (start_value, or the ALTER SEQUENCE ... RESTART value)
            seq.has_generated = true;
            seq.current_value
        } else {
            let candidate = seq.current_value.checked_add(seq.increment);
            if seq.increment > 0 {
                match candidate {
                    Some(v) if v <= seq.max_value => {
                        seq.current_value = v;
                        v
                    }
                    _ => {
                        if seq.is_cycling {
                            seq.current_value = seq.min_value;
                            seq.min_value
                        } else {
                            return Err(CasError::Sql {
                                number: 11728,
                                message: format!(
                                    "The sequence object '{}.{}' has reached its minimum or maximum value. Restart the sequence object to allow new values to be generated.",
                                    seq.schema, seq.name
                                ),
                            });
                        }
                    }
                }
            } else {
                match candidate {
                    Some(v) if v >= seq.min_value => {
                        seq.current_value = v;
                        v
                    }
                    _ => {
                        if seq.is_cycling {
                            seq.current_value = seq.max_value;
                            seq.max_value
                        } else {
                            return Err(CasError::Sql {
                                number: 11728,
                                message: format!(
                                    "The sequence object '{}.{}' has reached its minimum or maximum value. Restart the sequence object to allow new values to be generated.",
                                    seq.schema, seq.name
                                ),
                            });
                        }
                    }
                }
            }
        };
        seq.modified_at_ms = now_epoch_ms();
        self.persist()?;
        Ok(val)
    }

    pub fn restart_sequence(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        restart_with: Option<i64>,
    ) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        let seq = self
            .sequences
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("sequence '{}.{}'", schema, name)))?;
        if let Some(val) = restart_with {
            if val < seq.min_value || val > seq.max_value {
                return Err(CasError::Sql {
                    number: 11705,
                    message: "Restart value must be between min_value and max_value.".into(),
                });
            }
            seq.start_value = val;
        }
        seq.current_value = seq.start_value;
        seq.has_generated = false;
        seq.modified_at_ms = now_epoch_ms();
        self.persist()
    }

    // -------------------------------------------------------------------------
    // Synonyms CRUD
    // -------------------------------------------------------------------------

    pub fn create_synonym(
        &mut self,
        schema: &str,
        name: &str,
        target_name: &str,
    ) -> CasResult<SynonymMeta> {
        let db = self.current_db.clone();
        self.create_synonym_in_db(&db, schema, name, target_name)
    }

    pub fn create_synonym_in_db(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        target_name: &str,
    ) -> CasResult<SynonymMeta> {
        let (db_canon, schema_canon, _) = self.resolve_db_and_schema(db, schema)?;
        if self.object_name_taken(&db_canon, &schema_canon, name) {
            return Err(CasError::Sql {
                number: 2714,
                message: format!(
                    "There is already an object named '{}' in the database.",
                    name
                ),
            });
        }
        let now = now_epoch_ms();
        let meta = SynonymMeta {
            object_id: self.alloc_object_id(),
            database: db_canon.clone(),
            schema: schema_canon.clone(),
            name: name.to_string(),
            target_name: target_name.to_string(),
            created_at_ms: now,
            modified_at_ms: now,
        };
        self.synonyms
            .insert(Self::obj_key(&db_canon, &schema_canon, name), meta.clone());
        self.persist()?;
        Ok(meta)
    }

    pub fn drop_synonym(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_synonym_in_db(&db, schema, name)
    }

    pub fn drop_synonym_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        self.synonyms
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("synonym '{}.{}'", schema, name)))?;
        self.persist()
    }

    pub fn get_synonym(&self, schema: &str, name: &str) -> Option<&SynonymMeta> {
        self.get_synonym_in_db(&self.current_db, schema, name)
    }

    pub fn get_synonym_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&SynonymMeta> {
        self.synonyms.get(&Self::obj_key(db, schema, name))
    }

    pub fn list_synonyms(&self, schema: Option<&str>) -> Vec<SynonymMeta> {
        self.list_synonyms_in_db(&self.current_db, schema)
    }

    pub fn list_synonyms_in_db(&self, db: &str, schema: Option<&str>) -> Vec<SynonymMeta> {
        let mut out: Vec<SynonymMeta> = self
            .synonyms
            .values()
            .filter(|s| {
                s.database.eq_ignore_ascii_case(db)
                    && schema
                        .map(|sc| s.schema.eq_ignore_ascii_case(sc))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|s| s.object_id);
        out
    }

    // -------------------------------------------------------------------------
    // Object ID Lookup Helpers
    // -------------------------------------------------------------------------

    pub fn get_object_id(&self, db: &str, schema: &str, name: &str) -> Option<i32> {
        let k = Self::obj_key(db, schema, name);
        if let Some(t) = self.tables.get(&k) {
            return Some(t.object_id);
        }
        if let Some(v) = self.views.get(&k) {
            return Some(v.object_id);
        }
        if let Some(p) = self.procedures.get(&k) {
            return Some(p.object_id);
        }
        if let Some(f) = self.functions.get(&k) {
            return Some(f.object_id);
        }
        if let Some(t) = self.triggers.get(&k) {
            return Some(t.object_id);
        }
        if let Some(s) = self.sequences.get(&k) {
            return Some(s.object_id);
        }
        if let Some(s) = self.synonyms.get(&k) {
            return Some(s.object_id);
        }
        for tbl in self.tables.values() {
            if tbl.database.eq_ignore_ascii_case(db) && tbl.schema.eq_ignore_ascii_case(schema) {
                if let Some(c) = tbl
                    .constraints
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(name))
                {
                    return Some(c.object_id);
                }
            }
        }
        None
    }

    pub fn get_object_name(&self, db: &str, object_id: i32) -> Option<(String, String)> {
        for t in self.tables.values() {
            if t.database.eq_ignore_ascii_case(db) {
                if t.object_id == object_id {
                    return Some((t.schema.clone(), t.name.clone()));
                }
                if let Some(c) = t.constraints.iter().find(|c| c.object_id == object_id) {
                    return Some((c.schema.clone(), c.name.clone()));
                }
            }
        }
        for v in self.views.values() {
            if v.database.eq_ignore_ascii_case(db) && v.object_id == object_id {
                return Some((v.schema.clone(), v.name.clone()));
            }
        }
        for p in self.procedures.values() {
            if p.database.eq_ignore_ascii_case(db) && p.object_id == object_id {
                return Some((p.schema.clone(), p.name.clone()));
            }
        }
        for f in self.functions.values() {
            if f.database.eq_ignore_ascii_case(db) && f.object_id == object_id {
                return Some((f.schema.clone(), f.name.clone()));
            }
        }
        for tr in self.triggers.values() {
            if tr.database.eq_ignore_ascii_case(db) && tr.object_id == object_id {
                return Some((tr.schema.clone(), tr.name.clone()));
            }
        }
        for s in self.sequences.values() {
            if s.database.eq_ignore_ascii_case(db) && s.object_id == object_id {
                return Some((s.schema.clone(), s.name.clone()));
            }
        }
        for syn in self.synonyms.values() {
            if syn.database.eq_ignore_ascii_case(db) && syn.object_id == object_id {
                return Some((syn.schema.clone(), syn.name.clone()));
            }
        }
        None
    }

    // -------------------------------------------------------------------------
    // CAT: Extended properties (sys.extended_properties / sp_*extendedproperty)
    // -------------------------------------------------------------------------

    pub fn list_extended_properties(&self, db: &str) -> Vec<ExtendedPropertyMeta> {
        self.extended_properties
            .iter()
            .filter(|p| p.database.eq_ignore_ascii_case(db))
            .cloned()
            .collect()
    }

    /// Adds (error 15233 when it exists) a property. `class` 0 = database, 1 = object/column, 3 = schema.
    pub fn add_extended_property(&mut self, p: ExtendedPropertyMeta) -> CasResult<()> {
        if self.find_extended_property(&p).is_some() {
            return Err(CasError::Sql {
                number: 15233,
                message: format!(
                    "Property cannot be added. Property '{}' already exists for '{}'.",
                    p.name, p.name
                ),
            });
        }
        self.extended_properties.push(p);
        self.persist()
    }

    /// Updates the value (error 15217 when it does not exist).
    pub fn update_extended_property(&mut self, p: ExtendedPropertyMeta) -> CasResult<()> {
        let idx = self.find_extended_property(&p).ok_or_else(|| CasError::Sql {
            number: 15217,
            message: format!("Property cannot be updated or deleted. Property '{}' does not exist.", p.name),
        })?;
        self.extended_properties[idx].value = p.value;
        self.persist()
    }

    pub fn drop_extended_property(&mut self, p: &ExtendedPropertyMeta) -> CasResult<()> {
        let idx = self.find_extended_property(p).ok_or_else(|| CasError::Sql {
            number: 15217,
            message: format!("Property cannot be updated or deleted. Property '{}' does not exist.", p.name),
        })?;
        self.extended_properties.remove(idx);
        self.persist()
    }

    /// Resolves `@level0type/@level0name .. @level2type/@level2name` of `sp_*extendedproperty` to `(class, major_id, minor_id)`.
    /// ponytail: level2 só COLUMN tem minor_id real; INDEX/CONSTRAINT/TRIGGER/PARAMETER caem em minor 0 (class 1).
    pub fn resolve_extended_property_target(
        &self,
        db: &str,
        levels: [(Option<&str>, Option<&str>); 3],
    ) -> CasResult<(i32, i32, i32)> {
        let [(t0, n0), (t1, n1), (t2, n2)] = levels;
        let bad = |what: &str| CasError::Sql {
            number: 15135,
            message: format!("Object is invalid. Extended properties are not permitted on '{}', or the object does not exist.", what),
        };
        let Some(t0) = t0.filter(|t| !t.is_empty()) else { return Ok((0, 0, 0)) };
        if !t0.eq_ignore_ascii_case("SCHEMA") {
            return Err(bad(n0.unwrap_or(t0)));
        }
        let schema = n0.unwrap_or("dbo");
        let sch = self.get_schema(db, schema).ok_or_else(|| bad(schema))?;
        let Some(_t1) = t1.filter(|t| !t.is_empty()) else { return Ok((3, sch.schema_id, 0)) };
        let obj = n1.unwrap_or("");
        let oid = self.get_object_id(db, schema, obj).ok_or_else(|| bad(obj))?;
        let Some(t2) = t2.filter(|t| !t.is_empty()) else { return Ok((1, oid, 0)) };
        if t2.eq_ignore_ascii_case("COLUMN") {
            let col = n2.unwrap_or("");
            let cid = self
                .get_table_in_db(db, schema, obj)
                .and_then(|t| t.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col)))
                .map(|p| p as i32 + 1)
                .or_else(|| {
                    self.get_view_in_db(db, schema, obj)
                        .and_then(|v| v.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col)))
                        .map(|p| p as i32 + 1)
                })
                .ok_or_else(|| bad(col))?;
            return Ok((1, oid, cid));
        }
        Ok((1, oid, 0))
    }

    fn find_extended_property(&self, p: &ExtendedPropertyMeta) -> Option<usize> {
        self.extended_properties.iter().position(|e| {
            e.database.eq_ignore_ascii_case(&p.database)
                && e.class == p.class
                && e.major_id == p.major_id
                && e.minor_id == p.minor_id
                && e.name.eq_ignore_ascii_case(&p.name)
        })
    }

    // -------------------------------------------------------------------------
    // Export / Import Database Snapshot (for cassql-backup)
    // -------------------------------------------------------------------------

    pub fn export_database_snapshot(&self, db_name: &str) -> CasResult<DatabaseSnapshot> {
        let database = self
            .get_database(db_name)
            .ok_or_else(|| CasError::Sql {
                number: 911,
                message: format!("Database '{}' does not exist.", db_name),
            })?
            .clone();
        let db = &database.name;
        Ok(DatabaseSnapshot {
            schemas: self.list_schemas_in_db(db),
            tables: self.list_tables_in_db(db, None),
            views: self.list_views_in_db(db, None),
            procedures: self.list_procedures_in_db(db, None),
            functions: self.list_functions_in_db(db, None),
            triggers: self.list_triggers_in_db(db, None),
            sequences: self.list_sequences_in_db(db, None),
            synonyms: self.list_synonyms_in_db(db, None),
            database,
        })
    }

    pub fn import_database_snapshot(
        &mut self,
        snapshot: DatabaseSnapshot,
        target_db_name: Option<&str>,
        replace: bool,
    ) -> CasResult<()> {
        if snapshot.tables.iter().any(|table| table.partition_map.is_some()) {
            return Err(CasError::Invalid("A importação lógica local não aceita mapas de partição de outro catálogo".into()));
        }
        let target_name = target_db_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| snapshot.database.name.clone());
        let target_key = Self::db_key(&target_name);

        if let Some(existing) = self.databases.get(&target_key) {
            if !replace {
                return Err(CasError::Sql {
                    number: 3159,
                    message: format!(
                        "Database '{}' already exists. Specify WITH REPLACE to overwrite.",
                        existing.name
                    ),
                });
            }
            let existing_name = existing.name.clone();
            if self.tables.values().any(|table| table.database.eq_ignore_ascii_case(&existing_name) && table.partition_map.is_some()) {
                return Err(CasError::Invalid("A importação local não pode substituir um catálogo particionado".into()));
            }
            let existing_is_system = existing.is_system;
            // Remove existing tables & objects in target database
            let old_tables: Vec<(String, String)> = self
                .tables
                .iter()
                .filter(|(_, t)| t.database.eq_ignore_ascii_case(&existing_name))
                .map(|(k, t)| (k.clone(), t.storage_key.clone()))
                .collect();
            for (k, sk) in old_tables {
                self.tables.remove(&k);
                self.storage.drop_table(&sk)?;
            }
            self.views
                .retain(|_, v| !v.database.eq_ignore_ascii_case(&existing_name));
            self.procedures
                .retain(|_, p| !p.database.eq_ignore_ascii_case(&existing_name));
            self.functions
                .retain(|_, f| !f.database.eq_ignore_ascii_case(&existing_name));
            self.triggers
                .retain(|_, t| !t.database.eq_ignore_ascii_case(&existing_name));
            self.sequences
                .retain(|_, s| !s.database.eq_ignore_ascii_case(&existing_name));
            self.synonyms
                .retain(|_, s| !s.database.eq_ignore_ascii_case(&existing_name));

            let mut updated_db = snapshot.database.clone();
            updated_db.name = target_name.clone();
            updated_db.database_id = existing.database_id;
            updated_db.is_system = existing_is_system;
            updated_db.state = DatabaseState::Online;
            updated_db.schemas = snapshot
                .schemas
                .iter()
                .map(|s| {
                    let mut sc = s.clone();
                    sc.database = target_name.clone();
                    sc
                })
                .collect();
            updated_db.ensure_builtin_schemas();
            self.databases.insert(target_key, updated_db);
        } else {
            let db_id = self.next_database_id;
            self.next_database_id += 1;
            let mut new_db = snapshot.database.clone();
            new_db.database_id = db_id;
            new_db.name = target_name.clone();
            new_db.is_system = false;
            new_db.state = DatabaseState::Online;
            new_db.schemas = snapshot
                .schemas
                .iter()
                .map(|s| {
                    let mut sc = s.clone();
                    sc.database = target_name.clone();
                    sc
                })
                .collect();
            new_db.ensure_builtin_schemas();
            self.databases.insert(target_key, new_db);
        }

        // Import tables and ensure corresponding storage tables exist
        for mut tbl in snapshot.tables {
            tbl.database = target_name.clone();
            // Número novo: o `object_id` vem do backup e pode ser o de uma tabela que já existe.
            tbl.storage_key = self.free_storage_key(&target_name, &tbl.schema, &tbl.name).1;
            if tbl.object_id == 0 {
                tbl.object_id = self.alloc_object_id();
            } else if tbl.object_id >= self.next_object_id {
                self.next_object_id = tbl.object_id + 1;
            }
            for c in &mut tbl.constraints {
                c.database = target_name.clone();
                if c.object_id == 0 {
                    c.object_id = self.alloc_object_id();
                } else if c.object_id >= self.next_object_id {
                    self.next_object_id = c.object_id + 1;
                }
            }
            for idx in &mut tbl.indexes {
                idx.database = target_name.clone();
            }
            let cols_def: Vec<ColumnDef> = tbl
                .columns
                .iter()
                .map(|c| ColumnDef {
                    name: c.name.clone(),
                    type_name: c.type_name.clone(),
                    nullable: c.nullable,
                })
                .collect();
            self.storage.create_table(TableDef {
                name: tbl.storage_key.clone(),
                columns: cols_def,
                pages: vec![],
            })?;
            // Vazios: quem importa as linhas os preenche com `reconcile_indexes`.
            for index in tbl.indexes.iter().filter_map(|idx| tbl.storage_index(idx)) {
                self.storage.create_index(index)?;
            }
            let key = Self::obj_key(&target_name, &tbl.schema, &tbl.name);
            self.tables.insert(key, tbl);
        }

        for mut v in snapshot.views {
            v.database = target_name.clone();
            if v.object_id == 0 {
                v.object_id = self.alloc_object_id();
            } else if v.object_id >= self.next_object_id {
                self.next_object_id = v.object_id + 1;
            }
            let key = Self::obj_key(&target_name, &v.schema, &v.name);
            self.views.insert(key, v);
        }

        for mut p in snapshot.procedures {
            p.database = target_name.clone();
            if p.object_id == 0 {
                p.object_id = self.alloc_object_id();
            } else if p.object_id >= self.next_object_id {
                self.next_object_id = p.object_id + 1;
            }
            let key = Self::obj_key(&target_name, &p.schema, &p.name);
            self.procedures.insert(key, p);
        }

        for mut f in snapshot.functions {
            f.database = target_name.clone();
            if f.object_id == 0 {
                f.object_id = self.alloc_object_id();
            } else if f.object_id >= self.next_object_id {
                self.next_object_id = f.object_id + 1;
            }
            let key = Self::obj_key(&target_name, &f.schema, &f.name);
            self.functions.insert(key, f);
        }

        for mut t in snapshot.triggers {
            t.database = target_name.clone();
            if t.object_id == 0 {
                t.object_id = self.alloc_object_id();
            } else if t.object_id >= self.next_object_id {
                self.next_object_id = t.object_id + 1;
            }
            let key = Self::obj_key(&target_name, &t.schema, &t.name);
            self.triggers.insert(key, t);
        }

        for mut s in snapshot.sequences {
            s.database = target_name.clone();
            if s.object_id == 0 {
                s.object_id = self.alloc_object_id();
            } else if s.object_id >= self.next_object_id {
                self.next_object_id = s.object_id + 1;
            }
            let key = Self::obj_key(&target_name, &s.schema, &s.name);
            self.sequences.insert(key, s);
        }

        for mut syn in snapshot.synonyms {
            syn.database = target_name.clone();
            if syn.object_id == 0 {
                syn.object_id = self.alloc_object_id();
            } else if syn.object_id >= self.next_object_id {
                self.next_object_id = syn.object_id + 1;
            }
            let key = Self::obj_key(&target_name, &syn.schema, &syn.name);
            self.synonyms.insert(key, syn);
        }

        self.persist()
    }

    // RT2: snapshots granulares para DDL transacional (ROLLBACK de DROP/ALTER/CREATE ...).
    // ponytail: restaura so o objeto capturado (e os triggers da tabela); identity de tabela volta ao valor da captura.
    pub fn ddl_capture(&self, db: &str, schema: &str, name: &str) -> Vec<u8> {
        serde_json::to_vec(&self.ddl_snap(db, schema, name)).unwrap_or_default()
    }

    /// Para comando que não mexe em tabela existente (`CREATE TYPE t`, ou `CREATE VIEW t` recusado): a tabela de mesmo nome não
    /// está travada, e devolver a imagem dela desfaria o que outra sessão confirmasse.
    pub fn ddl_capture_beside_table(&self, db: &str, schema: &str, name: &str) -> Vec<u8> {
        let mut s = self.ddl_snap(db, schema, name);
        s.keep_table = s.table.take().is_some();
        s.table_triggers.clear();
        serde_json::to_vec(&s).unwrap_or_default()
    }

    fn ddl_snap(&self, db: &str, schema: &str, name: &str) -> DdlSnap {
        let key = Self::obj_key(db, schema, name);
        let table = self.tables.get(&key).cloned();
        let table_triggers: Vec<TriggerMeta> = match &table {
            Some(t) => self
                .triggers
                .values()
                .filter(|tr| Self::trigger_on(tr, t))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        DdlSnap {
            db: db.to_string(),
            view: self.views.get(&key).cloned(),
            procedure: self.procedures.get(&key).cloned(),
            function: self.functions.get(&key).cloned(),
            trigger: self.triggers.get(&key).cloned(),
            sequence: self.sequences.get(&key).cloned(),
            synonym: self.synonyms.get(&key).cloned(),
            user_type: self.user_types.get(&key).cloned(),
            key,
            table,
            table_triggers,
            schemas: None,
            keep_table: false,
        }
    }

    /// RT2: captura a lista de schemas do banco (CREATE/DROP SCHEMA).
    pub fn ddl_capture_schemas(&self, db: &str) -> Vec<u8> {
        let s = DdlSnap {
            db: db.to_string(),
            key: String::new(),
            table: None,
            view: None,
            procedure: None,
            function: None,
            trigger: None,
            sequence: None,
            synonym: None,
            user_type: None,
            table_triggers: Vec::new(),
            schemas: self.databases.get(&Self::db_key(db)).map(|d| d.schemas.clone()),
            keep_table: false,
        };
        serde_json::to_vec(&s).unwrap_or_default()
    }

    fn trigger_on(tr: &TriggerMeta, t: &TableMeta) -> bool {
        tr.database.eq_ignore_ascii_case(&t.database)
            && tr.table_schema.eq_ignore_ascii_case(&t.schema)
            && tr.table_name.eq_ignore_ascii_case(&t.name)
    }

    /// RT2: devolve o objeto ao estado capturado por `ddl_capture`. Se a tabela voltou sem storage,
    /// recria a tabela vazia no storage (`recreated`): quem chama reinsere as linhas e reconstroi os indices.
    pub fn ddl_restore(&mut self, snap: &[u8]) -> CasResult<DdlRestored> {
        let s: DdlSnap =
            serde_json::from_slice(snap).map_err(|e| CasError::Serde(e.to_string()))?;
        let mut out = DdlRestored::default();
        if let Some(sc) = s.schemas {
            if let Some(d) = self.databases.get_mut(&Self::db_key(&s.db)) {
                d.schemas = sc;
            }
            self.persist()?;
            return Ok(out);
        }
        let cur = self.tables.get(&s.key).filter(|_| !s.keep_table).cloned();
        if let Some(c) = &cur {
            self.triggers.retain(|_, tr| !Self::trigger_on(tr, c));
        }
        match s.table {
            Some(mut t) => {
                let sk = t.storage_key.clone();
                // A tabela pode estar com outro nome (sp_rename, ALTER SCHEMA), que sai do catálogo. O contador IDENTITY não
                // volta: outra sessão pode ter confirmado linhas com os valores já entregues.
                // Ou com as linhas regravadas em outra chave (ALTER TABLE), que também sai.
                let same = |n: &&TableMeta| {
                    n.storage_key == sk || (n.object_id == t.object_id && n.database.eq_ignore_ascii_case(&t.database))
                };
                if let Some(now) = self.tables.values().find(same).cloned() {
                    if now.storage_key != sk {
                        out.replaced = Some(now.storage_key.clone());
                    }
                    self.triggers.retain(|_, tr| !Self::trigger_on(tr, &now));
                    self.tables.remove(&Self::obj_key(&now.database, &now.schema, &now.name));
                    if let (Some(old), Some(new)) =
                        (t.columns.iter_mut().find(|c| c.is_identity), now.columns.iter().find(|c| c.is_identity))
                    {
                        let ahead = if old.identity_increment < 0 {
                            new.identity_current < old.identity_current
                        } else {
                            new.identity_current > old.identity_current
                        };
                        if new.identity_has_generated && (ahead || !old.identity_has_generated) {
                            old.identity_current = new.identity_current;
                            old.identity_has_generated = true;
                        }
                    }
                }
                if !self.storage.list_tables().iter().any(|n| n == &sk) {
                    let cols_def: Vec<ColumnDef> = t
                        .columns
                        .iter()
                        .map(|c| ColumnDef {
                            name: c.name.clone(),
                            type_name: c.type_name.clone(),
                            nullable: c.nullable,
                        })
                        .collect();
                    self.storage.restore_table(TableDef {
                        name: sk,
                        columns: cols_def,
                        pages: vec![],
                    })?;
                    out.recreated = true;
                }
                self.tables.insert(s.key.clone(), t.clone());
                out.table = Some(t);
            }
            None => {
                if let Some(c) = cur {
                    self.tables.remove(&s.key);
                    out.replaced = Some(c.storage_key);
                }
            }
        }
        for tr in s.table_triggers {
            let k = Self::obj_key(&tr.database, &tr.schema, &tr.name);
            self.triggers.insert(k, tr);
        }
        macro_rules! put {
            ($map:ident, $v:expr) => {
                match $v {
                    Some(x) => {
                        self.$map.insert(s.key.clone(), x);
                    }
                    None => {
                        self.$map.remove(&s.key);
                    }
                }
            };
        }
        put!(views, s.view);
        put!(procedures, s.procedure);
        put!(functions, s.function);
        put!(sequences, s.sequence);
        put!(synonyms, s.synonym);
        put!(user_types, s.user_type);
        match s.trigger {
            Some(x) => {
                self.triggers.insert(s.key.clone(), x);
            }
            None => {
                self.triggers.remove(&s.key);
            }
        }
        self.persist()?;
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // Atomic Persistence
    // -------------------------------------------------------------------------

    fn catalog_file(&self) -> CatalogFile {
        let mut tables = self.tables.clone();
        for table in tables.values_mut() {
            let Some(db) = self.databases.get(&Self::db_key(&table.database)) else { continue };
            let Some(col) = table.columns.iter_mut().find(|col| col.is_identity && col.identity_has_generated) else { continue };
            let id = (db.database_id, table.object_id);
            if let Some(&end) = self.identity_reserved.get(&id) {
                col.identity_current = if col.identity_increment < 0 { col.identity_current.min(end) } else { col.identity_current.max(end) };
            }
        }
        CatalogFile {
            catalog_version: CATALOG_VERSION,
            pending_storage_drops: self.pending_storage_drops.clone(),
            extended_properties: self.extended_properties.clone(),
            databases: self.databases.clone(),
            tables,
            views: self.views.clone(),
            procedures: self.procedures.clone(),
            functions: self.functions.clone(),
            triggers: self.triggers.clone(),
            sequences: self.sequences.clone(),
            synonyms: self.synonyms.clone(),
            user_types: self.user_types.clone(),
            next_database_id: self.next_database_id,
            next_object_id: self.next_object_id,
        }
    }

    fn stage_catalog(&self, catalog: &CatalogFile) -> CasResult<(PathBuf, PathBuf)> {
        let payload =
            serde_json::to_string_pretty(catalog).map_err(|e| CasError::Serde(e.to_string()))?;
        let final_path = self.data_dir.join("catalog_meta.json");
        let tmp_path = self.data_dir.join("catalog_meta.json.tmp");
        {
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
        }
        Ok((tmp_path, final_path))
    }

    fn persist(&mut self) -> CasResult<()> {
        if self.planning {
            return Ok(());
        }
        // Gravação proibida não fica pendente: só a que era permitida e falhou.
        cassql_core::det::ensure_writable()?;
        self.storage.ensure_writable()?;
        let saved = (|| {
            let (staged, target) = self.stage_catalog(&self.catalog_file())?;
            cassql_core::replace::replace_file(&staged, &target)?;
            Ok(())
        })();
        self.catalog_dirty = saved.is_err();
        saved
    }

    fn persist_identity(&mut self) -> CasResult<()> {
        cassql_core::det::ensure_writable()?;
        self.storage.ensure_writable()?;
        let (staged, target) = self.stage_catalog(&self.catalog_file())?;
        cassql_core::replace::replace_file_durable(&staged, &target)?;
        if let Err(error) = sync_restore_dir(&self.data_dir) {
            self.storage.require_recovery();
            return Err(error);
        }
        self.catalog_dirty = false;
        Ok(())
    }
}

fn identity_overflow() -> CasError {
    CasError::Sql { number: 8115, message: "Arithmetic overflow error converting IDENTITY to data type.".into() }
}

fn identity_range(col: &ColumnMeta) -> (i64, i64, i128) {
    let ty = col.type_name.split('(').next().and_then(SqlType::from_name);
    match ty {
        Some(SqlType::TinyInt) => (0, i64::from(u8::MAX), 10),
        Some(SqlType::SmallInt) => (i64::from(i16::MIN), i64::from(i16::MAX), 100),
        Some(SqlType::Int) => (i64::from(i32::MIN), i64::from(i32::MAX), 1000),
        Some(SqlType::Decimal { .. } | SqlType::Numeric { .. }) => {
            let (_, precision, scale) = parse_type_attributes(&col.type_name);
            let digits = precision.saturating_sub(scale);
            let block = match digits { 0..=3 => 10, 4..=5 => 100, 6..=10 => 1000, _ => 10000 };
            if digits >= 19 { (i64::MIN, i64::MAX, block) }
            else { let max = 10i64.pow(u32::from(digits)) - 1; (-max, max, block) }
        }
        _ => (i64::MIN, i64::MAX, 10000),
    }
}

/// Helper re-export to resolve a SQL Server type name to `SqlType`.
pub fn sqltype_from_name(n: &str) -> Option<SqlType> {
    SqlType::from_name(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_types::SqlValue;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "cassql_catalog_test_{}_{}_{}",
            std::process::id(),
            label,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(windows)]
    #[test]
    fn catalogo_pendente_sobrevive_ao_planejamento_e_grava_depois() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_dir("pendente");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();
        catalog.create_table("dbo", "t", vec![ColumnMeta::new("id", "int", false, false)]).unwrap();
        let table = catalog.get_table("dbo", "t").unwrap().clone();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1)
            .open(dir.join("catalog_meta.json")).unwrap();
        assert!(catalog.create_database("pendente").is_err());
        assert!(catalog.database_exists("pendente") && catalog.catalog_dirty);
        catalog.plan_table_change(&table, |cat| {
            cat.alter_table_add_column("dbo", "t", ColumnMeta::new("ensaio", "int", true, false))
        }).unwrap();
        assert!(catalog.catalog_dirty);
        assert_eq!(catalog.get_table("dbo", "t").unwrap().columns.len(), 1);
        drop(held);
        catalog.flush_pending().unwrap();
        drop(catalog);
        let reopened = CatalogManager::open(dir.clone()).unwrap();
        assert!(reopened.database_exists("pendente"));
        assert_eq!(reopened.get_table("dbo", "t").unwrap().columns.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mapa_de_particao_int_valida_limites_versao_e_reabertura() {
        let dir = temp_dir("partition_map");
        let mut catalog = CatalogManager::open(dir.clone()).unwrap();
        catalog.create_table("dbo", "Pedidos", vec![ColumnMeta::new("Id", "int", false, true)]).unwrap();
        let table = catalog.get_table("dbo", "Pedidos").unwrap();
        let object_id = table.object_id;
        assert!(table.partition_map.is_none());

        let map = TablePartitionMap { version: 1, key_column: "id".into(), ranges: vec![
            PartitionRange { start: i32::MIN.into(), end: 0, group_id: 1 },
            PartitionRange { start: 0, end: i64::from(i32::MAX) + 1, group_id: 2 },
        ] };
        let mut invalid = map.clone();
        invalid.ranges[0].end = -1;
        assert!(catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, invalid.clone()).is_err());
        invalid.ranges[0].end = 1;
        assert!(catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, invalid).is_err());
        assert!(catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id + 1, map.clone()).is_err());
        catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, map.clone()).unwrap();
        catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, map.clone()).unwrap();

        let mut conflict = map.clone();
        conflict.ranges[0].group_id = 3;
        assert!(catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, conflict.clone()).is_err());
        assert!(catalog.alter_table_drop_column("dbo", "Pedidos", "Id").is_err());
        assert!(catalog.drop_table("dbo", "Pedidos").is_err());
        catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, TablePartitionMap {
            version: 2,
            ..map
        }).unwrap();

        // Uma falha antes da troca do arquivo mantém a versão visível intacta.
        std::fs::create_dir(dir.join("catalog_meta.json.tmp")).unwrap();
        conflict.version = 3;
        assert!(catalog.set_partition_map_in_db("master", "dbo", "Pedidos", object_id, conflict).is_err());
        drop(catalog);

        let catalog = CatalogManager::open(dir).unwrap();
        let map = catalog.get_table("dbo", "Pedidos").unwrap().partition_map.as_ref().unwrap();
        assert_eq!(map.key_column, "Id");
        assert_eq!(map.group_for_key(2, i32::MIN), Some(1));
        assert_eq!(map.group_for_key(2, -1), Some(1));
        assert_eq!(map.group_for_key(2, 0), Some(2));
        assert_eq!(map.group_for_key(2, i32::MAX), Some(2));
        assert_eq!(map.group_for_key(1, 0), None);
        assert_eq!(map.group_for_key(3, 0), None);
    }

    #[test]
    fn test_system_databases_bootstrap_and_user_db_crud() {
        let dir = temp_dir("sysdb");
        let mut cat = CatalogManager::open(dir.clone()).expect("open catalog");

        let dbs = cat.list_databases();
        assert_eq!(dbs.len(), 4);
        assert_eq!(dbs[0].name, "master");
        assert_eq!(dbs[0].database_id, 1);
        assert_eq!(dbs[0].compatibility_level, 170);
        assert_eq!(dbs[0].collation_name, DEFAULT_COLLATION);
        assert_eq!(dbs[0].state, DatabaseState::Online);
        assert!(dbs[0].is_system);

        assert_eq!(dbs[1].name, "tempdb");
        assert_eq!(dbs[1].database_id, 2);
        assert_eq!(dbs[2].name, "model");
        assert_eq!(dbs[2].database_id, 3);
        assert_eq!(dbs[2].recovery_model, RecoveryModel::Full);
        assert_eq!(dbs[3].name, "msdb");
        assert_eq!(dbs[3].database_id, 4);

        // Case-insensitive lookup
        assert!(cat.database_exists("MASTER"));
        assert!(cat.get_database("MsDb").is_some());

        // Cannot drop system databases
        assert!(cat.drop_database("master").is_err());
        assert!(cat.drop_database("TEMPDB").is_err());

        // Create user database
        let sales = cat
            .create_database_with_options("SalesDB", None, Some(RecoveryModel::Full), None)
            .expect("create SalesDB");
        assert_eq!(sales.database_id, 5);
        assert_eq!(sales.compatibility_level, 170);
        assert!(!sales.is_system);
        assert!(cat.database_exists("salesdb"));

        // Duplicate database (case-insensitive) fails
        assert!(cat.create_database("SALESDB").is_err());

        // Alter database properties
        cat.alter_database_recovery_model("salesdb", RecoveryModel::Simple)
            .unwrap();
        cat.alter_database_compatibility_level("salesdb", 150)
            .unwrap();
        cat.alter_database_state("salesdb", DatabaseState::Offline)
            .unwrap();
        let sales_after = cat.get_database("SalesDB").unwrap();
        assert_eq!(sales_after.recovery_model, RecoveryModel::Simple);
        assert_eq!(sales_after.compatibility_level, 150);
        assert_eq!(sales_after.state, DatabaseState::Offline);

        // Drop user database
        cat.drop_database("SALESDB").unwrap();
        assert!(!cat.database_exists("SalesDB"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Catálogo gravado pela v0.1.1: sem `catalog_version`, todos os bancos em 160 (tira o campo do JSON atual).
    fn catalogo_da_v011(dir: &std::path::Path) {
        {
            let mut cat = CatalogManager::open(dir.to_path_buf()).unwrap();
            cat.create_database("AppDB").unwrap();
            for db in ["master", "tempdb", "model", "msdb", "AppDB"] {
                cat.alter_database_compatibility_level(db, 160).unwrap();
            }
        }
        let p = dir.join("catalog_meta.json");
        let mut j: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(j.as_object_mut().unwrap().remove("catalog_version").is_some());
        std::fs::write(&p, serde_json::to_string_pretty(&j).unwrap()).unwrap();
    }

    #[test]
    fn test_upgrade_2022_para_2025_sobe_so_tempdb_model_msdb() {
        // Learn: tempdb, model e msdb vão para o nível padrão; master e bancos de usuário mantêm o seu.
        let dir = temp_dir("upgrade2025");
        catalogo_da_v011(&dir);
        let antes = std::fs::read(dir.join("catalog_meta.json")).unwrap();
        {
            let cat = CatalogManager::open(dir.clone()).unwrap();
            let nivel = |n: &str| cat.get_database(n).unwrap().compatibility_level;
            assert_eq!(
                [nivel("tempdb"), nivel("model"), nivel("msdb"), nivel("master"), nivel("AppDB")],
                [170, 170, 170, 160, 160]
            );
            // Abrir NÃO regrava o arquivo (checkdb offline, restore e outro processo só leem).
            assert_eq!(std::fs::read(dir.join("catalog_meta.json")).unwrap(), antes);
        }
        // Primeira gravação normal: a migração e `catalog_version` vão juntos para o disco.
        {
            let mut cat = CatalogManager::open(dir.clone()).unwrap();
            cat.create_database("Outro").unwrap();
        }
        let cf: CatalogFile = serde_json::from_str(&std::fs::read_to_string(dir.join("catalog_meta.json")).unwrap()).unwrap();
        assert_eq!(cf.catalog_version, CATALOG_VERSION);
        let n = |d: &str| cf.databases.values().find(|x| x.name == d).unwrap().compatibility_level;
        assert_eq!([n("msdb"), n("master"), n("AppDB")], [170, 160, 160]);

        // Banco gravado sem o campo (catálogo antigo) assume 160, não 170.
        let antigo: DatabaseMeta = serde_json::from_str(r#"{"database_id":7,"name":"Velho"}"#).unwrap();
        assert_eq!(antigo.compatibility_level, 160);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Neo P2: o SQL Server 2025 só aceita 100, 110, ..., 170; o resto é erro 15048 e o nível não muda.
    #[test]
    fn test_alter_compatibility_level_valida_a_faixa() {
        let dir = temp_dir("compat_faixa");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_database("AppDB").unwrap();
        for ok in [100u8, 110, 120, 130, 140, 150, 160, 170] {
            cat.alter_database_compatibility_level("AppDB", ok.into()).unwrap();
            assert_eq!(cat.get_database("AppDB").unwrap().compatibility_level, ok);
        }
        for ruim in [0i64, 80, 90, 99, 101, 165, 171, 175, 180, 255, 256, 1000, -170, i64::MIN, i64::MAX] {
            let e = cat.alter_database_compatibility_level("AppDB", ruim).unwrap_err();
            assert!(matches!(&e, CasError::Sql { number: 15048, .. }), "{ruim}: {e:?}");
            assert_eq!(cat.get_database("AppDB").unwrap().compatibility_level, 170, "{ruim} não pode alterar o nível");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Neo P1-1: a migração é única; o nível que o usuário escolhe com ALTER DATABASE sobrevive a reabrir.
    #[test]
    fn test_nivel_escolhido_pelo_usuario_sobrevive_a_reabrir() {
        let dir = temp_dir("nivel_estavel");
        {
            let mut cat = CatalogManager::open(dir.clone()).unwrap();
            cat.alter_database_compatibility_level("model", 150).unwrap();
            cat.alter_database_compatibility_level("msdb", 160).unwrap();
            cat.alter_database_compatibility_level("tempdb", 140).unwrap();
        }
        for _ in 0..2 {
            let cat = CatalogManager::open(dir.clone()).unwrap();
            let nivel = |n: &str| cat.get_database(n).unwrap().compatibility_level;
            assert_eq!([nivel("model"), nivel("msdb"), nivel("tempdb")], [150, 160, 140]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_multi_schema_case_insensitive_resolution() {
        let dir = temp_dir("schemas");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();

        let schemas = cat.list_schemas();
        let names: Vec<String> = schemas.iter().map(|s| s.name.clone()).collect();
        assert!(names.contains(&"dbo".to_string()));
        assert!(names.contains(&"sys".to_string()));
        assert!(names.contains(&"INFORMATION_SCHEMA".to_string()));

        // Create custom schema
        let hr = cat.create_schema("HumanResources").unwrap();
        assert_eq!(hr.schema_id, 5);
        assert!(cat.schema_exists("master", "humanresources"));
        assert!(cat.create_schema("HUMANRESOURCES").is_err());

        // Cannot drop built-in schemas
        assert!(cat.drop_schema("dbo").is_err());
        assert!(cat.drop_schema("SYS").is_err());
        assert!(cat.drop_schema("information_schema").is_err());

        // Create table in custom schema -> prevents dropping schema
        cat.create_table(
            "humanresources",
            "Employee",
            vec![ColumnMeta::new("Id", "int", false, true)],
        )
        .unwrap();
        assert!(cat.table_exists("HUMANRESOURCES", "employee"));
        assert!(cat.drop_schema("HumanResources").is_err());

        // Drop table -> now schema can be dropped
        cat.drop_table("HUMANRESOURCES", "EMPLOYEE").unwrap();
        cat.drop_schema("humanresources").unwrap();
        assert!(!cat.schema_exists("master", "HumanResources"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_table_alter_columns_constraints_indexes_and_identity() {
        let dir = temp_dir("tables_ident");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();

        let cols = vec![
            ColumnMeta::new("UserId", "int", false, true).with_identity(100, 5),
            ColumnMeta::new("Email", "nvarchar(255)", false, false),
            ColumnMeta::new("IsActive", "bit", false, false).with_default("1"),
            ColumnMeta::new("Salary", "decimal(18, 2)", true, false),
            ColumnMeta::new("FullLabel", "nvarchar(300)", true, false)
                .with_computed("Email + '_active'", true),
        ];
        cat.create_table("dbo", "Users", cols).unwrap();

        let tbl = cat.get_table("DBO", "users").unwrap();
        assert!(tbl.object_id >= FIRST_USER_OBJECT_ID);
        assert_eq!(tbl.columns.len(), 5);
        assert_eq!(tbl.columns[1].max_length, 510); // nvarchar(255) => 510 bytes
        assert_eq!(tbl.columns[3].precision, 18);
        assert_eq!(tbl.columns[3].scale, 2);
        assert!(tbl.columns[4].is_persisted);
        // Auto-registered PK + Default constraints
        assert!(tbl
            .constraints
            .iter()
            .any(|c| matches!(c.kind, ConstraintKind::PrimaryKey { .. })));
        assert!(tbl
            .constraints
            .iter()
            .any(|c| matches!(c.kind, ConstraintKind::Default { .. })));

        // IDENTITY generation
        assert_eq!(cat.next_identity("dbo", "Users").unwrap(), 100);
        assert_eq!(cat.next_identity("DBO", "users").unwrap(), 105);
        assert_eq!(cat.next_identity("dbo", "Users").unwrap(), 110);
        cat.reseed_identity("master", "dbo", "Users", 500).unwrap();
        assert_eq!(cat.next_identity("dbo", "Users").unwrap(), 505);

        // ALTER TABLE ADD / ALTER / DROP COLUMN
        cat.alter_table_add_column(
            "dbo",
            "Users",
            ColumnMeta::new("Bio", "varchar(max)", true, false),
        )
        .unwrap();
        assert_eq!(cat.get_table("dbo", "Users").unwrap().columns.len(), 6);
        assert_eq!(cat.get_table("dbo", "Users").unwrap().columns[5].max_length, -1);

        cat.alter_table_alter_column(
            "dbo",
            "Users",
            ColumnMeta::new("Bio", "nvarchar(500)", false, false),
        )
        .unwrap();
        assert_eq!(
            cat.get_table("dbo", "Users").unwrap().columns[5].type_name,
            "nvarchar(500)"
        );
        assert!(!cat.get_table("dbo", "Users").unwrap().columns[5].nullable);

        cat.alter_table_drop_column("dbo", "Users", "BIO").unwrap();
        assert_eq!(cat.get_table("dbo", "Users").unwrap().columns.len(), 5);

        // Unique & Check constraints
        cat.add_constraint(
            "dbo",
            "Users",
            ConstraintMeta::unique(
                "UQ_Users_Email",
                "dbo",
                "Users",
                vec!["Email".into()],
                false,
            ),
        )
        .unwrap();
        cat.add_constraint(
            "dbo",
            "Users",
            ConstraintMeta::check("CK_Users_Salary", "dbo", "Users", "Salary >= 0"),
        )
        .unwrap();

        // Create Orders table with ForeignKey referencing Users
        cat.create_table(
            "dbo",
            "Orders",
            vec![
                ColumnMeta::new("OrderId", "bigint", false, true),
                ColumnMeta::new("UserId", "int", false, false),
                ColumnMeta::new("Total", "money", false, false),
            ],
        )
        .unwrap();
        cat.add_constraint(
            "dbo",
            "Orders",
            ConstraintMeta::foreign_key(
                "FK_Orders_Users",
                "dbo",
                "Orders",
                vec!["UserId".into()],
                "dbo",
                "Users",
                vec!["UserId".into()],
                ReferentialAction::Cascade,
                ReferentialAction::NoAction,
            ),
        )
        .unwrap();

        // Nonclustered filtered index with INCLUDE columns
        let idx = cat
            .create_index(IndexCatalogMeta {
                index_id: 0,
                database: "master".into(),
                name: "IX_Orders_UserId_Total".into(),
                schema: "dbo".into(),
                table: "Orders".into(),
                is_unique: false,
                is_clustered: false,
                is_primary_key: false,
                is_unique_constraint: false,
                columns: vec![
                    IndexColumnMeta {
                        name: "UserId".into(),
                        is_descending: false,
                    },
                    IndexColumnMeta {
                        name: "OrderId".into(),
                        is_descending: true,
                    },
                ],
                include_columns: vec!["Total".into()],
                filter_expr: Some("Total > 0".into()),
                is_disabled: false,
            })
            .unwrap();
        assert!(idx.index_id >= 2);
        assert!(cat.get_index("master", "dbo", "Orders", "ix_orders_userid_total").is_some());

        // Cannot create a second clustered index on Orders (PK is already clustered)
        assert!(cat
            .create_index(IndexCatalogMeta {
                index_id: 0,
                database: "master".into(),
                name: "CIX_Orders_Duplicate".into(),
                schema: "dbo".into(),
                table: "Orders".into(),
                is_unique: false,
                is_clustered: true,
                is_primary_key: false,
                is_unique_constraint: false,
                columns: vec![IndexColumnMeta {
                    name: "UserId".into(),
                    is_descending: false,
                }],
                include_columns: vec![],
                filter_expr: None,
                is_disabled: false,
            })
            .is_err());

        cat.drop_index("dbo", "Orders", "IX_Orders_UserId_Total")
            .unwrap();
        cat.drop_constraint("dbo", "Users", "CK_Users_Salary")
            .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_views_procs_funcs_triggers_sequences_synonyms_and_restart_persistence() {
        let dir = temp_dir("all_objects_persist");
        {
            let mut cat = CatalogManager::open(dir.clone()).unwrap();
            cat.create_database("AppDB").unwrap();
            cat.set_current_database("AppDB").unwrap();
            cat.create_schema("sales").unwrap();

            cat.create_table(
                "sales",
                "Invoices",
                vec![
                    ColumnMeta::new("InvoiceId", "int", false, true).with_identity(1, 1),
                    ColumnMeta::new("Amount", "decimal(12,2)", false, false),
                ],
            )
            .unwrap();
            assert_eq!(cat.next_identity("sales", "Invoices").unwrap(), 1);
            assert_eq!(cat.next_identity("sales", "Invoices").unwrap(), 2);

            cat.create_view_in_db(
                "AppDB",
                "sales",
                "v_LargeInvoices",
                "CREATE VIEW sales.v_LargeInvoices AS SELECT InvoiceId, Amount FROM sales.Invoices WHERE Amount > 1000",
                vec![
                    ColumnMeta::new("InvoiceId", "int", false, false),
                    ColumnMeta::new("Amount", "decimal(12,2)", false, false),
                ],
            )
            .unwrap();

            cat.create_procedure(ProcedureMeta {
                object_id: 0,
                database: "AppDB".into(),
                schema: "sales".into(),
                name: "usp_GetInvoice".into(),
                params: vec![
                    ParamMeta {
                        name: "@InvoiceId".into(),
                        type_name: "int".into(),
                        default_sql: None,
                        is_output: false,
                    },
                    ParamMeta {
                        name: "@Amount".into(),
                        type_name: "decimal(12,2)".into(),
                        default_sql: Some("0".into()),
                        is_output: true,
                    },
                ],
                body_sql: "SELECT @Amount = Amount FROM sales.Invoices WHERE InvoiceId = @InvoiceId".into(),
                definition_sql: "CREATE PROCEDURE sales.usp_GetInvoice @InvoiceId int, @Amount decimal(12,2) OUTPUT AS BEGIN SELECT @Amount = Amount FROM sales.Invoices WHERE InvoiceId = @InvoiceId END".into(),
                created_at_ms: 0,
                modified_at_ms: 0,
            })
            .unwrap();

            cat.create_function(FunctionMeta {
                object_id: 0,
                database: "AppDB".into(),
                schema: "sales".into(),
                name: "fn_Tax".into(),
                kind: FunctionKind::Scalar,
                params: vec![ParamMeta {
                    name: "@Amount".into(),
                    type_name: "decimal(12,2)".into(),
                    default_sql: None,
                    is_output: false,
                }],
                return_type: "decimal(12,2)".into(),
                body_sql: "RETURN @Amount * 0.1".into(),
                definition_sql: "CREATE FUNCTION sales.fn_Tax(@Amount decimal(12,2)) RETURNS decimal(12,2) AS BEGIN RETURN @Amount * 0.1 END".into(),
                created_at_ms: 0,
                modified_at_ms: 0,
            })
            .unwrap();

            cat.create_trigger(TriggerMeta {
                object_id: 0,
                database: "AppDB".into(),
                schema: "sales".into(),
                name: "trg_Invoices_Audit".into(),
                table_schema: "sales".into(),
                table_name: "Invoices".into(),
                timing: TriggerTiming::After,
                events: vec![TriggerEvent::Insert, TriggerEvent::Update],
                body_sql: "PRINT 'audited'".into(),
                definition_sql: "CREATE TRIGGER sales.trg_Invoices_Audit ON sales.Invoices AFTER INSERT, UPDATE AS PRINT 'audited'".into(),
                is_disabled: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            })
            .unwrap();

            // Non-cycling sequence
            cat.create_sequence(SequenceMeta {
                object_id: 0,
                database: "AppDB".into(),
                schema: "sales".into(),
                name: "SeqInvoiceNo".into(),
                data_type: "bigint".into(),
                start_value: 10,
                increment: 10,
                min_value: 10,
                max_value: 30,
                current_value: 10,
                is_cycling: false,
                has_generated: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            })
            .unwrap();
            assert_eq!(cat.next_sequence_value("sales", "SeqInvoiceNo").unwrap(), 10);
            assert_eq!(cat.next_sequence_value("sales", "SeqInvoiceNo").unwrap(), 20);
            assert_eq!(cat.next_sequence_value("sales", "SeqInvoiceNo").unwrap(), 30);
            // Exhausted
            assert!(cat.next_sequence_value("sales", "SeqInvoiceNo").is_err());

            // Cycling descending sequence
            cat.create_sequence(SequenceMeta {
                object_id: 0,
                database: "AppDB".into(),
                schema: "sales".into(),
                name: "SeqCycleDown".into(),
                data_type: "int".into(),
                start_value: 2,
                increment: -1,
                min_value: 1,
                max_value: 3,
                current_value: 2,
                is_cycling: true,
                has_generated: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            })
            .unwrap();
            assert_eq!(cat.next_sequence_value("sales", "SeqCycleDown").unwrap(), 2);
            assert_eq!(cat.next_sequence_value("sales", "SeqCycleDown").unwrap(), 1);
            assert_eq!(cat.next_sequence_value("sales", "SeqCycleDown").unwrap(), 3);

            cat.create_synonym("sales", "SynInv", "sales.Invoices")
                .unwrap();
        }

        // Re-open catalog from disk to verify full persistence!
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        assert!(cat.database_exists("AppDB"));
        assert!(cat.schema_exists("AppDB", "sales"));
        assert!(cat.get_table_in_db("AppDB", "sales", "Invoices").is_some());
        assert_eq!(cat.next_identity_in_db("AppDB", "sales", "Invoices").unwrap(), 3);
        assert!(cat.get_view_in_db("AppDB", "sales", "v_LargeInvoices").is_some());
        assert!(cat.get_procedure_in_db("AppDB", "sales", "usp_GetInvoice").is_some());
        assert!(cat.get_function_in_db("AppDB", "sales", "fn_Tax").is_some());
        assert_eq!(
            cat.list_triggers_for_table("AppDB", "sales", "Invoices").len(),
            1
        );
        assert_eq!(
            cat.next_sequence_value_in_db("AppDB", "sales", "SeqCycleDown")
                .unwrap(),
            2
        );
        assert_eq!(
            cat.get_synonym_in_db("AppDB", "sales", "SynInv")
                .unwrap()
                .target_name,
            "sales.Invoices"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_legacy_catalog_meta_json_backward_compatibility() {
        let dir = temp_dir("legacy_json");
        std::fs::create_dir_all(&dir).unwrap();
        // Write a v0 catalog_meta.json with ONLY the old 4 ColumnMeta fields
        let legacy = r#"{
            "tables": {
                "dbo.LegacyItems": {
                    "schema": "dbo",
                    "name": "LegacyItems",
                    "columns": [
                        { "name": "id", "type_name": "int", "nullable": false, "is_pk": true },
                        { "name": "title", "type_name": "varchar(100)", "nullable": true, "is_pk": false }
                    ]
                }
            }
        }"#;
        std::fs::write(dir.join("catalog_meta.json"), legacy).unwrap();

        let cat = CatalogManager::open(dir.clone()).unwrap();
        assert_eq!(cat.list_databases().len(), 4);
        let tbl = cat.get_table("dbo", "legacyitems").expect("legacy table loaded");
        assert_eq!(tbl.name, "LegacyItems");
        assert_eq!(tbl.database, "master");
        assert!(tbl.object_id >= FIRST_USER_OBJECT_ID);
        assert_eq!(tbl.storage_key, "dbo.LegacyItems");
        assert_eq!(tbl.columns.len(), 2);
        assert_eq!(sqltype_from_name("int"), Some(SqlType::Int));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_database_snapshot_export_and_import() {
        let dir = temp_dir("snapshot");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_database("SourceDB").unwrap();
        cat.create_schema_in_db("SourceDB", "app").unwrap();
        cat.create_table_in_db(
            "SourceDB",
            "app",
            "Customers",
            vec![
                ColumnMeta::new("CustomerId", "int", false, true).with_identity(1, 1),
                ColumnMeta::new("Name", "nvarchar(100)", false, false),
            ],
        )
        .unwrap();
        cat.create_view_in_db(
            "SourceDB",
            "app",
            "v_Customers",
            "SELECT CustomerId, Name FROM app.Customers",
            vec![],
        )
        .unwrap();

        let snap = cat.export_database_snapshot("SourceDB").unwrap();
        assert_eq!(snap.tables.len(), 1);
        assert_eq!(snap.views.len(), 1);

        // Import under a new database name
        cat.import_database_snapshot(snap.clone(), Some("RestoredDB"), false)
            .unwrap();
        assert!(cat.database_exists("RestoredDB"));
        assert!(cat.table_exists_in_db("RestoredDB", "app", "Customers"));
        assert!(cat.get_view_in_db("RestoredDB", "app", "v_Customers").is_some());

        // Import without replace onto existing DB fails
        assert!(cat
            .import_database_snapshot(snap.clone(), Some("RestoredDB"), false)
            .is_err());
        // Import with replace succeeds
        cat.import_database_snapshot(snap, Some("RestoredDB"), true)
            .unwrap();

        // Verify storage table works on restored database
        let sk = cat.storage_key_for("RestoredDB", "app", "Customers").unwrap();
        cat.storage().insert_row(&sk, b"[1,\"Alice\"]".to_vec()).unwrap();
        assert_eq!(cat.storage_ref().scan_rows(&sk).unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_dynamic_system_views_and_information_schema() {
        let dir = temp_dir("sysviews");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();

        cat.create_database("ShopDB").unwrap();
        cat.create_schema_in_db("ShopDB", "store").unwrap();

        // Heap table (no PK / no clustered index)
        cat.create_table_in_db(
            "ShopDB",
            "store",
            "Logs",
            vec![ColumnMeta::new("Msg", "nvarchar(200)", true, false)],
        )
        .unwrap();

        // Table with PK, identity, default
        cat.create_table_in_db(
            "ShopDB",
            "store",
            "Products",
            vec![
                ColumnMeta::new("ProductId", "int", false, true).with_identity(1, 1),
                ColumnMeta::new("Sku", "varchar(50)", false, false),
                ColumnMeta::new("Price", "decimal(10, 2)", false, false).with_default("0.00"),
            ],
        )
        .unwrap();

        cat.create_table_in_db(
            "ShopDB",
            "store",
            "OrderLines",
            vec![
                ColumnMeta::new("LineId", "bigint", false, true),
                ColumnMeta::new("ProductId", "int", false, false),
            ],
        )
        .unwrap();

        cat.add_constraint_in_db(
            "ShopDB",
            "store",
            "OrderLines",
            ConstraintMeta::foreign_key(
                "FK_OrderLines_Products",
                "store",
                "OrderLines",
                vec!["ProductId".into()],
                "store",
                "Products",
                vec!["ProductId".into()],
                ReferentialAction::Cascade,
                ReferentialAction::NoAction,
            ),
        )
        .unwrap();

        cat.create_index_in_db(
            "ShopDB",
            IndexCatalogMeta {
                index_id: 0,
                database: "ShopDB".into(),
                name: "IX_Products_Sku".into(),
                schema: "store".into(),
                table: "Products".into(),
                is_unique: true,
                is_clustered: false,
                is_primary_key: false,
                is_unique_constraint: false,
                columns: vec![IndexColumnMeta {
                    name: "Sku".into(),
                    is_descending: false,
                }],
                include_columns: vec!["Price".into()],
                filter_expr: Some("Price > 0".into()),
                is_disabled: false,
            },
        )
        .unwrap();

        cat.create_view_in_db(
            "ShopDB",
            "store",
            "v_Products",
            "CREATE VIEW store.v_Products AS SELECT ProductId, Sku, Price FROM store.Products",
            vec![
                ColumnMeta::new("ProductId", "int", false, false),
                ColumnMeta::new("Sku", "varchar(50)", false, false),
            ],
        )
        .unwrap();

        cat.create_procedure_in_db(
            "ShopDB",
            ProcedureMeta {
                object_id: 0,
                database: "ShopDB".into(),
                schema: "store".into(),
                name: "usp_ListProducts".into(),
                params: vec![],
                body_sql: "SELECT * FROM store.Products".into(),
                definition_sql: "CREATE PROCEDURE store.usp_ListProducts AS SELECT * FROM store.Products".into(),
                created_at_ms: 0,
                modified_at_ms: 0,
            },
        )
        .unwrap();

        cat.create_function_in_db(
            "ShopDB",
            FunctionMeta {
                object_id: 0,
                database: "ShopDB".into(),
                schema: "store".into(),
                name: "fn_Double".into(),
                kind: FunctionKind::Scalar,
                params: vec![],
                return_type: "int".into(),
                body_sql: "RETURN 2".into(),
                definition_sql: "CREATE FUNCTION store.fn_Double() RETURNS int AS BEGIN RETURN 2 END".into(),
                created_at_ms: 0,
                modified_at_ms: 0,
            },
        )
        .unwrap();

        cat.create_trigger_in_db(
            "ShopDB",
            TriggerMeta {
                object_id: 0,
                database: "ShopDB".into(),
                schema: "store".into(),
                name: "trg_Products_Ins".into(),
                table_schema: "store".into(),
                table_name: "Products".into(),
                timing: TriggerTiming::InsteadOf,
                events: vec![TriggerEvent::Insert],
                body_sql: "SELECT 1".into(),
                definition_sql: "CREATE TRIGGER store.trg_Products_Ins ON store.Products INSTEAD OF INSERT AS SELECT 1".into(),
                is_disabled: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            },
        )
        .unwrap();

        cat.create_sequence_in_db(
            "ShopDB",
            SequenceMeta {
                object_id: 0,
                database: "ShopDB".into(),
                schema: "store".into(),
                name: "SeqProduct".into(),
                data_type: "bigint".into(),
                start_value: 1,
                increment: 1,
                min_value: 1,
                max_value: 1000,
                current_value: 1,
                is_cycling: false,
                has_generated: false,
                created_at_ms: 0,
                modified_at_ms: 0,
            },
        )
        .unwrap();

        // 1. sys.databases
        let (cols, rows) = query_system_view(&cat, "ShopDB", "sys", "databases").unwrap();
        assert_eq!(cols[0], "name");
        assert_eq!(rows.len(), 5); // 4 system + ShopDB
        assert!(rows.iter().any(|r| r[0] == SqlValue::String("ShopDB".into())));

        // 2. sys.schemas
        let (_, rows) = query_system_view(&cat, "ShopDB", "SYS", "SCHEMAS").unwrap();
        assert_eq!(rows.len(), 5); // dbo, guest, INFORMATION_SCHEMA, sys, store

        // 3. sys.tables
        let (_, rows) = query_system_view(&cat, "ShopDB", "sys", "tables").unwrap();
        assert_eq!(rows.len(), 3);

        // 4. sys.columns
        let (_, rows) = query_system_view(&cat, "ShopDB", "sys", "columns").unwrap();
        // Logs(1) + Products(3) + OrderLines(2) + v_Products(2) = 8
        assert_eq!(rows.len(), 8);
        // Verify int has system_type_id = 56 and decimal has 106
        let prod_id_row = rows
            .iter()
            .find(|r| r[1] == SqlValue::String("ProductId".into()))
            .unwrap();
        assert_eq!(prod_id_row[3], SqlValue::I32(56));
        assert_eq!(prod_id_row[12], SqlValue::Bool(true)); // is_identity

        // 5. sys.types — verify all 27 required SQL Server system_type_id values!
        let (_, type_rows) = query_system_view(&cat, "ShopDB", "sys", "types").unwrap();
        let expected_types = [
            ("image", 34),
            ("uniqueidentifier", 36),
            ("date", 40),
            ("time", 41),
            ("datetime2", 42),
            ("datetimeoffset", 43),
            ("tinyint", 48),
            ("smallint", 52),
            ("int", 56),
            ("smalldatetime", 58),
            ("real", 59),
            ("money", 60),
            ("datetime", 61),
            ("float", 62),
            ("bit", 104),
            ("decimal", 106),
            ("numeric", 108),
            ("smallmoney", 122),
            ("bigint", 127),
            ("varbinary", 165),
            ("varchar", 167),
            ("binary", 173),
            ("char", 175),
            ("timestamp", 189),
            ("nvarchar", 231),
            ("nchar", 239),
            ("xml", 241),
        ];
        for (name, tid) in expected_types {
            assert!(
                type_rows
                    .iter()
                    .any(|r| r[0] == SqlValue::String(name.into()) && r[1] == SqlValue::I32(tid)),
                "missing sys.types entry {} = {}",
                name,
                tid
            );
        }

        // 6. sys.indexes (HEAP for Logs + PK_Products + IX_Products_Sku + PK_OrderLines = 4)
        let (_, idx_rows) = query_system_view(&cat, "ShopDB", "sys", "indexes").unwrap();
        assert_eq!(idx_rows.len(), 4);
        assert!(idx_rows.iter().any(|r| r[4] == SqlValue::String("HEAP".into())));
        assert!(idx_rows.iter().any(|r| {
            r[1] == SqlValue::String("IX_Products_Sku".into())
                && r[14] == SqlValue::Bool(true)
                && r[15] == SqlValue::String("Price > 0".into())
        }));

        // 7. sys.index_columns (PK_Products(1) + IX_Products_Sku(1 key + 1 include) + PK_OrderLines(1) = 4)
        let (_, ic_rows) = query_system_view(&cat, "ShopDB", "sys", "index_columns").unwrap();
        assert_eq!(ic_rows.len(), 4);
        assert!(ic_rows.iter().any(|r| r[7] == SqlValue::Bool(true))); // is_included_column

        // 8. sys.foreign_keys
        let (_, fk_rows) = query_system_view(&cat, "ShopDB", "sys", "foreign_keys").unwrap();
        assert_eq!(fk_rows.len(), 1);
        assert_eq!(fk_rows[0][0], SqlValue::String("FK_OrderLines_Products".into()));
        assert_eq!(fk_rows[0][13], SqlValue::String("CASCADE".into()));

        // 9. sys.key_constraints (PK_Products + PK_OrderLines = 2)
        let (_, kc_rows) = query_system_view(&cat, "ShopDB", "sys", "key_constraints").unwrap();
        assert_eq!(kc_rows.len(), 2);

        // 10. sys.default_constraints (DF_Products_Price = 1)
        let (_, dc_rows) = query_system_view(&cat, "ShopDB", "sys", "default_constraints").unwrap();
        assert_eq!(dc_rows.len(), 1);
        assert_eq!(dc_rows[0][10], SqlValue::String("0.00".into()));

        // 11. sys.sql_modules (view + proc + func + trigger = 4)
        let (_, mod_rows) = query_system_view(&cat, "ShopDB", "sys", "sql_modules").unwrap();
        assert_eq!(mod_rows.len(), 4);

        // 12-16. sys.procedures, sys.views, sys.triggers, sys.sequences, sys.objects
        assert_eq!(
            query_system_view(&cat, "ShopDB", "sys", "procedures")
                .unwrap()
                .1
                .len(),
            1
        );
        assert_eq!(
            query_system_view(&cat, "ShopDB", "sys", "views")
                .unwrap()
                .1
                .len(),
            1
        );
        let (_, trig_rows) = query_system_view(&cat, "ShopDB", "sys", "triggers").unwrap();
        assert_eq!(trig_rows.len(), 1);
        assert_eq!(trig_rows[0][12], SqlValue::Bool(true)); // is_instead_of_trigger
        assert_eq!(
            query_system_view(&cat, "ShopDB", "sys", "sequences")
                .unwrap()
                .1
                .len(),
            1
        );
        let (_, obj_rows) = query_system_view(&cat, "ShopDB", "sys", "objects").unwrap();
        // 3 tables + 2 PKs + 1 DF + 1 FK + 1 view + 1 proc + 1 func + 1 trig + 1 seq = 12
        assert_eq!(obj_rows.len(), 12);

        // 17-22. INFORMATION_SCHEMA.*
        let (_, is_tables) =
            query_system_view(&cat, "ShopDB", "information_schema", "tables").unwrap();
        assert_eq!(is_tables.len(), 4); // 3 BASE TABLE + 1 VIEW
        let (_, is_cols) =
            query_system_view(&cat, "ShopDB", "INFORMATION_SCHEMA", "COLUMNS").unwrap();
        assert_eq!(is_cols.len(), 8);
        let (_, is_schemata) =
            query_system_view(&cat, "ShopDB", "INFORMATION_SCHEMA", "SCHEMATA").unwrap();
        assert_eq!(is_schemata.len(), 5);
        let (_, is_views) =
            query_system_view(&cat, "ShopDB", "INFORMATION_SCHEMA", "VIEWS").unwrap();
        assert_eq!(is_views.len(), 1);
        let (_, is_routines) =
            query_system_view(&cat, "ShopDB", "INFORMATION_SCHEMA", "ROUTINES").unwrap();
        assert_eq!(is_routines.len(), 2); // 1 PROCEDURE + 1 FUNCTION
        let (_, is_tcons) =
            query_system_view(&cat, "ShopDB", "INFORMATION_SCHEMA", "TABLE_CONSTRAINTS").unwrap();
        assert_eq!(is_tcons.len(), 3); // 2 PRIMARY KEY + 1 FOREIGN KEY

        // Unknown view returns None
        assert!(query_system_view(&cat, "ShopDB", "sys", "nonexistent").is_none());

        // Dynamic reflection: drop a table -> sys.tables updates immediately
        cat.drop_table_in_db("ShopDB", "store", "Logs").unwrap();
        assert_eq!(
            query_system_view(&cat, "ShopDB", "sys", "tables")
                .unwrap()
                .1
                .len(),
            2
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w2_rename_database_and_collation() {
        let dir = temp_dir("w2_rename_db");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_database("OldDB").unwrap();
        cat.create_database("Other").unwrap();
        cat.create_table_in_db(
            "OldDB",
            "dbo",
            "t",
            vec![ColumnMeta::new("id", "int", false, false)],
        )
        .unwrap();
        // errors
        let err = |r: CasResult<DatabaseMeta>| match r {
            Err(CasError::Sql { number, .. }) => number,
            other => panic!("expected sql error, got {:?}", other.map(|d| d.name)),
        };
        assert_eq!(err(cat.rename_database("nope", "x")), 911);
        assert_eq!(err(cat.rename_database("master", "x")), 5030);
        assert_eq!(err(cat.rename_database("tempdb", "x")), 5030);
        assert_eq!(err(cat.rename_database("OldDB", "other")), 1801);
        // ok
        let sk_before = cat.storage_key_for("OldDB", "dbo", "t").unwrap();
        cat.rename_database("OldDB", "NewDB").unwrap();
        assert!(!cat.database_exists("OldDB"));
        assert!(cat.database_exists("NewDB"));
        assert!(cat.table_exists_in_db("NewDB", "dbo", "t"));
        assert!(!cat.table_exists_in_db("OldDB", "dbo", "t"));
        assert_eq!(cat.get_table_in_db("NewDB", "dbo", "t").unwrap().database, "NewDB");
        assert_eq!(cat.storage_key_for("NewDB", "dbo", "t").unwrap(), sk_before);
        cat.alter_database_collation("NewDB", "Latin1_General_CI_AS").unwrap();
        // survives reopen
        drop(cat);
        let cat2 = CatalogManager::open(dir.clone()).unwrap();
        assert!(cat2.database_exists("NewDB"));
        assert!(!cat2.database_exists("OldDB"));
        assert_eq!(cat2.get_database("NewDB").unwrap().collation_name, "Latin1_General_CI_AS");
        assert!(cat2.table_exists_in_db("NewDB", "dbo", "t"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
