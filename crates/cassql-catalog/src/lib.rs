pub mod system_views;

use cassql_core::{CasError, CasResult};
use cassql_core::det::{self, CounterChange, CounterKey, CounterKind};
use cassql_storage::{ColumnDef, IndexKind, IndexMeta, StorageManager, TableDef};
use cassql_types::SqlType;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

pub use system_views::{
    ledger_catalog_columns,
    is_system_view, list_system_views, query_system_tvf, query_system_view, system_type_id_for_name,
    SystemTypeInfo,
    SYSTEM_TYPES,
};

pub const DEFAULT_COLLATION: &str = "SQL_Latin1_General_CP1_CI_AS";
/// Nível dos bancos novos (CREATE DATABASE, sistema recém-criado): 170 no SQL Server 2025.
pub const DEFAULT_COMPATIBILITY_LEVEL: u8 = cassql_core::version::DEFAULT_COMPATIBILITY_LEVEL;
const FIRST_USER_DATABASE_ID: i32 = 5;
const FIRST_USER_SCHEMA_ID: i32 = 5;
/// Schemas dos papeis fixos de banco; o dono de cada um tem o mesmo id.
const FIXED_ROLE_SCHEMAS: [(i32, &str); 9] = [
    (16384, "db_owner"),
    (16385, "db_accessadmin"),
    (16386, "db_securityadmin"),
    (16387, "db_ddladmin"),
    (16389, "db_backupoperator"),
    (16390, "db_datareader"),
    (16391, "db_datawriter"),
    (16392, "db_denydatareader"),
    (16393, "db_denydatawriter"),
];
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
        "sql_variant" => (8016, 0, 0),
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_fixed_schemas: Vec<i32>,
    #[serde(default = "default_next_schema_id")]
    pub next_schema_id: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker: Option<Box<BrokerMeta>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assemblies: Vec<AssemblyMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clr_aggregates: Vec<ClrAggregateMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<Box<DatabaseLedgerMeta>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrokerMeta {
    pub guid: uuid::Uuid,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_types: Vec<BrokerMessageTypeMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<BrokerContractMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<BrokerServiceMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<Vec<BrokerRouteMeta>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_bindings: Vec<BrokerBindingMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<BrokerEndpointMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_id: Option<i32>,
}

impl BrokerMeta {
    pub fn new_local() -> Self {
        Self { guid: cassql_core::det::uuid_v4(), enabled: true, ..Self::default() }
    }

    pub fn allocate_id(&mut self) -> CasResult<i32> {
        let id = self.next_id.unwrap_or(65536);
        self.next_id = Some(id.checked_add(1).ok_or_else(|| CasError::Invalid("Limite de objetos do Service Broker atingido.".into()))?);
        Ok(id)
    }

