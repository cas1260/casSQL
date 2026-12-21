//! Persistent backup / restore history (`<data_dir>/backup_history.json`) feeding the emulated
//! `msdb.dbo.backupset`, `backupmediafamily`, `backupmediaset`, `backupfile`, `backupfilegroup`,
//! `restorehistory`, `restorefile` and `logmarkhistory` tables, the logical backup devices
//! (`<data_dir>/backup_devices.json`, `sp_addumpdevice`) and the log-chain bookkeeping
//! (last full backup / chain tail LSN) that the engine needs to reject `DIFFERENTIAL`/`LOG`
//! backups without a base (3035/4214).

use crate::engine::{atomic_write_json, BackupFileEntry};
use cassql_core::{CasError, CasResult};
use cassql_types::{SqlType, SqlValue};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

const HISTORY_FILE: &str = "backup_history.json";
const DEVICES_FILE: &str = "backup_devices.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRecord {
    #[serde(default)]
    pub backup_set_id: i32,
    pub backup_set_uuid: String,
    #[serde(default)]
    pub media_set_id: i32,
    pub media_uuid: String,
    pub media_name: String,
    pub media_description: String,
    pub software_name: String,
    pub media_date: String,
    pub position: i32,
    pub name: String,
    pub description: String,
    pub user_name: String,
    pub server_name: String,
    pub database_name: String,
    /// `D` database, `I` differential, `L` log.
    pub backup_type: String,
    pub is_copy_only: bool,
    pub is_compressed: bool,
    pub has_checksum: bool,
    pub recovery_model: u8,
    pub collation: String,
    pub compatibility_level: u8,
    pub first_lsn: u64,
    pub last_lsn: u64,
    pub checkpoint_lsn: u64,
    pub database_backup_lsn: u64,
    pub database_creation_ms: i64,
    pub backup_start_date: String,
    pub backup_finish_date: String,
    pub backup_size: u64,
    pub compressed_backup_size: u64,
    pub device: String,
    #[serde(default)]
    pub extra_devices: Vec<String>,
    #[serde(default)]
    pub mirrors: Vec<String>,
    #[serde(default)]
    pub logical_device: Option<String>,
    pub files: Vec<BackupFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreRecord {
    #[serde(default)]
    pub restore_history_id: i32,
    pub restore_date: String,
    pub destination_database_name: String,
    pub user_name: String,
    pub backup_set_uuid: String,
    /// `D` database, `I` differential, `L` log, `V` verify only.
    pub restore_type: String,
    pub replace: bool,
    pub recovery: bool,
    pub stop_at: Option<String>,
    /// `(logical name, destination physical name)` per file.
    pub files: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupHistory {
    #[serde(default)]
    pub backups: Vec<BackupRecord>,
    #[serde(default)]
    pub restores: Vec<RestoreRecord>,
}

pub fn load_history(data_dir: &Path) -> BackupHistory {
    std::fs::read_to_string(data_dir.join(HISTORY_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_history(data_dir: &Path, h: &BackupHistory) -> CasResult<()> {
    atomic_write_json(&data_dir.join(HISTORY_FILE), h)
}

impl BackupHistory {
    /// Latest non-copy-only full database backup of `db` (same incarnation: `created_at_ms`).
    pub fn last_full(&self, db: &str, created_at_ms: i64) -> Option<&BackupRecord> {
        self.backups.iter().rev().find(|b| {
            b.database_name.eq_ignore_ascii_case(db)
                && b.backup_type == "D"
                && !b.is_copy_only
                && b.database_creation_ms == created_at_ms
        })
    }

    /// Tail of the log chain: the latest non-copy-only full or log backup of this incarnation.
    pub fn chain_tail(&self, db: &str, created_at_ms: i64) -> Option<&BackupRecord> {
        self.backups.iter().rev().find(|b| {
            b.database_name.eq_ignore_ascii_case(db)
                && (b.backup_type == "D" || b.backup_type == "L")
                && !b.is_copy_only
                && b.database_creation_ms == created_at_ms
        })
    }

    /// Highest `last_lsn` ever recorded for `db` (new backups must be strictly newer).
    pub fn max_lsn(&self, db: &str) -> u64 {
        self.backups
            .iter()
            .filter(|b| b.database_name.eq_ignore_ascii_case(db))
            .map(|b| b.last_lsn)
            .max()
            .unwrap_or(0)
    }
}

/// Append a backup record (assigns `backup_set_id` / `media_set_id`).
pub fn append_backup(data_dir: &Path, mut rec: BackupRecord) -> CasResult<()> {
    let mut h = load_history(data_dir);
    rec.backup_set_id = h.backups.iter().map(|b| b.backup_set_id).max().unwrap_or(0) + 1;
    rec.media_set_id = match h
        .backups
        .iter()
        .rev()
        .find(|b| b.media_uuid == rec.media_uuid && b.device.eq_ignore_ascii_case(&rec.device))
    {
        Some(b) => b.media_set_id,
        None => h.backups.iter().map(|b| b.media_set_id).max().unwrap_or(0) + 1,
    };
    h.backups.push(rec);
    save_history(data_dir, &h)
}

/// Append a restore record (assigns `restore_history_id`).
pub fn append_restore(data_dir: &Path, mut rec: RestoreRecord) -> CasResult<()> {
    let mut h = load_history(data_dir);
    rec.restore_history_id = h.restores.iter().map(|r| r.restore_history_id).max().unwrap_or(0) + 1;
    h.restores.push(rec);
    save_history(data_dir, &h)
}

/// `sp_delete_backuphistory @oldest_date` / `sp_delete_database_backuphistory @database_name`.
/// Returns the number of removed backup sets.
pub fn delete_history(data_dir: &Path, oldest: Option<&str>, db: Option<&str>) -> CasResult<usize> {
    let mut h = load_history(data_dir);
    let cutoff = oldest.and_then(parse_any_date);
    let before = h.backups.len();
    let keep = |b: &BackupRecord| -> bool {
        if let Some(d) = db {
            return !b.database_name.eq_ignore_ascii_case(d);
        }
        match (cutoff, rfc3339_to_micros(&b.backup_start_date)) {
            (Some(c), Some(t)) => t >= c,
            _ => true,
        }
    };
    h.backups.retain(keep);
    let alive: std::collections::BTreeSet<String> =
        h.backups.iter().map(|b| b.backup_set_uuid.clone()).collect();
    h.restores.retain(|r| alive.contains(&r.backup_set_uuid));
    let removed = before - h.backups.len();
    save_history(data_dir, &h)?;
    Ok(removed)
}

fn parse_any_date(s: &str) -> Option<i64> {
    let t = s.trim();
    if let Some(m) = rfc3339_to_micros(t) {
        return Some(m);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y%m%d %H:%M:%S%.f"] {
        if let Ok(n) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            return Some(n.and_utc().timestamp_micros());
        }
    }
    for fmt in ["%Y-%m-%d", "%Y%m%d"] {
        if let Ok(d) = chrono::NaiveDate::parse_from_str(t, fmt) {
            return d.and_hms_opt(0, 0, 0).map(|n| n.and_utc().timestamp_micros());
        }
    }
    None
}

pub fn rfc3339_to_micros(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc).timestamp_micros())
}

// ---------------------------------------------------------------------------------------------
// Logical backup devices (`sp_addumpdevice`, `sys.backup_devices`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupDevice {
    pub name: String,
    pub physical_name: String,
}