    pub fn routes(&self) -> impl Iterator<Item = BrokerRouteMeta> + '_ {
        self.routes.iter().flatten().cloned().chain(self.routes.is_none().then(BrokerRouteMeta::default))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerRouteMeta {
    pub name: String,
    pub id: i32,
    pub principal_id: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_instance: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<i64>,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_address: Option<String>,
}

impl Default for BrokerRouteMeta {
    fn default() -> Self {
        Self { name: "AutoCreatedLocal".into(), id: 1, principal_id: 1, service_name: None, broker_instance: None,
            expires: None, address: "LOCAL".into(), mirror_address: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerBindingMeta {
    pub name: String,
    pub id: i32,
    pub principal_id: i32,
    pub service_name: String,
    pub remote_principal_id: i32,
    pub anonymous: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerEndpointMeta {
    pub id: i32,
    pub name: String,
    pub principal_id: i32,
    pub state: BrokerEndpointState,
    pub listen: std::net::SocketAddr,
    pub certificate: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrokerEndpointState { Started, Stopped, Disabled }

impl BrokerEndpointState {
    pub fn catalog(self) -> (i8, &'static str) {
        match self { Self::Started => (0, "STARTED"), Self::Stopped => (1, "STOPPED"), Self::Disabled => (2, "DISABLED") }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrokerValidation { None, Empty, WellFormedXml }

impl BrokerValidation {
    pub fn catalog_code(self) -> &'static str {
        match self { Self::None => "N", Self::Empty => "E", Self::WellFormedXml => "X" }
    }
}

pub const BROKER_DEFAULT: &str = "DEFAULT";
pub const BROKER_END_DIALOG: &str = "http://schemas.microsoft.com/SQL/ServiceBroker/EndDialog";
pub const BROKER_ERROR: &str = "http://schemas.microsoft.com/SQL/ServiceBroker/Error";
pub const BROKER_DIALOG_TIMER: &str = "http://schemas.microsoft.com/SQL/ServiceBroker/DialogTimer";
pub const BROKER_ENDPOINTS_TABLE: &str = "cas_broker_endpoints";
pub const BROKER_TRANSMISSION_TABLE: &str = "cas_broker_transmission";
pub const BROKER_RECEIPTS_TABLE: &str = "cas_broker_receipts";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BrokerDatabaseOption { #[default] Disable, Enable, New, ErrorConversations }

impl BrokerDatabaseOption {
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "DISABLE_BROKER" => Some(Self::Disable),
            "ENABLE_BROKER" => Some(Self::Enable),
            "NEW_BROKER" => Some(Self::New),
            "ERROR_BROKER_CONVERSATIONS" => Some(Self::ErrorConversations),
            _ => None,
        }
    }
}

pub fn broker_error_body(code: i32, description: &str) -> cassql_types::SqlValue {
    let text = description.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let xml = format!("<Error xmlns=\"http://schemas.microsoft.com/SQL/ServiceBroker/Error\"><Code>{code}</Code><Description>{text}</Description></Error>");
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    cassql_types::SqlValue::Bytes(bytes)
}

/// Altera o Broker no staging do RESTORE, antes de publicar arquivos ou acordar leitores.
pub fn restore_broker(cat: &mut CatalogManager, db: &str, option: BrokerDatabaseOption) -> CasResult<()> {
    use cassql_types::SqlValue as Value;
    if cassql_core::det::is_active() { return Ok(()); }
    let mut broker = cat.get_database(db).and_then(|database| database.broker.as_deref()).cloned().unwrap_or_default();
    if option == BrokerDatabaseOption::Disable && broker.guid.is_nil() { return Ok(()); }
    broker.enabled = option != BrokerDatabaseOption::Disable;
    if option == BrokerDatabaseOption::New || broker.guid.is_nil() { broker.guid = uuid::Uuid::new_v4(); }
    if broker.enabled { cat.check_broker_guid(db, broker.guid)?; }
    if matches!(option, BrokerDatabaseOption::New | BrokerDatabaseOption::ErrorConversations) {
        let tables = cat.all_tables_in_db(db).filter(|table| table.queue.is_some() || (table.internal
            && matches!(table.name.as_str(), BROKER_ENDPOINTS_TABLE | BROKER_TRANSMISSION_TABLE | BROKER_RECEIPTS_TABLE))).cloned().collect::<Vec<_>>();
        for table in &tables {
            if option == BrokerDatabaseOption::New || (table.internal && table.name == BROKER_TRANSMISSION_TABLE) {
                for (rid, _) in cat.storage_ref().scan_rows_with_ids(&table.storage_key)? {
                    if !cat.storage().delete_row(&table.storage_key, rid)? { return Err(CasError::Storage("Linha do Broker ausente no RESTORE.".into())); }
                }
            }
        }
        if option == BrokerDatabaseOption::ErrorConversations {
            if let Some(endpoints) = tables.iter().find(|table| table.internal && table.name == BROKER_ENDPOINTS_TABLE) {
                let error = broker_system_message_types().find(|item| item.name == BROKER_ERROR).expect("tipo Error");
                let body = broker_error_body(-9719, "O banco desta conversa foi restaurado.");
                for (rid, bytes) in cat.storage_ref().scan_rows_with_ids(&endpoints.storage_key)? {
                    let mut row: Vec<Value> = serde_json::from_slice(&bytes)?;
                    let [Value::Guid(handle), _, Value::Guid(group), _, Value::I32(service_id), _, _, Value::I32(contract_id), _, _, Value::String(state), _, ..] = row.as_slice() else {
                        return Err(CasError::Storage("Conversa inválida no backup.".into()));
                    };
                    if matches!(state.as_str(), "DO" | "EO") { continue; }
                    if let Some(service) = broker.services.iter().find(|service| service.id == *service_id) {
                        let queue = tables.iter().find(|table| table.object_id == service.queue_id && table.queue.is_some())
                            .ok_or_else(|| CasError::Storage("Fila da conversa ausente no backup.".into()))?;
                        let contract = std::iter::once(broker_default_contract()).chain(broker.contracts.iter().cloned())
                            .find(|contract| contract.id == *contract_id).ok_or_else(|| CasError::Storage("Contrato da conversa ausente no backup.".into()))?;
                        let now = Value::datetime_micros(cassql_core::det::now_utc().timestamp_micros());
                        let (key, message) = if queue.queue.as_ref().is_some_and(|opts| opts.enabled) {
                            let order = cat.next_identity_in_db(db, &queue.schema, &queue.name)?;
                            (&queue.storage_key, vec![Value::I8(1), Value::I8(5), Value::I64(order), Value::Guid(*group), Value::Guid(*handle), Value::I64(-1),
                                Value::String(service.name.clone()), Value::I32(*service_id), Value::String(contract.name), Value::I32(*contract_id),
                                Value::String(error.name.clone()), Value::I32(error.id), Value::String(error.validation.catalog_code().into()), body.clone(), now])
                        } else {
                            let transmission = tables.iter().find(|table| table.internal && table.name == BROKER_TRANSMISSION_TABLE)
                                .ok_or_else(|| CasError::Storage("Tabela de transmissão ausente no backup.".into()))?;
                            (&transmission.storage_key, vec![Value::Guid(*handle), Value::String(service.name.clone()), Value::Null,
                                Value::String(service.name.clone()), Value::String(contract.name), now, Value::I64(-1), Value::String(error.name.clone()),
                                Value::Bool(true), Value::Bool(false), body.clone(), Value::String("A fila local está desligada.".into()), Value::I8(5)])
                        };
                        cat.storage().insert_row_returning_id(key, serde_json::to_vec(&message)?)?;
                    }
                    row[10] = Value::String("ER".into());
                    row[11] = Value::Null;
                    cat.storage().update_row(&endpoints.storage_key, rid, serde_json::to_vec(&row)?)?;
                }
            }
        }
    }
    cat.update_database_features(db, |database| { database.broker = Some(Box::new(broker)); Ok(()) })
}

pub fn broker_system_message_types() -> impl Iterator<Item = BrokerMessageTypeMeta> {
    [(14, BROKER_DEFAULT, BrokerValidation::None), (1, BROKER_END_DIALOG, BrokerValidation::Empty),
        (2, BROKER_ERROR, BrokerValidation::WellFormedXml), (3, BROKER_DIALOG_TIMER, BrokerValidation::Empty)]
        .into_iter().map(|(id, name, validation)| BrokerMessageTypeMeta { id, name: name.into(), principal_id: 1, validation })
}

pub fn broker_default_contract() -> BrokerContractMeta {
    BrokerContractMeta { id: 6, name: BROKER_DEFAULT.into(), principal_id: 1,
        messages: vec![BrokerContractMessageMeta { message_type_id: 14, sender: BrokerSender::Any }] }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerMessageTypeMeta {
    pub id: i32,
    pub name: String,
    pub principal_id: i32,
    pub validation: BrokerValidation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrokerSender { Initiator, Target, Any }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerContractMeta {
    pub id: i32,
    pub name: String,
    pub principal_id: i32,
    pub messages: Vec<BrokerContractMessageMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerContractMessageMeta {
    pub message_type_id: i32,
    pub sender: BrokerSender,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerServiceMeta {
    pub id: i32,
    pub name: String,
    pub principal_id: i32,
    pub queue_id: i32,
    pub contract_ids: Vec<i32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueMeta {
    pub enabled: bool,
    pub retention: bool,
    pub poison_message_handling: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raft_rollbacks: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<QueueActivationMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueActivationMeta {
    pub enabled: bool,
    pub procedure_schema: String,
    pub procedure_name: String,
    pub max_queue_readers: u16,
    pub execute_as: String,
    pub principal_id: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure_database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execute_as_owner: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssemblyPermissionSet { Safe, ExternalAccess, Unsafe }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssemblyMeta {
    pub id: i32,
    pub name: String,
    pub owner: String,
    pub principal_id: i32,
    pub permission_set: AssemblyPermissionSet,
    pub visible: bool,
    pub clr_name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_key: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_version_id: Option<[u8; 16]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
    pub sha2_512: Vec<u8>,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

pub fn principal_owns_clr_or_broker(assemblies: &[AssemblyMeta], broker: Option<&BrokerMeta>, principal: i32) -> bool {
    assemblies.iter().any(|item| item.principal_id == principal) || broker.is_some_and(|broker| {
        broker.services.iter().any(|item| item.principal_id == principal)
            || broker.contracts.iter().any(|item| item.principal_id == principal)
            || broker.message_types.iter().any(|item| item.principal_id == principal)
            || broker.routes.iter().flatten().any(|item| item.principal_id == principal)
            || broker.remote_bindings.iter().any(|item| item.principal_id == principal || item.remote_principal_id == principal)
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalName {
    pub assembly: String,
    pub class: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_access_read: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClrAggregateMeta {
    pub object_id: i32,
    pub schema: String,
    pub name: String,
    pub params: Vec<ParamMeta>,
    pub return_type: String,
    pub assembly: String,
    pub class: String,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DatabaseLedgerMeta {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LedgerType { AppendOnly, Updatable, History }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LedgerGeneratedKind { TransactionIdStart, TransactionIdEnd, SequenceNumberStart, SequenceNumberEnd }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerGeneratedColumn {
    pub name: String,
    pub kind: LedgerGeneratedKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerMeta {
    pub kind: LedgerType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_table_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_view_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_columns: Vec<LedgerGeneratedColumn>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dropped: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_columns: Vec<String>,
}

fn default_next_schema_id() -> i32 {
    FIRST_USER_SCHEMA_ID
}

fn default_user_access() -> String {
    "MULTI_USER".to_string()
}

impl DatabaseMeta {
    pub fn builtin_schema(&self, schema: &SchemaMeta) -> bool {
        default_schemas(&self.name).contains(schema)
            || FIXED_ROLE_SCHEMAS.iter().any(|&(id, name)| {
                schema.schema_id == id && schema.principal_id == id && schema.name.eq_ignore_ascii_case(name)
            })
    }

    pub fn dropped_builtin_schemas(&self) -> impl Iterator<Item = &'static str> + '_ {
        FIXED_ROLE_SCHEMAS.iter().filter(|(id, _)| self.dropped_fixed_schemas.contains(id)).map(|(_, name)| *name)
    }

    fn remember_ledger_name(&mut self, target: &str) {
        if !self.name.eq_ignore_ascii_case(target) {
            if let Some(ledger) = &mut self.ledger {
                if !ledger.previous_names.iter().any(|name| name.eq_ignore_ascii_case(&self.name)) {
                    ledger.previous_names.push(self.name.clone());
                }
            }
        }
    }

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
        let mut meta = Self {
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
            dropped_fixed_schemas: Vec::new(),
            next_schema_id: FIRST_USER_SCHEMA_ID,
            broker: None,
            assemblies: Vec::new(),
            clr_aggregates: Vec::new(),
            ledger: None,
        };
        meta.ensure_builtin_schemas();
        meta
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
        for (id, name) in FIXED_ROLE_SCHEMAS {
            if !self.dropped_fixed_schemas.contains(&id)
                && !self.schemas.iter().any(|s| s.schema_id == id || s.name.eq_ignore_ascii_case(name))
            {
                self.schemas.push(SchemaMeta { schema_id: id, database: self.name.clone(), name: name.to_string(), principal_id: id });
            }
        }
        let max_id = self
            .schemas
            .iter()
            .map(|s| s.schema_id)
            .filter(|id| !FIXED_ROLE_SCHEMAS.iter().any(|(fixed, _)| fixed == id))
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clr_type: Option<cassql_types::ClrUdtType>,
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
            clr_type: None,
        }
    }
}

impl ColumnMeta {
    /// CAT2: points the column at alias type `ut` (base type, size and nullability default come from the alias).
    pub fn apply_user_type(&mut self, ut: &UserTypeMeta, explicit_null: bool) {
        self.clr_type = ut.clr_type();
        if let Some(clr) = &self.clr_type {
            self.type_name = if clr.maximum == -1 { "varbinary(max)".into() } else { format!("varbinary({})", clr.maximum) };
            self.max_length = clr.maximum as i16;
            self.precision = 0;
            self.scale = 0;
            self.collation.clear();
            return;
        }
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

    /// Tem tipo criado pelo usuário; `sysname`, que o RESTORE do SQL Server guarda, é do sistema.
    pub fn has_user_type(&self) -> bool {
        self.clr_type.is_some() || self.user_type.as_deref().is_some_and(|name| name != "sys.sysname")
    }

    pub fn sql_type(&self, ordinary: impl FnOnce(&str) -> SqlType) -> SqlType {
        self.clr_type.as_ref().map_or_else(|| ordinary(&self.type_name), |clr| SqlType::ClrUdt(Box::new(clr.clone())))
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<Box<QueueMeta>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger: Option<Box<LedgerMeta>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internal: bool,
}

impl TableMeta {
    pub fn ledger_generated(&self, column: &str) -> Option<&LedgerGeneratedColumn> {
        self.ledger.as_ref()?.generated_columns.iter().find(|col| col.name.eq_ignore_ascii_case(column))
    }

    pub fn column_hidden(&self, column: &str) -> bool {
        self.ledger_generated(column).is_some_and(|col| col.hidden) || self.ledger_column_dropped(column)
    }

    pub fn ledger_column_dropped(&self, column: &str) -> bool {
        self.ledger.as_ref().is_some_and(|ledger| ledger.dropped_columns.iter().any(|name| name.eq_ignore_ascii_case(column)))
    }

    pub fn ensure_user_writable(&self) -> CasResult<()> {
        if let Some(ledger) = &self.ledger {
            if ledger.kind == LedgerType::History {
                return Err(CasError::Sql { number: 37361, message: format!("Não é permitido gravar no histórico Ledger '{}'.", self.name) });
            }
            if ledger.dropped {
                return Err(CasError::Sql { number: 37440, message: format!("Tabela Ledger '{}' removida.", self.name) });
            }
        }
        if self.internal || self.queue.is_some() {
            return Err(CasError::Sql { number: 259, message: format!("Ad hoc updates to '{}.{}' are not allowed.", self.schema, self.name) });
        }
        Ok(())
    }

    /// O índice `idx` como fica no armazenamento.
    pub fn storage_index(&self, idx: &IndexCatalogMeta) -> Option<IndexMeta> {
        if idx.is_disabled {
            return None;
        }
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

    pub fn disabled_clustered_index(&self) -> Option<&IndexCatalogMeta> {
        self.indexes.iter().find(|index| index.is_clustered && index.is_disabled)
    }

    /// O catálogo legado guarda as colunas da referência; sem colunas, a FK usa a PK.
    pub fn referenced_index(&self, columns: &[String]) -> Option<&IndexCatalogMeta> {
        if columns.is_empty() {
            return self.indexes.iter().find(|index| index.is_primary_key);
        }
        self.indexes.iter().find(|index| index.is_unique && index.filter_expr.is_none()
            && index.columns.len() == columns.len()
            && columns.iter().all(|name| index.columns.iter().any(|col| col.name.eq_ignore_ascii_case(name))))
    }
}

fn check_fk_index(table: &TableMeta, columns: &[String]) -> CasResult<()> {
    if table.referenced_index(columns).is_some_and(|index| index.is_disabled) {
        return Err(CasError::Sql { number: 1776, message: format!("Chave candidata habilitada não encontrada em '{}.{}'.", table.schema, table.name) });
    }
    Ok(())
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
    /// `CREATE VIEW` inteiro, como veio de um backup do SQL Server; `None` quando só a consulta foi guardada.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sql: Option<String>,
    #[serde(default)]
    pub columns: Vec<ColumnMeta>,
    #[serde(default)]
    pub is_schema_bound: bool,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub modified_at_ms: i64,
}

impl ViewMeta {
    /// Texto que `sys.sql_modules`, `OBJECT_DEFINITION` e `sp_helptext` mostram.
    pub fn full_text(&self) -> String {
        self.source_sql.clone().unwrap_or_else(|| format!("CREATE VIEW [{}].[{}] AS\r\n{}", self.schema, self.name, self.definition_sql))
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalName>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub return_columns: Vec<ColumnMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub null_on_null_input: Option<bool>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalName>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clr: Option<ClrUserTypeMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClrUserTypeMeta {
    pub assembly_id: i32,
    pub class: String,
    pub assembly_qualified_name: String,
    pub maximum: i32,
    pub fixed_length: bool,
    pub byte_ordered: bool,
    pub native: bool,
}

impl UserTypeMeta {
    pub fn clr_type(&self) -> Option<cassql_types::ClrUdtType> {
        let clr = self.clr.as_ref()?;
        Some(cassql_types::ClrUdtType { database: self.database.clone(), schema: self.schema.clone(), name: self.name.clone(),
            assembly_qualified_name: clr.assembly_qualified_name.clone(), maximum: clr.maximum, byte_ordered: clr.byte_ordered })
    }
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
    /// Ausentes nos backups até a 0.2.3.
    #[serde(default)]
    pub user_types: Vec<UserTypeMeta>,
    #[serde(default)]
    pub extended_properties: Vec<ExtendedPropertyMeta>,
}

impl DatabaseSnapshot {
    /// A imagem portátil não inclui os principais do banco de origem.
    pub fn reset_schema_owners(&mut self) -> bool {
        let builtins = default_schemas(&self.database.name);
        let mut changed = false;
        for schema in self.schemas.iter_mut().chain(&mut self.database.schemas) {
            let fixed = FIXED_ROLE_SCHEMAS.iter()
                .find(|(id, name)| *id == schema.schema_id && schema.name.eq_ignore_ascii_case(name));
            let owner = builtins.iter().find(|s| s.name.eq_ignore_ascii_case(&schema.name)).map(|s| s.principal_id)
                .or(fixed.map(|(id, _)| *id)).unwrap_or(1);
            changed |= schema.principal_id != owner;
            schema.principal_id = owner;
        }
        changed
    }

    /// Lê apenas a imagem de catálogo necessária à verificação Ledger, sem abrir o motor.
    pub fn read_from_disk(data_dir: &Path, name: &str) -> CasResult<Self> {
        let catalog: CatalogFile = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(data_dir.join("catalog_meta.json"))?))?;
        let database = catalog.databases.into_values().find(|db| db.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| CasError::NotFound(name.into()))?;
        let belongs = |db: &str| db.eq_ignore_ascii_case(&database.name);
        Ok(Self {
            schemas: database.schemas.clone(),
            tables: catalog.tables.into_values().filter(|table| belongs(&table.database)).collect(),
            views: catalog.views.into_values().filter(|view| belongs(&view.database)).collect(),
            procedures: Vec::new(), functions: Vec::new(), triggers: Vec::new(), sequences: Vec::new(), synonyms: Vec::new(),
            user_types: Vec::new(), extended_properties: Vec::new(),
            database,
        })
    }

    pub fn has_new_features(&self) -> bool {
        self.user_types.iter().any(|ut| ut.clr.is_some()) || has_new_features(
            &self.database, self.tables.iter(), self.procedures.iter(),
            self.functions.iter(), self.triggers.iter(),
        )
    }
}

fn has_new_features<'a>(
    db: &DatabaseMeta,
    tables: impl Iterator<Item = &'a TableMeta>,
    procedures: impl Iterator<Item = &'a ProcedureMeta>,
    functions: impl Iterator<Item = &'a FunctionMeta>,
    triggers: impl Iterator<Item = &'a TriggerMeta>,
) -> bool {
    db.broker.as_ref().is_some_and(|broker| {
        !broker.message_types.is_empty() || !broker.contracts.is_empty() || !broker.services.is_empty()
    }) || !db.assemblies.is_empty() || !db.clr_aggregates.is_empty() || db.ledger.is_some()
         || tables.into_iter().any(|t| t.internal || t.queue.is_some() || t.ledger.is_some()
            || t.columns.iter().any(|col| col.clr_type.is_some()) || t.indexes.iter().any(|index| index.is_disabled))
        || procedures.into_iter().any(|p| p.external.is_some())
        || functions.into_iter().any(|f| f.external.is_some() || !f.return_columns.is_empty())
        || triggers.into_iter().any(|t| t.external.is_some())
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dropped_fixed_schemas: Vec<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    database_features: Option<DatabaseFeatures>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    database_feature_scope: Option<DatabaseFeatureScope>,
    /// Propriedades estendidas dos objetos (ou schemas) da imagem. `None`: imagem gravada sem o campo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    properties: Option<Vec<ExtendedPropertyMeta>>,
    /// `sp_*extendedproperty`: a propriedade mexida e como ela era (`None`: não existia).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    property: Option<(ExtendedPropertyMeta, Option<ExtendedPropertyMeta>)>,
}

impl DdlSnap {
    fn object_ids(&self) -> Vec<i32> {
        self.table.iter().map(|o| o.object_id)
            .chain(self.table_triggers.iter().map(|o| o.object_id))
            .chain(self.view.iter().map(|o| o.object_id))
            .chain(self.procedure.iter().map(|o| o.object_id))
            .chain(self.function.iter().map(|o| o.object_id))
            .chain(self.trigger.iter().map(|o| o.object_id))
            .chain(self.sequence.iter().map(|o| o.object_id))
            .chain(self.synonym.iter().map(|o| o.object_id))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum DatabaseFeatureScope { Broker, Clr }

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DatabaseFeatures {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    broker: Option<Box<BrokerMeta>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    assemblies: Vec<AssemblyMeta>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    clr_aggregates: Vec<ClrAggregateMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ledger: Option<Box<DatabaseLedgerMeta>>,
}

impl DatabaseFeatures {
    fn capture(db: &DatabaseMeta) -> Self {
        Self { broker: db.broker.clone(), assemblies: db.assemblies.clone(), clr_aggregates: db.clr_aggregates.clone(), ledger: db.ledger.clone() }
    }

    fn restore(self, db: &mut DatabaseMeta) {
        db.broker = self.broker;
        db.assemblies = self.assemblies;
        db.clr_aggregates = self.clr_aggregates;
        db.ledger = self.ledger;
    }
}

/// RT2: resultado de `CatalogManager::ddl_restore`.
#[derive(Debug, Clone, Default)]
pub struct DdlRestored {
    /// A tabela voltou ao catalogo e o storage foi recriado vazio: reinserir linhas e reconstruir indices.
    pub recreated: bool,
    pub table: Option<TableMeta>,
    /// Armazenamento que saiu do catálogo. Quem chama decide se o apaga: quando o undo é refeito, pode ser o dos dados confirmados.
    pub replaced: Option<String>,
    /// Banco cuja imagem de features restaurou assemblies e agregados CLR.
    pub clr_database_id: Option<i32>,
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
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    server_features: BTreeSet<String>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    raft_counters: Vec<CounterChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    availability_group: Option<AvailabilityGroupMeta>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecondaryAccess { #[default] No, ReadOnly, All }

/// Grupo de disponibilidade: nomes e política por cima do cluster. Eleição, quórum e cópia são só do Raft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailabilityGroupMeta {
    pub id: uuid::Uuid,
    pub name: String,
    pub replicas: Vec<AvailabilityReplicaMeta>,
    pub listener: Option<AvailabilityListenerMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailabilityReplicaMeta {
    pub node: u64,
    pub name: String,
    /// Aderiu com JOIN: vale para o failover manual e a rota de leitura.
    pub joined: bool,
    pub secondary: SecondaryAccess,
    pub primary_read_write: bool,
    pub routing_url: Option<String>,
    /// Níveis de prioridade; dentro de cada um, as réplicas dividem as conexões.
    pub routing_list: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailabilityListenerMeta {
    pub id: uuid::Uuid,
    pub name: String,
    pub ips: Vec<(std::net::IpAddr, Option<std::net::Ipv4Addr>)>,
    pub port: u16,
    pub restarts: u64,
}

impl AvailabilityGroupMeta {
    pub fn replica(&self, node: u64) -> Option<&AvailabilityReplicaMeta> { self.replicas.iter().find(|replica| replica.node == node) }
    pub fn named(&self, name: &str) -> Option<&AvailabilityReplicaMeta> {
        self.replicas.iter().find(|replica| replica.name.to_lowercase() == name.to_lowercase())
    }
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
    let mut wanted: BTreeMap<String, IndexMeta> = cat.list_databases().iter().flat_map(|d| cat.all_tables_in_db(&d.name))
        .filter(|t| cat.storage_ref().has_table(&t.storage_key))
        .flat_map(|t| t.indexes.iter().filter_map(|idx| t.storage_index(idx)))
        .map(|index| (index.name.clone(), index)).collect();
    // Fora do filtro as linhas podem repetir a chave, e o índice guarda todas.
    let filtered: BTreeSet<String> = cat.list_databases().iter().flat_map(|d| cat.all_tables_in_db(&d.name))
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

// ponytail: marca do processo, nunca desligada; após DROP TYPE só perde o atalho até reiniciar.
static HAS_CLR_TYPES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `false` garante que nenhum catálogo do processo tem tipo CLR; `true` pode sobrar.
pub fn has_clr_types() -> bool {
    HAS_CLR_TYPES.load(std::sync::atomic::Ordering::Relaxed)
}

pub struct CatalogManager {
    data_dir: PathBuf,
    // Ver `plan_table_change`.
    planning: bool,
    current_db: String,
    databases: HashMap<String, DatabaseMeta>,
    tables: HashMap<String, TableMeta>,
    pending_storage_drops: BTreeSet<String>,
    server_features: BTreeSet<String>,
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
    raft_counters: BTreeMap<CounterKey, CounterChange>,
    availability_group: Option<AvailabilityGroupMeta>,
    pending_counters: BTreeMap<CounterKey, CounterChange>,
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
    /// `None` consulta a pasta inteira; `Some` limita ao banco indicado.
    pub fn has_new_features(&self, database: Option<&str>) -> bool {
        (database.is_none() && (!self.server_features.is_empty() || self.storage.has_free_pages())) || self.databases.values().any(|db| {
            let belongs = |name: &str| name.eq_ignore_ascii_case(&db.name);
            database.is_none_or(belongs) && has_new_features(
                db, self.all_tables_in_db(&db.name),
                self.procedures.values().filter(|p| belongs(&p.database)),
                self.functions.values().filter(|f| belongs(&f.database)),
                self.triggers.values().filter(|t| belongs(&t.database)),
            )
        })
    }

    /// Registrar antes de gravar permissões ou confiança, enquanto a trava do catálogo estiver presa.
    /// Remover só depois da exclusão durável do último registro da classe.
    pub fn set_server_feature(&mut self, feature: &str, present: bool) -> CasResult<()> {
        if present == self.server_features.contains(feature) {
            return Ok(());
        }
        if present {
            self.storage.ensure_new_format()?;
            self.server_features.insert(feature.to_owned());
        } else {
            self.server_features.remove(feature);
        }
        if let Err(error) = self.persist_identity() {
            if present { self.server_features.remove(feature); }
            else { self.server_features.insert(feature.to_owned()); }
            return Err(error);
        }
        Ok(())
    }

    pub fn can_clear_new_format(&self) -> bool {
        self.storage.is_new_format() && !self.has_new_features(None) && self.pending_storage_drops.is_empty()
    }

    pub fn reusable_table_keys(&self) -> BTreeSet<String> {
        self.tables.values().filter(|table| table.internal || table.queue.is_some())
            .map(|table| table.storage_key.clone()).collect()
    }

    /// Gravar a ausência dos objetos com troca durável antes de publicar o catálogo sem marca.
    pub fn clear_new_format_after_full_cut(&mut self) -> CasResult<()> {
        if self.can_clear_new_format() {
            self.persist_identity()?;
            self.storage.clear_new_format_after_full_cut()?;
        }
        Ok(())
    }

    /// A troca do WAL só pode esquecer DDL que já esteja durável no catálogo.
    pub fn flush_catalog_before_wal_cut(&mut self) -> CasResult<()> {
        if self.storage.is_new_format() {
            self.persist_identity()?;
        }
        Ok(())
    }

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
        let path = data_dir.join("indexes.json");
        if path.try_exists()? {
            let file: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
            if file["indexes"].as_object().map(|m| m.len()) != Some(catalog.storage.list_indexes().len()) {
                return Err(CasError::Storage("Catálogo inválido no RESTORE: indexes.json".into()));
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
            server_features: cf.server_features,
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
            raft_counters: cf.raft_counters.into_iter().map(|counter| (counter.key, counter)).collect(),
            availability_group: cf.availability_group,
            pending_counters: BTreeMap::new(),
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
            mgr.insert_user_type(key, ut);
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

    pub fn alloc_object_id(&mut self) -> i32 {
        let id = self.next_object_id;
        self.next_object_id += 1;
        if cassql_core::det::is_raft_sql_v3() { self.catalog_dirty = true; }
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
            || self.get_clr_aggregate(db, schema, name).is_some()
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
                if let ConstraintKind::ForeignKey { ref_schema, ref_table, ref_columns, .. } = &c.kind {
                    if let Some(target) = self.get_table_in_db(db, ref_schema, ref_table) {
                        target.ensure_user_writable()?;
                        check_fk_index(target, ref_columns)?;
                    }
                }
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
        self.create_database_impl(name, collation, recovery_model, compatibility_level, false)
    }

    pub fn create_ledger_database(&mut self, name: &str, collation: Option<&str>) -> CasResult<DatabaseMeta> {
        self.create_database_impl(name, collation, None, None, true)
    }

    fn create_database_impl(
        &mut self, name: &str, collation: Option<&str>, recovery_model: Option<RecoveryModel>,
        compatibility_level: Option<u8>, ledger: bool,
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
        if cassql_core::det::is_raft_sql_v3() { self.catalog_dirty = true; }
        let mut meta = DatabaseMeta::new(
            db_id,
            trimmed,
            recovery_model.unwrap_or(RecoveryModel::Full),
            compatibility_level.unwrap_or(DEFAULT_COMPATIBILITY_LEVEL),
            collation.unwrap_or(DEFAULT_COLLATION),
            false,
            now_epoch_ms(),
        );
        if !cassql_core::det::is_active() || cassql_core::det::is_raft_sql_v2() {
            meta.broker = Some(Box::new(BrokerMeta::new_local()));
        }
        if ledger {
            self.storage.ensure_new_format()?;
            meta.ledger = Some(Box::new(DatabaseLedgerMeta { enabled: true, previous_names: Vec::new() }));
        }
        self.databases.insert(key.clone(), meta.clone());
        if let Err(error) = self.persist() {
            self.databases.remove(&key);
            return Err(error);
        }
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
        if cassql_core::det::is_raft_sql_v3() && !self.pending_storage_drops.is_empty() {
            return Err(CasError::Storage("Remoção de armazenamento incompleta no DROP DATABASE Raft.".into()));
        }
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
            let mut indexes = self.storage.list_table_indexes(key);
            if cassql_core::det::is_raft_sql_v3() { indexes.sort_by(|left, right| left.name.cmp(&right.name)); }
            for index in indexes {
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

    pub fn utf8_databases(&self) -> Vec<String> {
        self.databases.values().filter(|db| cassql_types::Collation::uses_utf8(&db.collation_name))
            .map(|db| db.name.clone()).collect()
    }

    pub fn get_clr_aggregate(&self, db: &str, schema: &str, name: &str) -> Option<&ClrAggregateMeta> {
        self.get_database(db)?.clr_aggregates.iter().find(|aggregate| aggregate.schema.eq_ignore_ascii_case(schema)
            && aggregate.name.eq_ignore_ascii_case(name))
    }

    pub fn clr_aggregate_names(&self) -> HashSet<(String, String, String)> {
        self.databases.values().flat_map(|database| database.clr_aggregates.iter().map(|aggregate| {
            (database.name.to_ascii_lowercase(), aggregate.schema.to_ascii_lowercase(), aggregate.name.to_ascii_lowercase())
        })).collect()
    }

    /// No executor, registrar a parte alterada com `ddl_capture_database_features` antes da gravação.
    pub fn update_database_features(&mut self, db: &str, update: impl FnOnce(&mut DatabaseMeta) -> CasResult<()>) -> CasResult<()> {
        let key = Self::db_key(db);
        let database = self.databases.get(&key).ok_or_else(|| CasError::NotFound(db.to_owned()))?;
        let mut next = database.clone();
        update(&mut next)?;
        let has_features = has_new_features(&next, std::iter::empty(), std::iter::empty(), std::iter::empty(), std::iter::empty());
        if has_features {
            self.storage.ensure_new_format()?;
        }
        let previous = DatabaseFeatures::capture(database);
        DatabaseFeatures::capture(&next).restore(self.databases.get_mut(&key).unwrap());
        if let Err(error) = self.persist() {
            previous.restore(self.databases.get_mut(&key).unwrap());
            return Err(error);
        }
        Ok(())
    }

    pub fn database_exists(&self, name: &str) -> bool {
        self.databases.contains_key(&Self::db_key(name))
    }

    pub fn check_broker_guid(&self, database: &str, guid: uuid::Uuid) -> CasResult<()> {
        if !guid.is_nil() && self.databases.values().any(|db| !db.name.eq_ignore_ascii_case(database)
            && db.broker.as_ref().is_some_and(|broker| broker.enabled && broker.guid == guid)) {
            return Err(CasError::Sql { number: 9772, message: format!("O Service Broker de '{database}' não pode ser ligado: outro banco ativo usa o mesmo GUID.") });
        }
        Ok(())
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

        let has_ledger_tables = self.all_tables_in_db(&old_canon).any(|table| table.ledger.is_some());
        let mut meta = self.databases.remove(&old_key).expect("checked above");
        if has_ledger_tables && meta.ledger.is_none() {
            meta.ledger = Some(Box::new(DatabaseLedgerMeta { enabled: false, previous_names: Vec::new() }));
        }
        meta.remember_ledger_name(&new_name);
        meta.name = new_name.clone();
        for s in &mut meta.schemas {
            s.database = new_name.clone();
        }
        self.databases.insert(new_key, meta.clone());

        let belongs = |db: &str| db.eq_ignore_ascii_case(&old_canon);
        let rename_clr_columns = |columns: &mut [ColumnMeta]| {
            for col in columns.iter_mut().filter_map(|col| col.clr_type.as_mut()).filter(|ty| belongs(&ty.database)) {
                col.database.clone_from(&new_name);
            }
        };
        let tables = std::mem::take(&mut self.tables);
        for (k, mut t) in tables {
            rename_clr_columns(&mut t.columns);
            if let Some(activation) = t.queue.as_mut().and_then(|queue| queue.activation.as_mut()) {
                if activation.procedure_database.as_deref().is_some_and(belongs) {
                    activation.procedure_database = Some(new_name.clone());
                }
            }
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
        for view in self.views.values_mut() { rename_clr_columns(&mut view.columns); }
        rekey!(procedures);
        rekey!(functions);
        rekey!(triggers);
        rekey!(sequences);
        rekey!(synonyms);
        rekey!(user_types); // CAT2
        for ty in self.user_types.values_mut() { rename_clr_columns(&mut ty.columns); }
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
        self.create_schema_owned(db, name, 1)
    }

    pub fn create_schema_owned(&mut self, db: &str, name: &str, principal_id: i32) -> CasResult<SchemaMeta> {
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
        let dropped = FIXED_ROLE_SCHEMAS.iter()
            .find(|(id, fixed)| fixed.eq_ignore_ascii_case(trimmed) && db_meta.dropped_fixed_schemas.contains(id));
        let schema_id = if let Some(&(id, _)) = dropped {
            db_meta.dropped_fixed_schemas.retain(|x| *x != id);
            id
        } else {
            db_meta.next_schema_id += 1;
            db_meta.next_schema_id - 1
        };
        let sm = SchemaMeta {
            schema_id,
            database: db_meta.name.clone(),
            name: trimmed.to_string(),
            principal_id,
        };
        db_meta.schemas.push(sm.clone());
        self.persist()?;
        Ok(sm)
    }

    pub fn set_schema_owner(&mut self, db: &str, name: &str, principal_id: i32) -> CasResult<()> {
        if let Some(schema) = self.databases.get_mut(&Self::db_key(db))
            .and_then(|d| d.schemas.iter_mut().find(|s| s.name.eq_ignore_ascii_case(name)))
        {
            schema.principal_id = principal_id;
        }
        self.persist()
    }

    pub fn drop_schema(&mut self, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_schema_in_db(&db, name)
    }

    pub fn drop_schema_in_db(&mut self, db: &str, name: &str) -> CasResult<()> {
        if matches!(name.to_ascii_lowercase().as_str(), "dbo" | "guest") {
            return Err(CasError::Sql {
                number: 15150,
                message: format!("Cannot drop the schema '{}'.", name),
            });
        }
        if matches!(name.to_ascii_lowercase().as_str(), "sys" | "information_schema") {
            return Err(CasError::Sql {
                number: 15151,
                message: format!("Cannot drop built-in schema '{}'.", name),
            });
        }
        let has_objects = self.get_database(db).is_some_and(|database| database.clr_aggregates.iter().any(|aggregate| aggregate.schema.eq_ignore_ascii_case(name))) || self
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
                .any(|s| s.database.eq_ignore_ascii_case(db) && s.schema.eq_ignore_ascii_case(name))
            || self
                .user_types
                .values()
                .any(|t| t.database.eq_ignore_ascii_case(db) && t.schema.eq_ignore_ascii_case(name));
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
        let removed = db_meta.schemas.remove(pos);
        if FIXED_ROLE_SCHEMAS.iter().any(|(id, fixed)| *id == removed.schema_id && removed.name.eq_ignore_ascii_case(fixed)) {
            db_meta.dropped_fixed_schemas.push(removed.schema_id);
        }
        let properties = self.extended_properties.clone();
        self.forget_properties(db, 3, removed.schema_id);
        self.persist_drop(properties, |catalog| {
            if let Some(database) = catalog.databases.get_mut(&db_key) {
                database.dropped_fixed_schemas.retain(|id| *id != removed.schema_id);
                database.schemas.insert(pos, removed);
            }
        })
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
        columns: Vec<ColumnMeta>,
        extra_constraints: Vec<ConstraintMeta>,
        before_storage: impl FnOnce(&str) -> CasResult<()>,
    ) -> CasResult<TableMeta> {
        self.create_table_impl(db, schema, name, columns, extra_constraints, false, None, before_storage)
    }

    pub fn create_queue(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        columns: Vec<ColumnMeta>,
        queue: QueueMeta,
        before_storage: impl FnOnce(&str) -> CasResult<()>,
    ) -> CasResult<TableMeta> {
        self.storage.ensure_new_format()?;
        self.create_table_impl(db, schema, name, columns, Vec::new(), false, Some(Box::new(queue)), before_storage)
    }

    pub fn create_internal_table(
        &mut self,
        db: &str,
        name: &str,
        columns: Vec<ColumnMeta>,
        before_storage: impl FnOnce(&str) -> CasResult<()>,
    ) -> CasResult<TableMeta> {
        self.storage.ensure_new_format()?;
        self.create_table_impl(db, "sys", name, columns, Vec::new(), true, None, before_storage)
    }

    pub fn get_internal_table(&self, db: &str, name: &str) -> Option<&TableMeta> {
        self.get_table_in_db(db, "sys", name).filter(|table| table.internal)
    }

    pub fn drop_internal_table(&mut self, db: &str, name: &str) -> CasResult<()> {
        if self.get_internal_table(db, name).is_none() {
            return Err(CasError::NotFound(format!("{db}.sys.{name}")));
        }
        self.drop_table_impl(db, "sys", name, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_table_impl(
        &mut self,
        db: &str,
        schema: &str,
        name: &str,
        mut columns: Vec<ColumnMeta>,
        extra_constraints: Vec<ConstraintMeta>,
        internal: bool,
        queue: Option<Box<QueueMeta>>,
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
            queue,
            ledger: None,
            internal,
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
        if let Some(table) = self.get_table_in_db(db, schema, name).filter(|table| table.internal) {
            table.ensure_user_writable()?;
        }
        self.drop_table_impl(db, schema, name, false)
    }

    /// Recuperação de CREATE TABLE sem COMMIT, inclusive de históricos Ledger internos ao motor.
    pub fn undo_create_table(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        self.drop_table_impl(db, schema, name, true)
    }

    fn drop_table_impl(&mut self, db: &str, schema: &str, name: &str, undo: bool) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        if self.tables.get(&key).is_some_and(|table| table.partition_map.is_some()) {
            return Err(CasError::Invalid("A tabela particionada não pode ser removida localmente".into()));
        }
        if let Some(removed) = self.tables.remove(&key) {
            let triggers = self.triggers.clone();
            let properties = self.extended_properties.clone();
            for id in triggers.values().filter(|tr| Self::trigger_on(tr, &removed)).map(|tr| tr.object_id)
                .chain(removed.constraints.iter().map(|c| c.object_id)).chain([removed.object_id]) {
                self.forget_properties(&removed.database, 1, id);
            }
            // Also drop triggers attached to this table
            self.triggers.retain(|_, tr| {
                !(tr.database.eq_ignore_ascii_case(&removed.database)
                    && tr.table_schema.eq_ignore_ascii_case(&removed.schema)
                    && tr.table_name.eq_ignore_ascii_case(&removed.name))
            });
            // Antes de apagar as linhas: uma queda no meio não pode deixar a tabela no catálogo e já vazia.
            if let Err(error) = self.persist() {
                self.triggers = triggers;
                self.extended_properties = properties;
                self.tables.insert(key, removed);
                return Err(error);
            }
            if let Err(error) = self.storage.drop_table(&removed.storage_key) {
                if cassql_core::det::is_raft_sql_v3() || removed.queue.is_some() && (!undo || self.storage.ensure_writable().is_err()) {
                    return Err(error);
                }
                tracing::warn!(%error, table = %removed.storage_key, "Falha ao remover armazenamento de tabela excluída");
            }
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
        let mut out: Vec<TableMeta> = self.tables_in_db(db)
            .filter(|t| schema.is_none_or(|s| t.schema.eq_ignore_ascii_case(s)))
            .cloned()
            .collect();
        out.sort_by_key(|t| t.object_id);
        out
    }

    /// Como `list_tables_in_db`, sem ordem e sem copiar as tabelas.
    pub fn tables_in_db<'a>(&'a self, db: &'a str) -> impl Iterator<Item = &'a TableMeta> {
        self.all_tables_in_db(db).filter(|t| !t.internal && t.queue.is_none())
    }

    pub fn all_tables_in_db<'a>(&'a self, db: &'a str) -> impl Iterator<Item = &'a TableMeta> {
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

    /// Transfers a schema-scoped object (table, view, procedure, function, sequence, synonym; or user type, with `is_type`)
    /// from `obj_schema` to `target_schema` within `db` (`ALTER SCHEMA <target> TRANSFER <obj>`).
    pub fn transfer_object_schema_in_db(
        &mut self,
        db: &str,
        target_schema: &str,
        obj_schema: &str,
        obj_name: &str,
        is_type: bool,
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

        let not_found = || CasError::Sql {
            number: 15151,
            message: format!("Cannot find the object '{obj_name}', because it does not exist or you do not have permission."),
        };
        if is_type {
            let mut moved = self.user_types.get(&old_key).cloned().ok_or_else(not_found)?;
            if moved.schema.eq_ignore_ascii_case(&target_canon) {
                return Ok(());
            }
            let new_key = Self::obj_key(&moved.database, &target_canon, &moved.name);
            if self.user_types.contains_key(&new_key) {
                return Err(in_use());
            }
            // A coluna e a rotina guardam o nome do tipo C#.
            if moved.clr.is_some() && self.clr_type_in_use(db, obj_schema, obj_name) {
                return Err(CasError::Sql {
                    number: 3732,
                    message: format!("Cannot transfer type '{obj_name}' because it is currently in use."),
                });
            }
            self.user_types.remove(&old_key);
            moved.schema = target_canon;
            self.user_types.insert(new_key, moved);
            return self.persist();
        }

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

        if let Some(mut view) = self.views.get(&old_key).cloned() {
            if view.schema.eq_ignore_ascii_case(&target_canon) {
                return Ok(());
            }
            if taken {
                return Err(in_use());
            }
            view.schema = target_canon;
            return self.move_view(old_key, view);
        }

        // Helper macro for transferring non-table schema-scoped objects
        macro_rules! transfer_map {
            ($map:ident) => {
                if let Some(cur) = self.$map.get(&old_key).cloned() {
                    if cur.schema.eq_ignore_ascii_case(&target_canon) {
                        return Ok(());
                    }
                    let new_key = Self::obj_key(&cur.database, &target_canon, &cur.name);
                    if self.$map.contains_key(&new_key) || taken {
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

        transfer_map!(procedures);
        transfer_map!(functions);
        transfer_map!(sequences);
        transfer_map!(synonyms);

        Err(not_found())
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
        let (database, object_id) = (tbl.database.clone(), tbl.object_id);
        self.drop_column_properties(&database, object_id, pos);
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
        target.user_type = column.user_type;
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
        let next_object_id = self.next_object_id;
        let properties = self.extended_properties.clone();
        self.planning = true;
        let planned = change(self);
        self.planning = false;
        self.catalog_dirty = catalog_dirty || cassql_core::det::is_raft_sql_v3() && self.next_object_id != next_object_id;
        self.extended_properties = properties;
        self.tables.insert(Self::obj_key(&table.database, &table.schema, &table.name), table.clone());
        planned
    }

    /// Com `true`, o que mudar fica só na memória; `false` grava tudo de uma vez.
    pub fn hold_persist(&mut self, hold: bool) -> CasResult<()> {
        self.planning = hold;
        self.persist()
    }

    /// Grava um DROP; se falhar, o objeto e as propriedades voltam para a memória.
    fn persist_drop(&mut self, properties: Vec<ExtendedPropertyMeta>, undo: impl FnOnce(&mut Self)) -> CasResult<()> {
        let saved = self.persist();
        if saved.is_err() {
            self.extended_properties = properties;
            undo(self);
        }
        saved
    }

    pub fn replace_table(&mut self, table: TableMeta) -> CasResult<()> {
        self.replace_table_with_dropped_columns(table, std::iter::empty())
    }

    pub fn replace_table_with_dropped_columns(&mut self, table: TableMeta, drops: impl Iterator<Item = usize>) -> CasResult<()> {
        if table.internal || table.queue.is_some() || table.ledger.is_some() || table.indexes.iter().any(|index| index.is_disabled) {
            self.storage.ensure_new_format()?;
        }
        let mut drops = drops.peekable();
        let key = Self::obj_key(&table.database, &table.schema, &table.name);
        let gone: Vec<i32> = self.tables.get(&key).iter().flat_map(|old| &old.constraints).map(|c| c.object_id)
            .filter(|id| table.constraints.iter().all(|c| c.object_id != *id)).collect();
        let properties = (drops.peek().is_some() || !gone.is_empty()).then(|| self.extended_properties.clone());
        for id in gone {
            self.forget_properties(&table.database, 1, id);
        }
        for index in drops {
            self.drop_column_properties(&table.database, table.object_id, index);
        }
        let old = self.tables.insert(key.clone(), table);
        if let Err(error) = self.persist() {
            if let Some(properties) = properties {
                self.extended_properties = properties;
            }
            if let Some(old) = old {
                self.tables.insert(key, old);
            } else {
                self.tables.remove(&key);
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn replace_ledger_columns(&mut self, table: TableMeta) -> CasResult<()> {
        self.update_heap_columns(&table)?;
        self.replace_table(table)
    }

    fn update_heap_columns(&mut self, table: &TableMeta) -> CasResult<()> {
        self.storage.replace_table_columns(&table.storage_key, table.columns.iter().map(|col| ColumnDef {
            name: col.name.clone(), type_name: col.type_name.clone(), nullable: col.nullable,
        }).collect())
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
        let pending = self.pending_counters.get(&CounterKey { database_id: table_id.0, object_id: table_id.1, kind: CounterKind::Identity })
            .filter(|_| det::captures_raft_v4_counters());
        let (current, generated) = pending.map_or((col.identity_current, col.identity_has_generated), |counter| (counter.value, counter.generated));
        let next_val = if generated {
            current.checked_add(col.identity_increment).ok_or_else(identity_overflow)?
        } else {
            col.identity_seed
        };
        self.advance_identity(&key, table_id, at, next_val, false)?;
        Ok(next_val)
    }

    pub fn raft_identity_key(&self, db: &str, schema: &str, table: &str) -> CasResult<(CounterKey, i64, i64)> {
        let key = Self::obj_key(db, schema, table);
        let (id, at) = self.identity_column(db, &key)?;
        let col = &self.tables[&key].columns[at];
        Ok((CounterKey { database_id: id.0, object_id: id.1, kind: CounterKind::Identity }, col.identity_seed, col.identity_increment))
    }

    /// Valor entregue no líder que ainda não voltou pelo log.
    pub fn pending_raft_counter(&self, key: CounterKey) -> Option<(i64, bool)> {
        self.pending_counters.get(&key).map(|counter| (counter.value, counter.generated))
    }

    /// Próxima ordem do contador, sem reservar: uma proposta recusada não deixa rastro.
    pub fn next_raft_counter(&self, key: CounterKey, value: i64, generated: bool, modified_at_ms: Option<i64>) -> CasResult<CounterChange> {
        let order = self.pending_counters.get(&key).or_else(|| self.raft_counters.get(&key)).map_or(0, |counter| counter.order)
            .checked_add(1).ok_or_else(|| CasError::Storage("Ordem de contador SQL Raft esgotada.".into()))?;
        Ok(CounterChange { key, order, value, generated, modified_at_ms })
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
        if let Some(meta) = self.tables.get(&key) { meta.ensure_user_writable()?; }
        let (table_id, at) = self.identity_column(db, &key)?;
        self.advance_identity(&key, table_id, at, new_reseed_value, true)
    }

    /// IDENTITY_INSERT passou do contador. PERF: usa a reserva do INSERT comum, sem regravar o catálogo a cada linha.
    pub fn raise_identity(&mut self, db: &str, schema: &str, table: &str, value: i64) -> CasResult<()> {
        let key = Self::obj_key(db, schema, table);
        if let Some(meta) = self.tables.get(&key) { meta.ensure_user_writable()?; }
        let (table_id, at) = self.identity_column(db, &key)?;
        let reseed = !self.tables[&key].columns[at].identity_has_generated;
        self.advance_identity(&key, table_id, at, value, reseed)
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
        if det::captures_raft_v4_counters() || det::is_raft_sql_v4_command() || cassql_core::det::is_raft_sql_v2() {
            // O snapshot e o replay partem do valor exato; um nó que reabre não pode pular uma reserva local.
            return self.store_identity(key, table_id, at, value, true, None);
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
        if det::captures_raft_v4_counters() || det::is_raft_sql_v4_command() {
            let key = CounterKey { database_id: table_id.0, object_id: table_id.1, kind: CounterKind::Identity };
            return self.record_counter(key, value, generated, None);
        }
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

    fn record_counter(&mut self, key: CounterKey, value: i64, generated: bool, modified_at_ms: Option<i64>) -> CasResult<()> {
        if det::captures_raft_v4_counters() {
            let counter = self.next_raft_counter(key, value, generated, modified_at_ms)?;
            self.pending_counters.insert(key, counter);
            det::record_raft_v4_counter(counter);
            return Ok(());
        }
        // A pendência só existe no líder. Um comando replicado precisa dar a mesma ordem em todos os nós.
        self.pending_counters.remove(&key);
        let mut counter = self.next_raft_counter(key, value, generated, modified_at_ms)?;
        // O salto deixa para trás o consumo de transação desfeita que ainda está a caminho do log.
        // ponytail: supõe menos de 2^32 valores entregues e não confirmados por contador; acima disso, drene antes do comando.
        counter.order = counter.order.checked_add(1 << 32).ok_or_else(|| CasError::Storage("Ordem de contador SQL Raft esgotada.".into()))?;
        self.apply_raft_counters(&[counter])
    }

    pub fn clear_pending_raft_counters(&mut self) { self.pending_counters.clear(); }

    pub fn raft_counter_exists(&self, key: CounterKey) -> bool {
        self.databases.values().find(|db| db.database_id == key.database_id).is_some_and(|db| match key.kind {
            CounterKind::Identity => self.tables.values().any(|table| {
                table.database == db.name && table.object_id == key.object_id && table.columns.iter().any(|col| col.is_identity)
            }),
            CounterKind::Sequence => self.sequences.values().any(|sequence| {
                sequence.database == db.name && sequence.object_id == key.object_id
            }),
        })
    }

    pub fn validate_raft_counters(&self, counters: &[CounterChange]) -> CasResult<()> {
        for counter in counters {
            if counter.order == 0 || counter.modified_at_ms.is_some() != (counter.key.kind == CounterKind::Sequence)
                || !self.raft_counter_exists(counter.key) {
                return Err(CasError::Storage("Contador SQL Raft V4 não corresponde ao catálogo.".into()));
            }
        }
        Ok(())
    }

    pub fn apply_raft_counters(&mut self, counters: &[CounterChange]) -> CasResult<()> {
        self.validate_raft_counters(counters)?;
        let mut changed = false;
        for &counter in counters {
            let key = counter.key;
            if !counter.is_newer_than(self.raft_counters.get(&key).map_or(0, |previous| previous.order)) { continue; }
            let db = self.databases.values().find(|db| db.database_id == key.database_id).unwrap();
            match key.kind {
                CounterKind::Identity => {
                    let table = self.tables.values_mut().find(|table| table.database == db.name && table.object_id == key.object_id).unwrap();
                    let col = table.columns.iter_mut().find(|col| col.is_identity).unwrap();
                    (col.identity_current, col.identity_has_generated) = (counter.value, counter.generated);
                    self.identity_reserved.remove(&(key.database_id, key.object_id));
                }
                CounterKind::Sequence => {
                    let sequence = self.sequences.values_mut().find(|seq| seq.database == db.name && seq.object_id == key.object_id).unwrap();
                    (sequence.current_value, sequence.has_generated) = (counter.value, counter.generated);
                    sequence.modified_at_ms = counter.modified_at_ms.unwrap();
                }
            }
            self.raft_counters.insert(key, counter);
            if self.pending_counters.get(&key).is_some_and(|pending| pending.order <= counter.order) { self.pending_counters.remove(&key); }
            changed = true;
        }
        if changed { self.persist_identity()?; }
        Ok(())
    }

    pub fn availability_group(&self) -> Option<&AvailabilityGroupMeta> { self.availability_group.as_ref() }

    /// Só o aplicador de uma entrada confirmada chama este caminho.
    pub fn set_availability_group(&mut self, next: Option<AvailabilityGroupMeta>) -> CasResult<()> {
        let previous = std::mem::replace(&mut self.availability_group, next);
        self.persist_identity().inspect_err(|_| self.availability_group = previous)
    }

    pub fn raft_counter_order(&self, key: CounterKey) -> u64 { self.raft_counters.get(&key).map_or(0, |counter| counter.order) }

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
            ref ref_columns,
            ..
        } = constraint.kind
        {
            if let Some(target) = self.get_table_in_db(&db_canon, ref_schema, ref_table) {
                target.ensure_user_writable()?;
                check_fk_index(target, ref_columns)?;
            } else {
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

    /// `sp_rename`: troca o nome sem DROP e ADD, que perderiam o `object_id`, as propriedades e a definição do índice.
    pub fn rename_constraint_in_db(&mut self, db: &str, schema: &str, table: &str, old: &str, new: &str) -> CasResult<()> {
        // Trocar só maiúsculas não esbarra no próprio nome.
        let new = if old.eq_ignore_ascii_case(new) {
            new.to_string()
        } else {
            self.constraint_name(db, schema, new, false, &HashSet::new())?
        };
        let tbl = self
            .tables
            .get_mut(&Self::obj_key(db, schema, table))
            .ok_or_else(|| CasError::NotFound(format!("table '{}.{}'", schema, table)))?;
        let constraint = tbl
            .constraints
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(old))
            .ok_or_else(|| CasError::Sql { number: 3728, message: format!("'{}' is not a constraint.", old) })?;
        if tbl.partition_map.is_some() && matches!(constraint.kind, ConstraintKind::PrimaryKey { .. }) {
            return Err(CasError::Invalid("A chave primária da tabela particionada não pode ser removida localmente".into()));
        }
        if matches!(constraint.kind, ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. }) {
            for index in tbl.indexes.iter_mut().filter(|i| i.name.eq_ignore_ascii_case(old)) {
                index.name = new.clone();
            }
        }
        constraint.name = new;
        constraint.is_system_named = false;
        tbl.modified_at_ms = now_epoch_ms();
        self.persist()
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
        let gone = removed.object_id;
        match removed.kind {
            ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } => {
                if let ConstraintKind::PrimaryKey { columns, .. } = &removed.kind {
                    for col in &mut tbl.columns {
                        if columns.iter().any(|name| col.name.eq_ignore_ascii_case(name)) {
                            col.is_pk = false;
                        }
                    }
                }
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
        let properties = self.extended_properties.clone();
        self.forget_properties(db, 1, gone);
        let saved = self.persist();
        if saved.is_err() {
            self.extended_properties = properties;
        }
        saved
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
        let removed = tbl.indexes.remove(pos);
        let modified_at_ms = std::mem::replace(&mut tbl.modified_at_ms, now_epoch_ms());
        self.persist().inspect_err(|_| {
            if let Some(tbl) = self.tables.get_mut(&key) {
                tbl.indexes.insert(pos, removed);
                tbl.modified_at_ms = modified_at_ms;
            }
        })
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
            source_sql: None,
            columns,
            is_schema_bound: false,
            created_at_ms: now,
            modified_at_ms: now,
        };
        // Catálogos antigos podiam deixar gatilhos no nome de uma visão excluída.
        let (triggers, properties) = self.remove_target_triggers(&db_canon, &schema_canon, name);
        let key = Self::obj_key(&db_canon, &schema_canon, name);
        self.views.insert(key.clone(), meta.clone());
        if let Err(error) = self.persist() {
            self.views.remove(&key);
            self.triggers.extend(triggers);
            self.extended_properties.extend(properties);
            return Err(error);
        }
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
        view.source_sql = None;
        if let Some(cols) = columns {
            view.columns = cols;
        }
        view.modified_at_ms = now_epoch_ms();
        let cloned = view.clone();
        self.persist()?;
        Ok(cloned)
    }

    pub fn set_view_source(&mut self, db: &str, schema: &str, name: &str, source: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        let view = self.views.get_mut(&key).ok_or_else(|| CasError::NotFound(format!("view '{schema}.{name}'")))?;
        view.source_sql = Some(source.to_string());
        self.persist()
    }

    pub fn drop_view(&mut self, schema: &str, name: &str) -> CasResult<()> {
        let db = self.current_db.clone();
        self.drop_view_in_db(&db, schema, name)
    }

    pub fn drop_view_in_db(&mut self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        let key = Self::obj_key(db, schema, name);
        let removed = self.views
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("view '{}.{}'", schema, name)))?;
        let (triggers, mut properties) = self.remove_target_triggers(&removed.database, &removed.schema, &removed.name);
        properties.extend(self.take_object_properties(&removed.database, removed.object_id));
        if let Err(error) = self.persist() {
            self.views.insert(key, removed);
            self.triggers.extend(triggers);
            self.extended_properties.extend(properties);
            return Err(error);
        }
        Ok(())
    }

    fn remove_target_triggers(&mut self, db: &str, schema: &str, name: &str) -> (Vec<(String, TriggerMeta)>, Vec<ExtendedPropertyMeta>) {
        let keys: Vec<_> = self.triggers.iter().filter(|(_, tr)| Self::trigger_target(tr, db, schema, name))
            .map(|(key, _)| key.clone()).collect();
        let mut properties = Vec::new();
        let triggers = keys.into_iter().map(|key| {
            let trigger = self.triggers.remove(&key).unwrap();
            properties.extend(self.take_object_properties(db, trigger.object_id));
            (key, trigger)
        }).collect();
        (triggers, properties)
    }

    fn take_object_properties(&mut self, db: &str, id: i32) -> Vec<ExtendedPropertyMeta> {
        self.extended_properties.extract_if(.., |p| p.class == 1 && p.major_id == id && p.database.eq_ignore_ascii_case(db)).collect()
    }

    pub fn get_view(&self, schema: &str, name: &str) -> Option<&ViewMeta> {
        self.get_view_in_db(&self.current_db, schema, name)
    }

    pub fn get_view_in_db(&self, db: &str, schema: &str, name: &str) -> Option<&ViewMeta> {
        self.views.get(&Self::obj_key(db, schema, name))
    }

    pub fn rename_ledger_view(&mut self, db: &str, schema: &str, old: &str, new: &str) -> CasResult<()> {
        let old_key = Self::obj_key(db, schema, old);
        let new_key = Self::obj_key(db, schema, new);
        if old_key != new_key && self.object_name_taken(db, schema, new) {
            return Err(CasError::Sql { number: 2714, message: format!("Objeto '{new}' já existe.") });
        }
        let view = self.views.get(&old_key).ok_or_else(|| CasError::NotFound(old.into()))?;
        self.rename_view(old_key, new, view.clone())
    }

    fn rename_view(&mut self, old_key: String, new: &str, mut view: ViewMeta) -> CasResult<()> {
        view.name = new.into();
        view.modified_at_ms = now_epoch_ms();
        self.move_view(old_key, view)
    }

    fn move_view(&mut self, old_key: String, view: ViewMeta) -> CasResult<()> {
        let before = self.views.remove(&old_key).unwrap();
        let new_key = Self::obj_key(&view.database, &view.schema, &view.name);
        let mut targets = Vec::new();
        for (key, trigger) in self.triggers.iter_mut().filter(|(_, tr)| Self::trigger_target(tr, &before.database, &before.schema, &before.name)) {
            let schema = std::mem::replace(&mut trigger.table_schema, view.schema.clone());
            let name = std::mem::replace(&mut trigger.table_name, view.name.clone());
            targets.push((key.clone(), schema, name));
        }
        self.views.insert(new_key.clone(), view);
        if let Err(error) = self.persist() {
            self.views.remove(&new_key);
            self.views.insert(old_key, before);
            for (key, schema, name) in targets {
                let trigger = self.triggers.get_mut(&key).unwrap();
                trigger.table_schema = schema;
                trigger.table_name = name;
            }
            return Err(error);
        }
        Ok(())
    }

    /// Renomeia um módulo sem recriá-lo. `false` deixa o chamador procurar outro tipo de objeto.
    pub fn rename_module_in_db(&mut self, db: &str, schema: &str, old: &str, new: &str,
        rename_definition: impl FnOnce(&str) -> String,
    ) -> CasResult<bool> {
        let old_key = Self::obj_key(db, schema, old);
        let new_key = Self::obj_key(db, schema, new);
        if old_key != new_key && self.object_name_taken(db, schema, new) {
            return Err(CasError::Sql {
                number: 15335,
                message: format!("Error: The new name '{new}' is already in use as a object name and would cause a duplicate that is not permitted."),
            });
        }
        macro_rules! rename {
            ($map:ident) => {
                if let Some(mut module) = self.$map.get(&old_key).cloned() {
                    module.definition_sql = rename_definition(&module.definition_sql);
                    module.name = new.into();
                    module.modified_at_ms = now_epoch_ms();
                    let before = self.$map.remove(&old_key).unwrap();
                    self.$map.insert(new_key.clone(), module);
                    if let Err(error) = self.persist() {
                        self.$map.remove(&new_key);
                        self.$map.insert(old_key, before);
                        return Err(error);
                    }
                    return Ok(true);
                }
            };
        }
        if let Some(view) = self.views.get(&old_key) {
            if self.ledger_view_table(view).is_some() {
                return Err(CasError::Sql { number: 37389, message: format!("Não é permitido alterar a visão Ledger '{old}'.") });
            }
            // Normalmente só há o SELECT; o cabeçalho é montado a partir do catálogo.
            let mut view = view.clone();
            view.definition_sql = rename_definition(&view.definition_sql);
            self.rename_view(old_key, new, view)?;
            return Ok(true);
        }
        if self.procedures.contains_key(&old_key) {
            self.check_procedure_activation(db, schema, old)?;
        }
        rename!(procedures);
        rename!(functions);
        if let Some(table) = self.triggers.get(&old_key)
            .and_then(|trigger| self.get_table_in_db(db, &trigger.table_schema, &trigger.table_name)) {
            table.ensure_user_writable()?;
        }
        rename!(triggers);
        Ok(false)
    }

    pub fn ledger_view_table<'a>(&'a self, view: &ViewMeta) -> Option<&'a TableMeta> {
        self.tables.values().find(|table| table.database.eq_ignore_ascii_case(&view.database) &&
            table.ledger.as_ref().is_some_and(|ledger| ledger.ledger_view_id == Some(view.object_id)))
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
        if proc_meta.external.is_some() { self.storage.ensure_new_format()?; }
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
        if proc_meta.external.is_some() { self.storage.ensure_new_format()?; }
        let key = Self::obj_key(db, &proc_meta.schema, &proc_meta.name);
        let existing = self.procedures.get_mut(&key).ok_or_else(|| {
            CasError::NotFound(format!("procedure '{}.{}'", proc_meta.schema, proc_meta.name))
        })?;
        existing.params = proc_meta.params;
        existing.body_sql = proc_meta.body_sql;
        existing.definition_sql = proc_meta.definition_sql;
        existing.external = proc_meta.external;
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
        self.check_procedure_activation(db, schema, name)?;
        let key = Self::obj_key(db, schema, name);
        let removed = self.procedures
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("procedure '{}.{}'", schema, name)))?;
        let properties = self.extended_properties.clone();
        self.forget_properties(&removed.database, 1, removed.object_id);
        self.persist_drop(properties, |catalog| { catalog.procedures.insert(key, removed); })
    }

    fn check_procedure_activation(&self, db: &str, schema: &str, name: &str) -> CasResult<()> {
        if self.tables.values().any(|table| table.queue.as_ref().and_then(|queue| queue.activation.as_ref())
            .is_some_and(|activation| activation.procedure_database.as_deref().unwrap_or(&table.database).eq_ignore_ascii_case(db)
                && activation.procedure_schema.eq_ignore_ascii_case(schema) && activation.procedure_name.eq_ignore_ascii_case(name))) {
            return Err(CasError::Sql { number: 3729, message: format!("A procedure '{schema}.{name}' é usada pela ativação de uma fila.") });
        }
        Ok(())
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
        if func_meta.external.is_some() || !func_meta.return_columns.is_empty() { self.storage.ensure_new_format()?; }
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
        if func_meta.external.is_some() || !func_meta.return_columns.is_empty() { self.storage.ensure_new_format()?; }
        let key = Self::obj_key(db, &func_meta.schema, &func_meta.name);
        let existing = self.functions.get_mut(&key).ok_or_else(|| {
            CasError::NotFound(format!("function '{}.{}'", func_meta.schema, func_meta.name))
        })?;
        existing.kind = func_meta.kind;
        existing.params = func_meta.params;
        existing.return_type = func_meta.return_type;
        existing.external = func_meta.external;
        existing.return_columns = func_meta.return_columns;
        existing.null_on_null_input = func_meta.null_on_null_input;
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
        let removed = self.functions
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("function '{}.{}'", schema, name)))?;
        let properties = self.extended_properties.clone();
        self.forget_properties(&removed.database, 1, removed.object_id);
        self.persist_drop(properties, |catalog| { catalog.functions.insert(key, removed); })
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
        trig_meta: TriggerMeta,
    ) -> CasResult<TriggerMeta> {
        self.put_trigger(db, trig_meta, None)
    }

    /// `ALTER TRIGGER`: id, data de criação e estado desativado ficam. Se a nova definição for recusada, a antiga fica.
    pub fn alter_trigger_in_db(&mut self, db: &str, trig_meta: TriggerMeta) -> CasResult<TriggerMeta> {
        let key = Self::obj_key(db, &trig_meta.schema, &trig_meta.name);
        let old = self.triggers.remove(&key);
        let result = self.put_trigger(db, trig_meta, old.as_ref());
        if let (Err(_), Some(old)) = (&result, old) {
            self.triggers.insert(key, old);
        }
        result
    }

    fn put_trigger(
        &mut self,
        db: &str,
        mut trig_meta: TriggerMeta,
        old: Option<&TriggerMeta>,
    ) -> CasResult<TriggerMeta> {
        if trig_meta.external.is_some() { self.storage.ensure_new_format()?; }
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
        if let Some(table) = self.get_table_in_db(&db_canon, &trig_meta.table_schema, &trig_meta.table_name) {
            table.ensure_user_writable()?;
        }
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
        match old {
            Some(old) => {
                trig_meta.object_id = old.object_id;
                trig_meta.created_at_ms = old.created_at_ms;
                trig_meta.is_disabled = old.is_disabled;
            }
            None => {
                trig_meta.object_id = self.alloc_object_id();
                trig_meta.created_at_ms = now;
            }
        }
        trig_meta.database = db_canon.clone();
        trig_meta.schema = schema_canon.clone();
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
        let removed = self.triggers
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("trigger '{}.{}'", schema, name)))?;
        let properties = self.extended_properties.clone();
        self.forget_properties(&removed.database, 1, removed.object_id);
        self.persist_drop(properties, |catalog| { catalog.triggers.insert(key, removed); })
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
        let removed = self.sequences
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("sequence '{}.{}'", schema, name)))?;
        let properties = self.extended_properties.clone();
        self.forget_properties(&removed.database, 1, removed.object_id);
        self.persist_drop(properties, |catalog| { catalog.sequences.insert(key, removed); })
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
        let counter_key = self.get_database(db).zip(self.get_sequence_in_db(db, schema, name)).map(|(db, seq)| CounterKey {
            database_id: db.database_id, object_id: seq.object_id, kind: CounterKind::Sequence,
        });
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
        let state = (n.current_value, n.has_generated, n.modified_at_ms);
        *seq = n;
        if restart.is_some() && det::is_raft_sql_v4_command() {
            self.record_counter(counter_key.expect("sequência do catálogo"), state.0, state.1, Some(state.2))
        } else {
            self.persist()
        }
    }

    /// Único ponto de entrada de um tipo no catálogo: liga a marca lida por `has_clr_types`.
    fn insert_user_type(&mut self, key: String, ut: UserTypeMeta) {
        if ut.clr.is_some() { HAS_CLR_TYPES.store(true, std::sync::atomic::Ordering::Relaxed); }
        self.user_types.insert(key, ut);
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
        if ut.clr.is_some() { self.storage.ensure_new_format()?; }
        ut.object_id = self.alloc_object_id();
        ut.table_object_id = if ut.is_table_type { self.alloc_object_id() } else { 0 };
        ut.database = db_canon.clone();
        ut.schema = schema_canon;
        ut.created_at_ms = now_epoch_ms();
        self.insert_user_type(key, ut.clone());
        self.persist()?;
        Ok(ut)
    }

    /// Funções, procedures e agregados CLR do banco guardam o tipo como texto: `[schema.]nome`.
    fn routine_uses_type(&self, db: &str, schema: &str, name: &str) -> bool {
        let is_type = |text: &str| {
            let text = text.replace(['[', ']'], "");
            let mut parts = text.rsplit('.');
            parts.next().is_some_and(|part| part.trim().eq_ignore_ascii_case(name))
                && parts.next().map_or("dbo", str::trim).eq_ignore_ascii_case(schema)
        };
        let in_params = |params: &[ParamMeta]| params.iter().any(|param| is_type(&param.type_name));
        self.functions.values().any(|f| f.database.eq_ignore_ascii_case(db)
            && (in_params(&f.params) || is_type(&f.return_type) || f.return_columns.iter().any(|col| is_type(&col.type_name)
                || col.clr_type.as_ref().is_some_and(|ty| ty.schema.eq_ignore_ascii_case(schema) && ty.name.eq_ignore_ascii_case(name)))))
            || self.procedures.values().any(|p| p.database.eq_ignore_ascii_case(db) && in_params(&p.params))
            || self.get_database(db).is_some_and(|database| database.clr_aggregates.iter()
                .any(|aggregate| in_params(&aggregate.params) || is_type(&aggregate.return_type)))
    }

    /// Tipo C# citado por coluna, tipo de tabela ou rotina.
    fn clr_type_in_use(&self, db: &str, schema: &str, name: &str) -> bool {
        let is_it = |col: &ColumnMeta| col.clr_type.as_ref()
            .is_some_and(|ty| ty.schema.eq_ignore_ascii_case(schema) && ty.name.eq_ignore_ascii_case(name));
        self.tables.values().any(|t| t.database.eq_ignore_ascii_case(db) && t.columns.iter().any(is_it))
            || self.user_types.values().any(|other| other.columns.iter().any(|col|
                is_it(col) && col.clr_type.as_ref().is_some_and(|ty| ty.database.eq_ignore_ascii_case(db))))
            || self.routine_uses_type(db, schema, name)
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
        }) || (ut.clr.is_some() && self.clr_type_in_use(db, schema, name));
        if used {
            return Err(CasError::Sql {
                number: 3732,
                message: format!("Cannot drop type '{}' because it is currently in use.", name),
            });
        }
        let removed = self.user_types.remove(&key);
        let properties = self.extended_properties.clone();
        self.persist_drop(properties, |catalog| { catalog.user_types.extend(removed.map(|removed| (key, removed))); })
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
        let raft = det::captures_raft_v4_counters();
        let counter_key = self.get_sequence_in_db(db, schema, name).zip(self.get_database(db)).map(|(seq, db)| CounterKey {
            database_id: db.database_id, object_id: seq.object_id, kind: CounterKind::Sequence,
        });
        let pending = counter_key.and_then(|key| self.pending_counters.get(&key).copied()).filter(|_| raft);
        let seq = self
            .sequences
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("sequence '{}.{}'", schema, name)))?;
        let (initial, generated) = pending.map_or((seq.current_value, seq.has_generated), |counter| (counter.value, counter.generated));
        let val = if !generated {
            // CAT2: current_value is the next value to hand out (start_value, or the ALTER SEQUENCE ... RESTART value)
            initial
        } else {
            let candidate = initial.checked_add(seq.increment);
            if seq.increment > 0 {
                match candidate {
                    Some(v) if v <= seq.max_value => {
                        v
                    }
                    _ => {
                        if seq.is_cycling {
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
                        v
                    }
                    _ => {
                        if seq.is_cycling {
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
        let modified = now_epoch_ms();
        if raft {
            self.record_counter(counter_key.expect("sequência do catálogo"), val, true, Some(modified))?;
            return Ok(val);
        }
        seq.current_value = val;
        seq.has_generated = true;
        seq.modified_at_ms = modified;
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
        let removed = self.synonyms
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("synonym '{}.{}'", schema, name)))?;
        let properties = self.extended_properties.clone();
        self.forget_properties(&removed.database, 1, removed.object_id);
        self.persist_drop(properties, |catalog| { catalog.synonyms.insert(key, removed); })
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
        if let Some(t) = self.tables.get(&k).filter(|t| !t.internal) {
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
        if let Some(aggregate) = self.get_clr_aggregate(db, schema, name) { return Some(aggregate.object_id); }
        for tbl in self.tables.values().filter(|t| !t.internal) {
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
        if let Some(aggregate) = self.get_database(db).and_then(|database| database.clr_aggregates.iter().find(|meta| meta.object_id == object_id)) {
            return Some((aggregate.schema.clone(), aggregate.name.clone()));
        }
        for t in self.tables.values().filter(|t| !t.internal) {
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
    /// ponytail: level2 só COLUMN tem minor_id real; INDEX/TRIGGER/PARAMETER caem em minor 0 (class 1).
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
        if t2.eq_ignore_ascii_case("CONSTRAINT") {
            let constraint = n2.unwrap_or("");
            let id = self.get_table_in_db(db, schema, obj)
                .and_then(|t| t.constraints.iter().find(|c| c.name.eq_ignore_ascii_case(constraint)))
                .map(|c| c.object_id)
                .ok_or_else(|| bad(constraint))?;
            return Ok((1, id, 0));
        }
        Ok((1, oid, 0))
    }

    fn forget_properties(&mut self, db: &str, class: i32, major_id: i32) {
        self.extended_properties.retain(|p| !(p.class == class && p.major_id == major_id && p.database.eq_ignore_ascii_case(db)));
    }

    /// A coluna de índice `index` (base 0) saiu: as propriedades dela somem e as das seguintes recuam. Quem chama grava.
    fn drop_column_properties(&mut self, db: &str, object_id: i32, index: usize) {
        let gone = index as i32 + 1;
        let of_table = |p: &ExtendedPropertyMeta| p.class == 1 && p.major_id == object_id && p.database.eq_ignore_ascii_case(db);
        self.extended_properties.retain(|p| !(of_table(p) && p.minor_id == gone));
        for p in self.extended_properties.iter_mut().filter(|p| of_table(p) && p.minor_id > gone) {
            p.minor_id -= 1;
        }
    }

    fn object_alive(&self, db: &str, id: i32) -> bool {
        macro_rules! has {
            ($map:ident) => { self.$map.values().any(|o| o.object_id == id && o.database.eq_ignore_ascii_case(db)) };
        }
        has!(tables) || has!(views) || has!(procedures) || has!(functions) || has!(triggers) || has!(sequences) || has!(synonyms)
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
            tables: {
                let mut tables: Vec<_> = self.all_tables_in_db(db).cloned().collect();
                tables.sort_by_key(|t| t.object_id);
                tables
            },
            views: self.list_views_in_db(db, None),
            procedures: self.list_procedures_in_db(db, None),
            functions: self.list_functions_in_db(db, None),
            triggers: self.list_triggers_in_db(db, None),
            sequences: self.list_sequences_in_db(db, None),
            synonyms: self.list_synonyms_in_db(db, None),
            user_types: self.list_user_types_in_db(db),
            extended_properties: self.list_extended_properties(db),
            database,
        })
    }

    pub fn import_database_snapshot(
        &mut self,
        mut snapshot: DatabaseSnapshot,
        target_db_name: Option<&str>,
        replace: bool,
    ) -> CasResult<()> {
        snapshot.reset_schema_owners();
        if snapshot.tables.iter().any(|table| table.partition_map.is_some()) {
            return Err(CasError::Invalid("A importação lógica local não aceita mapas de partição de outro catálogo".into()));
        }
        if snapshot.has_new_features() {
            self.storage.ensure_new_format()?;
        }
        if snapshot.database.ledger.is_none() && snapshot.tables.iter().any(|table| table.ledger.is_some()) {
            snapshot.database.ledger = Some(Box::new(DatabaseLedgerMeta { enabled: false, previous_names: Vec::new() }));
        }
        let target_name = target_db_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| snapshot.database.name.clone());
        for column in snapshot.tables.iter_mut().flat_map(|t| &mut t.columns)
            .chain(snapshot.views.iter_mut().flat_map(|v| &mut v.columns))
            .chain(snapshot.user_types.iter_mut().flat_map(|ty| &mut ty.columns)) {
            if let Some(ty) = column.clr_type.as_mut().filter(|ty| ty.database.eq_ignore_ascii_case(&snapshot.database.name)) {
                ty.database.clone_from(&target_name);
            }
        }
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
            updated_db.remember_ledger_name(&target_name);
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
            new_db.remember_ledger_name(&target_name);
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

        // Agregados e assemblies usam o mesmo contador e mantêm o número que veio do backup.
        let clr_ids = snapshot.database.clr_aggregates.iter().map(|aggregate| aggregate.object_id)
            .chain(snapshot.database.assemblies.iter().map(|assembly| assembly.id));
        if let Some(max_id) = clr_ids.max() {
            self.next_object_id = self.next_object_id.max(max_id + 1);
        }

        // Import tables and ensure corresponding storage tables exist
        for mut tbl in snapshot.tables {
            if let Some(activation) = tbl.queue.as_mut().and_then(|queue| queue.activation.as_mut()) {
                if activation.procedure_database.as_deref().is_some_and(|db| db.eq_ignore_ascii_case(&snapshot.database.name)) {
                    activation.procedure_database = None;
                }
            }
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

        // No `REPLACE`, os tipos e as propriedades do destino saem.
        self.user_types.retain(|_, t| !t.database.eq_ignore_ascii_case(&target_name));
        self.extended_properties.retain(|p| !p.database.eq_ignore_ascii_case(&target_name));
        for mut ut in snapshot.user_types {
            ut.database = target_name.clone();
            if ut.object_id == 0 {
                ut.object_id = self.alloc_object_id();
            } else if ut.object_id >= self.next_object_id {
                self.next_object_id = ut.object_id + 1;
            }
            if ut.is_table_type && ut.table_object_id == 0 {
                ut.table_object_id = self.alloc_object_id();
            } else if ut.table_object_id >= self.next_object_id {
                self.next_object_id = ut.table_object_id + 1;
            }
            for c in &mut ut.constraints {
                c.database = target_name.clone();
                if c.object_id >= self.next_object_id {
                    self.next_object_id = c.object_id + 1;
                }
            }
            let key = Self::obj_key(&target_name, &ut.schema, &ut.name);
            self.insert_user_type(key, ut);
        }
        // `major_id`/`minor_id` continuam válidos: `object_id`, `schema_id` e a posição das colunas vêm do backup.
        self.extended_properties.extend(snapshot.extended_properties.into_iter().map(|mut p| {
            p.database = target_name.clone();
            p
        }));

        self.persist()
    }

    // RT2: snapshots granulares para DDL transacional (ROLLBACK de DROP/ALTER/CREATE ...).
    // ponytail: restaura so o objeto capturado (e os triggers da tabela); identity de tabela volta ao valor da captura.
    pub fn ddl_capture(&self, db: &str, schema: &str, name: &str) -> Vec<u8> {
        serde_json::to_vec(&self.ddl_snap(db, schema, name)).unwrap_or_default()
    }

    pub fn ddl_capture_view_move(&self, db: &str, schema: &str, name: &str) -> Vec<u8> {
        let mut snap = self.ddl_snap(db, schema, name);
        if snap.view.is_some() {
            snap.table_triggers = self.list_triggers_for_table(db, schema, name);
        }
        serde_json::to_vec(&snap).unwrap_or_default()
    }

    /// Para comando que não mexe em tabela existente (`CREATE TYPE t`, ou `CREATE VIEW t` recusado): a tabela de mesmo nome não
    /// está travada, e devolver a imagem dela desfaria o que outra sessão confirmasse.
    pub fn ddl_capture_beside_table(&self, db: &str, schema: &str, name: &str) -> Vec<u8> {
        let mut s = self.ddl_snap(db, schema, name);
        s.keep_table = s.table.take().is_some();
        s.table_triggers.clear();
        let ids = s.object_ids();
        if let Some(properties) = &mut s.properties {
            properties.retain(|p| ids.contains(&p.major_id));
        }
        serde_json::to_vec(&s).unwrap_or_default()
    }

    fn ddl_snap(&self, db: &str, schema: &str, name: &str) -> DdlSnap {
        let key = Self::obj_key(db, schema, name);
        let table = self.tables.get(&key).cloned();
        let view = self.views.get(&key).cloned();
        let table_triggers = if table.is_some() { self.list_triggers_for_table(db, schema, name) } else { Vec::new() };
        let mut snap = DdlSnap {
            db: db.to_string(),
            view,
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
            dropped_fixed_schemas: Vec::new(),
            database_features: None,
            database_feature_scope: None,
            keep_table: false,
            properties: None,
            property: None,
        };
        let mut ids = snap.object_ids();
        ids.extend(snap.table.iter().flat_map(|t| &t.constraints).map(|c| c.object_id));
        snap.properties = Some(self.extended_properties.iter()
            .filter(|p| p.class == 1 && ids.contains(&p.major_id) && p.database.eq_ignore_ascii_case(db))
            .cloned().collect());
        snap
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
            dropped_fixed_schemas: self.databases.get(&Self::db_key(db)).map(|d| d.dropped_fixed_schemas.clone()).unwrap_or_default(),
            database_features: None,
            database_feature_scope: None,
            keep_table: false,
            properties: Some(self.extended_properties.iter()
                .filter(|p| p.class == 3 && p.database.eq_ignore_ascii_case(db)).cloned().collect()),
            property: None,
        };
        serde_json::to_vec(&s).unwrap_or_default()
    }

    /// Imagem de uma única propriedade estendida, para o ROLLBACK de `sp_*extendedproperty`.
    pub fn ddl_capture_property(&self, p: &ExtendedPropertyMeta) -> Vec<u8> {
        let mut snap = self.ddl_snap(&p.database, "", "");
        snap.properties = None;
        snap.property = Some((p.clone(), self.find_extended_property(p).map(|i| self.extended_properties[i].clone())));
        serde_json::to_vec(&snap).unwrap_or_default()
    }

    pub fn ddl_capture_database_features(&self, db: &str, scope: DatabaseFeatureScope) -> CasResult<Vec<u8>> {
        let database = self.get_database(db).ok_or_else(|| CasError::NotFound(db.to_owned()))?;
        let features = match scope {
            DatabaseFeatureScope::Broker => DatabaseFeatures { broker: database.broker.clone(), ..DatabaseFeatures::default() },
            DatabaseFeatureScope::Clr => DatabaseFeatures { assemblies: database.assemblies.clone(),
                clr_aggregates: database.clr_aggregates.clone(), ..DatabaseFeatures::default() },
        };
        let mut snap = self.ddl_snap(db, "", "");
        snap.database_features = Some(features);
        snap.database_feature_scope = Some(scope);
        Ok(serde_json::to_vec(&snap)?)
    }

    pub fn ddl_snapshot_has_owner(snap: &[u8], db: &str, principal: i32) -> CasResult<bool> {
        let snap: DdlSnap = serde_json::from_slice(snap)?;
        Ok(snap.db.eq_ignore_ascii_case(db) && (snap.schemas.as_ref().is_some_and(|schemas| schemas.iter().any(|s| s.principal_id == principal))
            || snap.database_features.as_ref().is_some_and(|features| {
                principal_owns_clr_or_broker(&features.assemblies, features.broker.as_deref(), principal)
            })))
    }

    fn trigger_on(tr: &TriggerMeta, t: &TableMeta) -> bool {
        Self::trigger_target(tr, &t.database, &t.schema, &t.name)
    }

    fn trigger_target(tr: &TriggerMeta, db: &str, schema: &str, name: &str) -> bool {
        tr.database.eq_ignore_ascii_case(db) && tr.table_schema.eq_ignore_ascii_case(schema) && tr.table_name.eq_ignore_ascii_case(name)
    }

    /// RT2: devolve o objeto ao estado capturado por `ddl_capture`. Se a tabela voltou sem storage,
    /// recria a tabela vazia no storage (`recreated`): quem chama reinsere as linhas e reconstroi os indices.
    pub fn ddl_restore(&mut self, snap: &[u8]) -> CasResult<DdlRestored> {
        let s: DdlSnap =
            serde_json::from_slice(snap).map_err(|e| CasError::Serde(e.to_string()))?;
        let mut out = DdlRestored::default();
        if let Some((p, old)) = s.property {
            if let Some(index) = self.find_extended_property(&p) {
                self.extended_properties.remove(index);
            }
            self.extended_properties.extend(old);
            self.persist()?;
            return Ok(out);
        }
        if let Some(features) = s.database_features {
            if let Some(db) = self.databases.get_mut(&Self::db_key(&s.db)) {
                match s.database_feature_scope {
                    Some(DatabaseFeatureScope::Broker) => db.broker = features.broker,
                    Some(DatabaseFeatureScope::Clr) => {
                        db.assemblies = features.assemblies;
                        db.clr_aggregates = features.clr_aggregates;
                        out.clr_database_id = Some(db.database_id);
                    }
                    None => {
                        features.restore(db); // WAL anterior ao recorte por recurso.
                        out.clr_database_id = Some(db.database_id);
                    }
                }
            }
            self.persist()?;
            return Ok(out);
        }
        if let Some(sc) = s.schemas {
            if let Some(d) = self.databases.get_mut(&Self::db_key(&s.db)) {
                let before: Vec<i32> = d.schemas.iter().map(|x| x.schema_id).collect();
                d.schemas = sc;
                d.dropped_fixed_schemas = s.dropped_fixed_schemas;
                d.ensure_builtin_schemas(); // imagem da 0.2.3 não tem os de papel fixo
                let after: Vec<i32> = d.schemas.iter().map(|x| x.schema_id).collect();
                for id in before.iter().filter(|id| !after.contains(id)) {
                    self.forget_properties(&s.db, 3, *id);
                }
                // Só os schemas que voltam: os demais podem ter mudado em outra sessão.
                let back: Vec<i32> = after.into_iter().filter(|id| !before.contains(id)).collect();
                for id in &back {
                    self.forget_properties(&s.db, 3, *id);
                }
                self.extended_properties.extend(s.properties.into_iter().flatten().filter(|p| back.contains(&p.major_id)));
            }
            self.persist()?;
            return Ok(out);
        }
        let cur = self.tables.get(&s.key).filter(|_| !s.keep_table).cloned();
        // As propriedades só voltam para o que saiu ou mudou de colunas: as demais podem ter mudado em outra sessão.
        let columns = |t: &TableMeta| t.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        let stale: Vec<i32> = s.object_ids().into_iter().filter(|&id| {
            !self.object_alive(&s.db, id) || s.table.as_ref().filter(|t| t.object_id == id).is_some_and(|old| {
                self.tables.values().any(|now| now.object_id == id && now.database.eq_ignore_ascii_case(&old.database) && columns(now) != columns(old))
            })
        }).collect();
        let exists = |id: i32| self.tables.values().any(|t| t.database.eq_ignore_ascii_case(&s.db) && t.constraints.iter().any(|c| c.object_id == id));
        let stale: Vec<i32> = stale.into_iter()
            .chain(s.table.iter().flat_map(|t| &t.constraints).map(|c| c.object_id).filter(|&id| !exists(id)))
            .collect();
        // Restrição criada depois da imagem sai com as propriedades dela.
        let added: Vec<i32> = cur.iter().flat_map(|t| &t.constraints).map(|c| c.object_id)
            .filter(|id| s.table.iter().flat_map(|t| &t.constraints).all(|c| c.object_id != *id)).collect();
        let current: Vec<i32> = cur.iter().map(|o| o.object_id)
            .chain(self.views.get(&s.key).map(|o| o.object_id))
            .chain(self.procedures.get(&s.key).map(|o| o.object_id))
            .chain(self.functions.get(&s.key).map(|o| o.object_id))
            .chain(self.triggers.get(&s.key).map(|o| o.object_id))
            .chain(self.sequences.get(&s.key).map(|o| o.object_id))
            .chain(self.synonyms.get(&s.key).map(|o| o.object_id))
            .collect();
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
                if t.ledger.is_some() {
                    self.update_heap_columns(&t)?;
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
            if s.view.is_some() {
                // A imagem de movimentação da visão só restaura o alvo do gatilho.
                if let Some(current) = self.triggers.get_mut(&k).filter(|current| current.object_id == tr.object_id) {
                    current.table_schema = tr.table_schema;
                    current.table_name = tr.table_name;
                }
            } else {
                self.triggers.insert(k, tr);
            }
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
        match s.user_type {
            Some(x) => self.insert_user_type(s.key.clone(), x),
            None => { self.user_types.remove(&s.key); }
        }
        match s.trigger {
            Some(x) => {
                self.triggers.insert(s.key.clone(), x);
            }
            None => {
                self.triggers.remove(&s.key);
            }
        }
        for id in current {
            if !self.object_alive(&s.db, id) {
                self.forget_properties(&s.db, 1, id);
            }
        }
        for id in added {
            self.forget_properties(&s.db, 1, id);
        }
        if let Some(properties) = s.properties {
            for id in &stale {
                self.forget_properties(&s.db, 1, *id);
            }
            self.extended_properties.extend(properties.into_iter().filter(|p| stale.contains(&p.major_id)));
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
        // Os schemas de papel fixo intactos sao recriados na abertura.
        let mut databases = self.databases.clone();
        for database in databases.values_mut() {
            database.schemas.retain(|s| {
                !FIXED_ROLE_SCHEMAS.iter().any(|&(id, name)| s.schema_id == id && s.principal_id == id && s.name == name)
            });
        }
        CatalogFile {
            catalog_version: CATALOG_VERSION,
            pending_storage_drops: self.pending_storage_drops.clone(),
            server_features: self.server_features.clone(),
            extended_properties: self.extended_properties.clone(),
            databases,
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
            raft_counters: self.raft_counters.values().copied().collect(),
            availability_group: self.availability_group.clone(),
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
            if self.storage.raft_sql_v3_enabled() {
                cassql_core::replace::replace_file_durable(&staged, &target)?;
                sync_restore_dir(&self.data_dir)?;
            } else {
                cassql_core::replace::replace_file(&staged, &target)?;
            }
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
        let mut table = catalog.get_table("dbo", "t").unwrap().clone();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1)
            .open(dir.join("catalog_meta.json")).unwrap();
        assert!(catalog.create_database("pendente").is_err());
        assert!(!catalog.database_exists("pendente") && catalog.catalog_dirty);
        table.modified_at_ms = 12345;
        assert!(catalog.replace_table(table.clone()).is_err());
        catalog.plan_table_change(&table, |cat| {
            cat.alter_table_add_column("dbo", "t", ColumnMeta::new("ensaio", "int", true, false))
        }).unwrap();
        assert!(catalog.catalog_dirty);
        assert_eq!(catalog.get_table("dbo", "t").unwrap().columns.len(), 1);
        drop(held);
        catalog.flush_pending().unwrap();
        drop(catalog);
        let reopened = CatalogManager::open(dir.clone()).unwrap();
        assert!(!reopened.database_exists("pendente"));
        assert_eq!(reopened.get_table("dbo", "t").unwrap().modified_at_ms, 12345);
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

    /// IDENTITY_INSERT crescente grava o catálogo uma vez por bloco, e depois de uma queda o contador não volta.
    #[test]
    fn valor_informado_no_identity_usa_a_reserva() {
        let (dir, copy) = (temp_dir("raise_ident"), temp_dir("raise_ident_queda"));
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_table("dbo", "t", vec![ColumnMeta::new("Id", "int", false, true).with_identity(1, 1)]).unwrap();
        cat.raise_identity("master", "dbo", "t", 10).unwrap();
        let file = dir.join("catalog_meta.json");
        let saved = std::fs::read(&file).unwrap();
        for value in 11..=60 { cat.raise_identity("master", "dbo", "t", value).unwrap(); }
        assert!(std::fs::read(&file).unwrap() == saved);
        // Queda agora: a pasta é copiada com o catálogo aberto.
        std::fs::create_dir_all(&copy).unwrap();
        for item in std::fs::read_dir(&dir).unwrap().map(Result::unwrap) {
            std::fs::copy(item.path(), copy.join(item.file_name())).unwrap();
        }
        let mut after = CatalogManager::open(copy.clone()).unwrap();
        assert!(after.next_identity("dbo", "t").unwrap() > 60);
        assert_eq!(cat.next_identity("dbo", "t").unwrap(), 61);
        cat.raise_identity("master", "dbo", "t", 1_000_000).unwrap();
        assert!(std::fs::read(&file).unwrap() != saved);
        assert_eq!(cat.next_identity("dbo", "t").unwrap(), 1_000_001);
        drop((cat, after));
        let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(copy));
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
                external: None,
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
                external: None,
                return_columns: Vec::new(),
                null_on_null_input: None,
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
                external: None,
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
    fn test_database_snapshot_types_and_extended_properties() {
        let dir = temp_dir("snapshot_types");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_database("SourceDB").unwrap();
        let table_type = serde_json::from_value(serde_json::json!({
            "schema": "dbo", "name": "lista", "is_table_type": true,
        })).unwrap();
        let created = cat.create_user_type_in_db("SourceDB", table_type).unwrap();
        cat.add_extended_property(ExtendedPropertyMeta {
            database: "SourceDB".into(), class: 0, major_id: 0, minor_id: 0, name: "Desc".into(), value: "x".into(),
        }).unwrap();

        let snap = cat.export_database_snapshot("SourceDB").unwrap();
        for replace in [false, true] {
            cat.import_database_snapshot(snap.clone(), Some("RestoredDB"), replace).unwrap();
            let types = cat.list_user_types_in_db("RestoredDB");
            assert_eq!(types.len(), 1);
            assert_eq!((types[0].object_id, types[0].table_object_id), (created.object_id, created.table_object_id));
            assert_eq!(cat.list_extended_properties("RestoredDB").len(), 1);
        }

        // Backup antigo, sem os campos: restaura e o `REPLACE` tira os do destino.
        let mut old = serde_json::to_value(&snap).unwrap();
        old.as_object_mut().unwrap().remove("user_types");
        old.as_object_mut().unwrap().remove("extended_properties");
        cat.import_database_snapshot(serde_json::from_value(old).unwrap(), Some("RestoredDB"), true).unwrap();
        assert!(cat.list_user_types_in_db("RestoredDB").is_empty());
        assert!(cat.list_extended_properties("RestoredDB").is_empty());
        assert_eq!(cat.list_user_types_in_db("SourceDB").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_drop_keeps_other_database_properties() {
        let dir = temp_dir("props_other_db");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        let view = cat.create_view("dbo", "v", "SELECT 1 AS a").unwrap();
        for database in [view.database.as_str(), "outro"] {
            cat.add_extended_property(ExtendedPropertyMeta {
                database: database.into(), class: 1, major_id: view.object_id, minor_id: 0, name: "Desc".into(), value: "x".into(),
            }).unwrap();
        }
        cat.drop_view("dbo", "v").unwrap();
        assert!(cat.list_extended_properties(&view.database).is_empty());
        assert_eq!(cat.list_extended_properties("outro").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_database_snapshot_export_and_import() {
        let dir = temp_dir("snapshot");
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        cat.create_database("SourceDB").unwrap();
        cat.create_schema_owned("SourceDB", "app", 42).unwrap();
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
        assert_eq!(cat.get_schema("RestoredDB", "app").unwrap().principal_id, 1);
        assert_eq!(cat.get_schema("RestoredDB", "guest").unwrap().principal_id, 2);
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
                external: None,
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
                external: None,
                return_columns: Vec::new(),
                null_on_null_input: None,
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
                external: None,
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
        assert_eq!(rows.len(), 14); // dbo, guest, INFORMATION_SCHEMA, sys, store e os 9 de papel fixo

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
        assert_eq!(is_schemata.len(), 14);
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

    #[test]
    fn schemas_de_papel_fixo() {
        let dir = temp_dir("papeis");
        let fixed = |cat: &CatalogManager, db: &str| cat.list_schemas_in_db(db).iter().filter(|s| s.schema_id >= 16384).count();
        let id = |cat: &CatalogManager, db: &str, name: &str| cat.get_schema(db, name).map(|s| s.schema_id);
        let file = || std::fs::read_to_string(dir.join("catalog_meta.json")).unwrap();
        {
            let mut cat = CatalogManager::open(dir.clone()).unwrap();
            cat.create_database("a").unwrap();
            cat.create_database("b").unwrap();
            assert_eq!((fixed(&cat, "a"), fixed(&cat, "master")), (9, 9));
            assert!(!file().contains("db_"));
            assert_eq!(cat.create_schema_in_db("a", "s").unwrap().schema_id, FIRST_USER_SCHEMA_ID);
            for name in ["dbo", "guest"] {
                assert!(matches!(cat.drop_schema_in_db("a", name), Err(CasError::Sql { number: 15150, .. })));
            }
            let before = cat.ddl_capture_schemas("a");
            cat.drop_schema_in_db("a", "db_owner").unwrap();
            cat.ddl_restore(&before).unwrap();
            assert_eq!(id(&cat, "a", "db_owner"), Some(16384));
            assert!(cat.get_database("a").unwrap().dropped_fixed_schemas.is_empty());
            // Imagem da 0.2.3: sem os schemas de papel fixo.
            let mut old: serde_json::Value = serde_json::from_slice(&cat.ddl_capture_schemas("a")).unwrap();
            old["schemas"].as_array_mut().unwrap().retain(|s| s["schema_id"].as_i64().unwrap() < 16384);
            cat.ddl_restore(&serde_json::to_vec(&old).unwrap()).unwrap();
            assert_eq!(fixed(&cat, "a"), 9);
            cat.drop_schema_in_db("a", "db_owner").unwrap();
            // Schema do usuario com o nome de um padrao, como num catalogo anterior.
            cat.drop_schema_in_db("b", "db_datareader").unwrap();
            let db = cat.databases.get_mut("b").unwrap();
            db.dropped_fixed_schemas.clear();
            db.schemas.push(SchemaMeta { schema_id: 5, database: "b".into(), name: "db_datareader".into(), principal_id: 1 });
            cat.persist().unwrap();
        }
        let mut cat = CatalogManager::open(dir.clone()).unwrap();
        assert_eq!((fixed(&cat, "a"), id(&cat, "a", "db_owner")), (8, None));
        assert_eq!((fixed(&cat, "b"), id(&cat, "b", "db_datareader")), (8, Some(5)));
        assert_eq!(cat.create_schema_in_db("a", "db_owner").unwrap().schema_id, 16384);
        assert!(cat.get_database("a").unwrap().dropped_fixed_schemas.is_empty());
        assert_eq!(cat.create_schema_in_db("a", "s2").unwrap().schema_id, FIRST_USER_SCHEMA_ID + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