pub fn list_devices(data_dir: &Path) -> Vec<BackupDevice> {
    std::fs::read_to_string(data_dir.join(DEVICES_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn resolve_device(data_dir: &Path, name: &str) -> Option<BackupDevice> {
    list_devices(data_dir)
        .into_iter()
        .find(|d| d.name.eq_ignore_ascii_case(name))
}

pub fn add_device(data_dir: &Path, name: &str, physical: &str) -> CasResult<()> {
    let mut devs = list_devices(data_dir);
    if devs.iter().any(|d| d.name.eq_ignore_ascii_case(name)) {
        return Err(CasError::Sql {
            number: 15026,
            message: format!("Logical device '{}' already exists.", name),
        });
    }
    devs.push(BackupDevice {
        name: name.to_string(),
        physical_name: physical.to_string(),
    });
    atomic_write_json(&data_dir.join(DEVICES_FILE), &devs)
}

pub fn drop_device(data_dir: &Path, name: &str) -> CasResult<()> {
    let mut devs = list_devices(data_dir);
    let before = devs.len();
    devs.retain(|d| !d.name.eq_ignore_ascii_case(name));
    if devs.len() == before {
        return Err(CasError::Sql {
            number: 15015,
            message: format!("The logical device '{}' does not exist in sys.backup_devices.", name),
        });
    }
    atomic_write_json(&data_dir.join(DEVICES_FILE), &devs)
}

// ---------------------------------------------------------------------------------------------
// msdb views
// ---------------------------------------------------------------------------------------------

type Col = (String, SqlType);
pub type MsdbView = (Vec<Col>, Vec<Vec<SqlValue>>);

fn s(v: &str) -> SqlValue {
    SqlValue::String(v.to_string())
}

fn lsn(v: u64) -> SqlValue {
    SqlValue::Decimal { value: v as i128, scale: 0 }
}

fn dt(v: &str) -> SqlValue {
    rfc3339_to_micros(v).map(SqlValue::datetime_micros).unwrap_or(SqlValue::Null)
}

fn guid(v: &str) -> SqlValue {
    uuid::Uuid::parse_str(v)
        .map(|u| SqlValue::Guid(*u.as_bytes()))
        .unwrap_or_else(|_| {
            // media family ids are stored as hex numbers: fold into a stable GUID
            let mut b = [0u8; 16];
            for (i, c) in v.bytes().enumerate() {
                b[i % 16] ^= c;
            }
            SqlValue::Guid(b)
        })
}

fn nv(n: usize) -> SqlType {
    SqlType::NVarChar { max: Some(n) }
}

fn dec25() -> SqlType {
    SqlType::Decimal { precision: 25, scale: 0 }
}

fn cols(c: &[(&str, SqlType)]) -> Vec<Col> {
    c.iter().map(|(n, t)| (n.to_string(), t.clone())).collect()
}

/// Rows of the emulated `msdb.dbo.<view>` backup/restore history tables (`None` = not one of them).
pub fn msdb_view(data_dir: &Path, view: &str) -> Option<MsdbView> {
    let name = view.to_ascii_lowercase();
    let h = load_history(data_dir);
    match name.as_str() {
        "backupset" => {
            let c = cols(&[
                ("backup_set_id", SqlType::Int),
                ("backup_set_uuid", SqlType::UniqueIdentifier),
                ("media_set_id", SqlType::Int),
                ("first_family_number", SqlType::TinyInt),
                ("first_media_number", SqlType::SmallInt),
                ("last_family_number", SqlType::TinyInt),
                ("last_media_number", SqlType::SmallInt),
                ("catalog_family_number", SqlType::TinyInt),
                ("catalog_media_number", SqlType::SmallInt),
                ("position", SqlType::Int),
                ("expiration_date", SqlType::DateTime),
                ("software_vendor_id", SqlType::Int),
                ("name", nv(128)),
                ("description", nv(255)),
                ("user_name", nv(128)),
                ("software_major_version", SqlType::TinyInt),
                ("software_minor_version", SqlType::TinyInt),
                ("software_build_version", SqlType::SmallInt),
                ("time_zone", SqlType::SmallInt),
                ("mtf_minor_version", SqlType::TinyInt),
                ("first_lsn", dec25()),
                ("last_lsn", dec25()),
                ("checkpoint_lsn", dec25()),
                ("database_backup_lsn", dec25()),
                ("database_creation_date", SqlType::DateTime),
                ("backup_start_date", SqlType::DateTime),
                ("backup_finish_date", SqlType::DateTime),
                ("type", SqlType::Char { len: 1 }),
                ("sort_order", SqlType::SmallInt),
                ("code_page", SqlType::SmallInt),
                ("compatibility_level", SqlType::TinyInt),
                ("database_version", SqlType::Int),
                ("backup_size", SqlType::Decimal { precision: 20, scale: 0 }),
                ("database_name", nv(128)),
                ("server_name", nv(128)),
                ("machine_name", nv(128)),
                ("flags", SqlType::Int),
                ("unicode_locale", SqlType::Int),
                ("unicode_compare_style", SqlType::Int),
                ("collation_name", nv(128)),
                ("is_password_protected", SqlType::Bit),
                ("recovery_model", nv(60)),
                ("has_bulk_logged_data", SqlType::Bit),
                ("is_snapshot", SqlType::Bit),
                ("is_readonly", SqlType::Bit),
                ("is_single_user", SqlType::Bit),
                ("has_backup_checksums", SqlType::Bit),
                ("is_damaged", SqlType::Bit),
                ("begins_log_chain", SqlType::Bit),
                ("has_incomplete_metadata", SqlType::Bit),
                ("is_force_offline", SqlType::Bit),
                ("is_copy_only", SqlType::Bit),
                ("first_recovery_fork_guid", SqlType::UniqueIdentifier),
                ("last_recovery_fork_guid", SqlType::UniqueIdentifier),
                ("fork_point_lsn", dec25()),
                ("database_guid", SqlType::UniqueIdentifier),
                ("family_guid", SqlType::UniqueIdentifier),
                ("differential_base_lsn", dec25()),
                ("differential_base_guid", SqlType::UniqueIdentifier),
                ("compressed_backup_size", SqlType::Decimal { precision: 20, scale: 0 }),
                ("key_algorithm", nv(32)),
                ("encryptor_thumbprint", SqlType::VarBinary { max: Some(20) }),
                ("encryptor_type", nv(32)),
            ]);
            let mut begins_chain: std::collections::BTreeSet<String> = Default::default();
            let rows = h
                .backups
                .iter()
                .map(|b| {
                    let begins = b.backup_type == "D"
                        && !b.is_copy_only
                        && begins_chain.insert(b.database_name.to_ascii_lowercase());
                    vec![
                        SqlValue::I32(b.backup_set_id),
                        guid(&b.backup_set_uuid),
                        SqlValue::I32(b.media_set_id),
                        SqlValue::I8(1),
                        SqlValue::I16(1),
                        SqlValue::I8(1),
                        SqlValue::I16(1),
                        SqlValue::I8(0),
                        SqlValue::I16(0),
                        SqlValue::I32(b.position),
                        SqlValue::Null,
                        SqlValue::I32(0xCA55),
                        s(&b.name),
                        s(&b.description),
                        s(&b.user_name),
                        SqlValue::I8(cassql_core::version::PRODUCT_MAJOR as i8),
                        SqlValue::I8(cassql_core::version::PRODUCT_MINOR as i8),
                        SqlValue::I16(cassql_core::version::PRODUCT_BUILD as i16),
                        SqlValue::I16(0),
                        SqlValue::I8(0),
                        lsn(b.first_lsn),
                        lsn(b.last_lsn),
                        lsn(b.checkpoint_lsn),
                        lsn(b.database_backup_lsn),
                        SqlValue::datetime_micros(b.database_creation_ms.saturating_mul(1000)),
                        dt(&b.backup_start_date),
                        dt(&b.backup_finish_date),
                        s(&b.backup_type),
                        SqlValue::I16(52),
                        SqlValue::I16(1252),
                        SqlValue::I8(b.compatibility_level as i8),
                        // ponytail: o registro não guarda a versão; históricos gravados pela v0.1.1 (2022) aparecem como 2025.
                        SqlValue::I32(cassql_core::version::DATABASE_INTERNAL_VERSION as i32),
                        lsn(b.backup_size),
                        s(&b.database_name),
                        s(&b.server_name),
                        s(&b.server_name),
                        SqlValue::I32(0),
                        SqlValue::I32(1033),
                        SqlValue::I32(196609),
                        s(&b.collation),
                        SqlValue::Bool(false),
                        s(match b.recovery_model {
                            2 => "BULK_LOGGED",
                            3 => "SIMPLE",
                            _ => "FULL",
                        }),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(b.has_checksum),
                        SqlValue::Bool(false),
                        SqlValue::Bool(begins),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                        SqlValue::Bool(b.is_copy_only),
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::Null,
                        if b.backup_type == "I" { lsn(b.database_backup_lsn) } else { SqlValue::Null },
                        SqlValue::Null,
                        lsn(b.compressed_backup_size),
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::Null,
                    ]
                })
                .collect();
            Some((c, rows))
        }
        "backupmediafamily" => {
            let c = cols(&[
                ("media_set_id", SqlType::Int),
                ("family_sequence_number", SqlType::TinyInt),
                ("media_family_id", SqlType::UniqueIdentifier),
                ("media_count", SqlType::Int),
                ("logical_device_name", nv(128)),
                ("physical_device_name", nv(260)),
                ("device_type", SqlType::TinyInt),
                ("physical_block_size", SqlType::Int),
                ("mirror", SqlType::TinyInt),
            ]);
            let mut rows = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for b in &h.backups {
                if !seen.insert(b.media_set_id) {
                    continue;
                }
                let mut devs: Vec<&String> = vec![&b.device];
                devs.extend(b.extra_devices.iter());
                for (i, d) in devs.iter().enumerate() {
                    rows.push(vec![
                        SqlValue::I32(b.media_set_id),
                        SqlValue::I8(i as i8 + 1),
                        guid(&b.media_uuid),
                        SqlValue::I32(1),
                        if i == 0 {
                            b.logical_device.as_deref().map(s).unwrap_or(SqlValue::Null)
                        } else {
                            SqlValue::Null
                        },
                        s(d),
                        SqlValue::I8(2),
                        SqlValue::I32(512),
                        SqlValue::I8(0),
                    ]);
                }
                for (i, m) in b.mirrors.iter().enumerate() {
                    rows.push(vec![
                        SqlValue::I32(b.media_set_id),
                        SqlValue::I8((i % devs.len().max(1)) as i8 + 1),
                        guid(&b.media_uuid),
                        SqlValue::I32(1),
                        SqlValue::Null,
                        s(m),
                        SqlValue::I8(2),
                        SqlValue::I32(512),
                        SqlValue::I8(1),
                    ]);
                }
            }
            Some((c, rows))
        }
        "backupmediaset" => {
            let c = cols(&[
                ("media_set_id", SqlType::Int),
                ("media_uuid", SqlType::UniqueIdentifier),
                ("media_family_count", SqlType::TinyInt),
                ("name", nv(128)),
                ("description", nv(255)),
                ("software_name", nv(128)),
                ("software_vendor_id", SqlType::Int),
                ("MTF_major_version", SqlType::TinyInt),
                ("mirror_count", SqlType::TinyInt),
                ("is_password_protected", SqlType::Bit),
                ("is_compressed", SqlType::Bit),
            ]);
            let mut seen = std::collections::BTreeSet::new();
            let rows = h
                .backups
                .iter()
                .filter(|b| seen.insert(b.media_set_id))
                .map(|b| {
                    vec![
                        SqlValue::I32(b.media_set_id),
                        guid(&b.media_uuid),
                        SqlValue::I8(1 + b.extra_devices.len() as i8),
                        s(&b.media_name),
                        s(&b.media_description),
                        s(&b.software_name),
                        SqlValue::I32(0xCA55),
                        SqlValue::I8(1),
                        SqlValue::I8(1),
                        SqlValue::Bool(false),
                        SqlValue::Bool(b.is_compressed),
                    ]
                })
                .collect();
            Some((c, rows))
        }
        "backupfile" => {
            let c = cols(&[
                ("backup_set_id", SqlType::Int),
                ("first_family_number", SqlType::TinyInt),
                ("first_media_number", SqlType::SmallInt),
                ("filegroup_name", nv(128)),
                ("page_size", SqlType::Int),
                ("file_number", SqlType::Decimal { precision: 10, scale: 0 }),
                ("backed_up_page_count", SqlType::Decimal { precision: 10, scale: 0 }),
                ("file_type", SqlType::Char { len: 1 }),
                ("source_file_block_size", SqlType::Decimal { precision: 10, scale: 0 }),
                ("file_size", SqlType::Decimal { precision: 20, scale: 0 }),
                ("logical_name", nv(128)),
                ("physical_drive", nv(260)),
                ("physical_name", nv(260)),
                ("state", SqlType::TinyInt),
                ("state_desc", nv(60)),
                ("create_lsn", dec25()),
                ("drop_lsn", dec25()),
                ("file_guid", SqlType::UniqueIdentifier),
                ("read_only_lsn", dec25()),
                ("read_write_lsn", dec25()),
                ("differential_base_lsn", dec25()),
                ("differential_base_guid", SqlType::UniqueIdentifier),
                ("backup_size", SqlType::Decimal { precision: 20, scale: 0 }),
                ("filegroup_guid", SqlType::UniqueIdentifier),
                ("is_readonly", SqlType::Bit),
                ("is_present", SqlType::Bit),
            ]);
            let mut rows = Vec::new();
            for b in &h.backups {
                for f in &b.files {
                    rows.push(vec![
                        SqlValue::I32(b.backup_set_id),
                        SqlValue::I8(1),
                        SqlValue::I16(1),
                        f.file_group_name.as_deref().map(s).unwrap_or(SqlValue::Null),
                        SqlValue::I32(8192),
                        lsn(f.file_id as u64),
                        lsn(f.size_bytes / 8192),
                        s(&f.file_type),
                        lsn(512),
                        lsn(f.size_bytes),
                        s(&f.logical_name),
                        s(f.physical_name.get(..3).unwrap_or("")),
                        s(&f.physical_name),
                        SqlValue::I8(0),
                        s("ONLINE"),
                        lsn(f.create_lsn),
                        lsn(f.drop_lsn),
                        SqlValue::Null,
                        lsn(0),
                        lsn(0),
                        lsn(0),
                        SqlValue::Null,
                        lsn(f.size_bytes),
                        SqlValue::Null,
                        SqlValue::Bool(f.is_read_only),
                        SqlValue::Bool(true),
                    ]);
                }
            }
            Some((c, rows))
        }
        "backupfilegroup" => {
            let c = cols(&[
                ("backup_set_id", SqlType::Int),
                ("name", nv(128)),
                ("filegroup_id", SqlType::Int),
                ("filegroup_guid", SqlType::UniqueIdentifier),
                ("type", SqlType::Char { len: 2 }),
                ("type_desc", nv(60)),
                ("is_default", SqlType::Bit),
                ("is_readonly", SqlType::Bit),
                ("log_filegroup", SqlType::Bit),
            ]);
            let rows = h
                .backups
                .iter()
                .map(|b| {
                    vec![
                        SqlValue::I32(b.backup_set_id),
                        s("PRIMARY"),
                        SqlValue::I32(1),
                        SqlValue::Null,
                        s("FG"),
                        s("ROWS_FILEGROUP"),
                        SqlValue::Bool(true),
                        SqlValue::Bool(false),
                        SqlValue::Bool(false),
                    ]
                })
                .collect();
            Some((c, rows))
        }
        "logmarkhistory" => {
            let c = cols(&[
                ("database_name", nv(128)),
                ("mark_name", nv(128)),
                ("description", nv(255)),
                ("user_name", nv(128)),
                ("lsn", dec25()),
                ("mark_time", SqlType::DateTime),
            ]);
            Some((c, Vec::new()))
        }
        "restorehistory" => {
            let c = cols(&[
                ("restore_history_id", SqlType::Int),
                ("restore_date", SqlType::DateTime),
                ("destination_database_name", nv(128)),
                ("user_name", nv(128)),
                ("backup_set_id", SqlType::Int),
                ("restore_type", SqlType::Char { len: 1 }),
                ("replace", SqlType::Bit),
                ("recovery", SqlType::Bit),
                ("restart", SqlType::Bit),
                ("stop_at", SqlType::DateTime),
                ("device_count", SqlType::TinyInt),
                ("stop_at_mark_name", nv(128)),
                ("stop_before", SqlType::Bit),
            ]);
            let rows = h
                .restores
                .iter()
                .map(|r| {
                    let set_id = h
                        .backups
                        .iter()
                        .find(|b| b.backup_set_uuid == r.backup_set_uuid)
                        .map(|b| b.backup_set_id)
                        .unwrap_or(0);
                    vec![
                        SqlValue::I32(r.restore_history_id),
                        dt(&r.restore_date),
                        s(&r.destination_database_name),
                        s(&r.user_name),
                        SqlValue::I32(set_id),
                        s(&r.restore_type),
                        SqlValue::Bool(r.replace),
                        SqlValue::Bool(r.recovery),
                        SqlValue::Bool(false),
                        r.stop_at
                            .as_deref()
                            .and_then(parse_any_date)
                            .map(SqlValue::datetime_micros)
                            .unwrap_or(SqlValue::Null),
                        SqlValue::I8(1),
                        SqlValue::Null,
                        SqlValue::Bool(false),
                    ]
                })
                .collect();
            Some((c, rows))
        }
        "restorefile" => {
            let c = cols(&[
                ("restore_history_id", SqlType::Int),
                ("file_number", SqlType::Decimal { precision: 10, scale: 0 }),
                ("destination_phys_name", nv(260)),
            ]);
            let mut rows = Vec::new();
            for r in &h.restores {
                for (i, (_, dest)) in r.files.iter().enumerate() {
                    rows.push(vec![
                        SqlValue::I32(r.restore_history_id),
                        lsn(i as u64 + 1),
                        s(dest),
                    ]);
                }
            }
            Some((c, rows))
        }
        "backup_devices" => {
            let c = cols(&[
                ("name", nv(128)),
                ("type", SqlType::TinyInt),
                ("type_desc", nv(60)),
                ("physical_name", nv(260)),
            ]);
            let rows = list_devices(data_dir)
                .into_iter()
                .map(|d| vec![s(&d.name), SqlValue::I8(2), s("DISK"), s(&d.physical_name)])
                .collect();
            Some((c, rows))
        }
        _ => None,
    }
}
