//! Full Native Backup (.bak / MTF 1.0) & Restore Engine for casSQL.
//!
//! Supports:
//! - `BACKUP DATABASE` / `BACKUP LOG` (Full, Differential, TransactionLog, CopyOnly)
//! - `WITH COMPRESSION` (gzip via `flate2`), `WITH CHECKSUM` (CRC32), AES-256-GCM encryption
//! - `WITH INIT` (overwrite) & `WITH NOINIT` (multi-set append into same MTF 1.0 container)
//! - Full `CatalogManager` `DatabaseSnapshot` export/import (schemas, tables, columns,
//!   constraints, indexes, views, procedures, functions, triggers, sequences, synonyms)
//! - `RESTORE HEADERONLY`, `RESTORE FILELISTONLY`, `RESTORE LABELONLY`, `RESTORE VERIFYONLY`
//!   on BOTH casSQL MTF `.bak` files AND external Microsoft SQL Server MTF `.bak` files
//! - `RESTORE DATABASE` with `WITH FILE = n`, `WITH MOVE`, `WITH REPLACE`,
//!   `WITH RECOVERY` / `WITH NORECOVERY` / `WITH STANDBY`, `WITH CHECKSUM`, decryption key
//! - Honest binary inspection & 8KB page extraction of external Microsoft SQL Server `.bak` files

use crate::mtf::{
    parse_mtf_container, read_stream_data, CommonDblkHeader, DblkType, MtfBackupSet, MtfContainer,
    MtfDateTime, MtfStreamWrite, MtfWriter, SsetDblk, TapeDblk, VolbDblk,
    CASSQL_SOFTWARE_NAME,
    CASSQL_VENDOR_ID, MTF_COMPRESS_CASSQL_GZIP, MTF_COMPRESS_NONE, MTF_DEFAULT_BLOCK_SIZE,
    MTF_ENCRYPT_CASSQL_AES256GCM, MTF_ENCRYPT_NONE, MTF_SSET_COPY, MTF_SSET_DIFFERENTIAL,
    MTF_SSET_INCREMENTAL, MTF_SSET_NORMAL, MTF_STREAM_CHECKSUMMED, MTF_STREAM_COMPRESSED,
    MTF_STREAM_ENCRYPTED,
};
use crate::sql_page::{scan_mqda_pages, MqdaScanSummary};

use cassql_catalog::{
    move_restore_file, recover_pending_restore, sync_restore_dir, BrokerDatabaseOption, CatalogManager, ColumnMeta, DatabaseSnapshot,
    DatabaseState, PendingRestoreSwap, RecoveryModel, PENDING_RESTORE, RESTORE_FILES,
};
use cassql_core::{CasError, CasResult};
use cassql_crypto::BackupCrypto;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;
use uuid::Uuid;

fn sql_err(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql {
        number,
        message: message.into(),
    }
}

/// Windows error text in English (the OS text of the host is localized; SQL Server prints it verbatim).
fn os_error_text(code: i32, e: &std::io::Error) -> String {
    match code {
        2 => "The system cannot find the file specified.".to_string(),
        3 => "The system cannot find the path specified.".to_string(),
        5 => "Access is denied.".to_string(),
        32 => "The process cannot access the file because it is being used by another process.".to_string(),
        123 => "The filename, directory name, or volume label syntax is incorrect.".to_string(),
        _ => {
            let mut txt = e.to_string();
            if let Some(i) = txt.rfind(" (os error") {
                txt.truncate(i);
            }
            txt
        }
    }
}

/// SQL Server style `3201` error for a backup device that cannot be opened.
fn os_open_err(path: &Path, e: &std::io::Error) -> CasError {
    let code = e.raw_os_error().unwrap_or(0);
    sql_err(
        3201,
        format!(
            "Cannot open backup device '{}'. Operating system error {}({}).",
            path.display(),
            code,
            os_error_text(code, e)
        ),
    )
}

fn os_code_err(path: &Path, code: i32) -> CasError {
    sql_err(
        3201,
        format!(
            "Cannot open backup device '{}'. Operating system error {}({}).",
            path.display(),
            code,
            os_error_text(code, &std::io::Error::from_raw_os_error(code))
        ),
    )
}

fn open_backup_file(path: &Path) -> CasResult<File> {
    File::open(path).map_err(|e| os_open_err(path, &e))
}

/// Parse the MTF container of `path`: not-a-backup files become `3241`, structural damage stays `Storage` (824).
fn open_container(f: &mut File, path: &Path) -> CasResult<MtfContainer> {
    parse_mtf_container(f).map_err(|e| match e {
        CasError::Sql { .. } => e,
        other => {
            let m = other.to_string();
            if m.contains("invalid MTF signature") || m.contains("too small") {
                sql_err(
                    3241,
                    format!(
                        "The media family on device '{}' is incorrectly formed. SQL Server cannot process this media family.",
                        path.display()
                    ),
                )
            } else if let CasError::Storage(_) = other {
                other
            } else {
                CasError::Storage(format!("corrupted backup file '{}': {}", path.display(), m))
            }
        }
    })
}

/// Rows are stored as hex strings inside the CSPG JSON (4x smaller than a JSON number array);
/// arrays written by older builds are still accepted.
mod rowbytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(rows: &Vec<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(rows.len()))?;
        let mut buf = String::new();
        for r in rows {
            buf.clear();
            for b in r {
                buf.push(char::from_digit((b >> 4) as u32, 16).unwrap());
                buf.push(char::from_digit((b & 15) as u32, 16).unwrap());
            }
            seq.serialize_element(&buf)?;
        }
        seq.end()
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Row {
        Hex(String),
        Arr(Vec<u8>),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        let rows = Vec::<Row>::deserialize(d)?;
        rows.into_iter()
            .map(|r| match r {
                Row::Arr(a) => Ok(a),
                Row::Hex(h) => {
                    if h.len() % 2 != 0 {
                        return Err(serde::de::Error::custom("odd hex length"));
                    }
                    let b = h.as_bytes();
                    let nib = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
                    let mut out = Vec::with_capacity(b.len() / 2);
                    for p in b.chunks(2) {
                        match (nib(p[0]), nib(p[1])) {
                            (Some(a), Some(c)) => out.push((a << 4) | c),
                            _ => return Err(serde::de::Error::custom("bad hex digit")),
                        }
                    }
                    Ok(out)
                }
            })
            .collect()
    }
}

/// Parse the `CSMD` stream (plain JSON, or gzip of it when the backup used `COMPRESSION`).
fn parse_csmd(bytes: &[u8]) -> CasResult<CasSqlBackupMetadata> {
    let unzipped;
    let data: &[u8] = if bytes.len() > 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        unzipped = decompress_gzip(bytes)?;
        &unzipped
    } else {
        bytes
    };
    let meta: CasSqlBackupMetadata = serde_json::from_slice(data).map_err(|e| {
        CasError::Storage(format!(
            "corrupted CSMD metadata stream: backup metadata could not be parsed ({})",
            e
        ))
    })?;
    // Um backup de versao mais nova pode trazer valores que este binario nao sabe ler: recusa em vez de perder linhas.
    if meta.format_version > BACKUP_FORMAT_VERSION {
        return Err(sql_err(
            3169,
            format!(
                "The database was backed up on a server running a newer casSQL backup format (version {}). This server supports version {} or earlier.",
                meta.format_version, BACKUP_FORMAT_VERSION
            ),
        ));
    }
    Ok(meta)
}

/// 2 = linhas com valores temporais em ticks de 100 ns (tags `*7`); 1 = microssegundos (ainda aceito).
const LEGACY_BACKUP_FORMAT_VERSION: u32 = 2;
const BACKUP_FORMAT_VERSION: u32 = 3;

/// Byte offset (inside the `EOTM` block) of the casSQL whole-file CRC32.
const EOTM_FILE_CRC_OFFSET: u64 = 60;

fn whole_file_crc(path: &Path, eotm_offset: u64) -> CasResult<u32> {
    let mut data = std::fs::read(path).map_err(|e| os_open_err(path, &e))?;
    let at = (eotm_offset + EOTM_FILE_CRC_OFFSET) as usize;
    if at + 4 <= data.len() {
        data[at..at + 4].fill(0);
    }
    Ok(crc32fast::hash(&data))
}

/// Stamp the whole-file CRC32 into the trailing `EOTM` block (every byte of the container is covered).
fn stamp_file_crc(path: &Path) -> CasResult<()> {
    let mut f = File::open(path)?;
    let c = parse_mtf_container(&mut f)?;
    drop(f);
    let off = c
        .eotm_offset
        .ok_or_else(|| CasError::Storage("backup container has no EOTM block".into()))?;
    let crc = whole_file_crc(path, off)?;
    let mut f = OpenOptions::new().write(true).open(path)?;
    f.seek(SeekFrom::Start(off + EOTM_FILE_CRC_OFFSET))?;
    f.write_all(&crc.to_le_bytes())?;
    f.sync_all()?;
    Ok(())
}

/// Verify the whole-file CRC32 (when stamped). Returns `true` when it was present and matched.
fn verify_file_crc(path: &Path, container: &MtfContainer) -> CasResult<bool> {
    match (&container.eotm, container.eotm_offset) {
        (Some(e), Some(off)) if e.file_crc32 != 0 => {
            let actual = whole_file_crc(path, off)?;
            if actual != e.file_crc32 {
                return Err(CasError::Storage(format!(
                    "backup file CRC32 mismatch: expected 0x{:08X}, got 0x{:08X}",
                    e.file_crc32, actual
                )));
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn state_file_name(db: &str) -> String {
    let safe: String = db
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    format!("restore_state_{}.json", safe)
}

fn read_state(dir: &Path, db: &str) -> Option<PendingRestoreState> {
    std::fs::read_to_string(dir.join(state_file_name(db)))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// `true` when `db` was restored `WITH STANDBY` and is still waiting for more logs.
pub fn is_standby(data_dir: &Path, db: &str) -> bool {
    read_state(data_dir, db)
        .map(|s| s.state == "STANDBY")
        .unwrap_or(false)
}

/// Parse a `STOPAT` literal (`YYYY-MM-DD[ T]HH:MM:SS[.fff]`, `YYYYMMDD HH:MM:SS` or a bare date) as the
/// server's local time (like SQL Server) and return UTC microseconds (the unit of casSQL LSNs).
fn parse_stop_at(s: &str) -> Option<i64> {
    let t = s.trim();
    let mut naive: Option<NaiveDateTime> = None;
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y%m%d %H:%M:%S%.f"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(t, fmt) {
            naive = Some(n);
            break;
        }
    }
    if naive.is_none() {
        for fmt in ["%Y-%m-%d", "%Y%m%d"] {
            if let Ok(d) = chrono::NaiveDate::parse_from_str(t, fmt) {
                naive = d.and_hms_opt(0, 0, 0);
                break;
            }
        }
    }
    let n = naive?;
    let local: DateTime<Utc> = match chrono::Local.from_local_datetime(&n).earliest() {
        Some(l) => l.with_timezone(&Utc),
        None => Utc.from_utc_datetime(&n),
    };
    Some(local.timestamp_micros())
}

/// Pre-flight checks for `BACKUP DATABASE` / `BACKUP LOG`. Returns the canonical database name.
pub fn validate_backup_request(
    catalog: &CatalogManager,
    db: &str,
    backup_type: BackupType,
    copy_only: bool,
) -> CasResult<String> {
    let dbm = catalog.get_database(db).ok_or_else(|| {
        sql_err(
            911,
            format!("Database '{}' does not exist. Make sure that the name is entered correctly.", db),
        )
    })?;
    let name = dbm.name.clone();
    if dbm.state != DatabaseState::Online || is_standby(catalog.data_dir(), &name) {
        return Err(sql_err(
            3142,
            format!(
                "The database '{}' is in the middle of a restore and cannot be backed up. Complete the restore (RESTORE DATABASE ... WITH RECOVERY) first.",
                name
            ),
        ));
    }
    let hist = crate::history::load_history(catalog.data_dir());
    let has_full = hist.last_full(&name, dbm.created_at_ms).is_some();
    match backup_type {
        BackupType::TransactionLog => {
            if dbm.recovery_model == RecoveryModel::Simple {
                return Err(sql_err(
                    4208,
                    "The statement BACKUP LOG is not allowed while the recovery model is SIMPLE. Use BACKUP DATABASE or change the recovery model using ALTER DATABASE.",
                ));
            }
            if !has_full {
                return Err(sql_err(
                    4214,
                    "BACKUP LOG cannot be performed because there is no current database backup.",
                ));
            }
        }
        BackupType::Differential if !has_full => {
            return Err(sql_err(
                3035,
                format!(
                    "Cannot perform a differential backup for database \"{}\", because a current database backup does not exist. Perform a full database backup by reissuing BACKUP DATABASE, omitting the WITH DIFFERENTIAL option.",
                    name
                ),
            ));
        }
        _ => {}
    }
    let _ = copy_only;
    Ok(name)
}

/// Backup operation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupType {
    Full,
    Differential,
    TransactionLog,
    CopyOnly,
}

impl BackupType {
    /// SQL Server standard `BackupType` numeric code in `RESTORE HEADERONLY`.
    pub fn sql_code(self) -> u8 {
        match self {
            Self::Full | Self::CopyOnly => 1,
            Self::TransactionLog => 2,
            Self::Differential => 5,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Full => "Database",
            Self::Differential => "Database Differential",
            Self::TransactionLog => "Transaction Log",
            Self::CopyOnly => "Database (Copy-Only)",
        }
    }

    pub fn sset_attributes(self) -> u32 {
        match self {
            Self::Full => MTF_SSET_NORMAL,
            Self::Differential => MTF_SSET_DIFFERENTIAL,
            Self::TransactionLog => MTF_SSET_INCREMENTAL,
            Self::CopyOnly => MTF_SSET_COPY,
        }
    }

    pub fn from_sset_attributes(attrs: u32) -> Self {
        if (attrs & MTF_SSET_DIFFERENTIAL) != 0 {
            Self::Differential
        } else if (attrs & MTF_SSET_INCREMENTAL) != 0 {
            Self::TransactionLog
        } else if (attrs & MTF_SSET_COPY) != 0 {
            Self::CopyOnly
        } else {
            Self::Full
        }
    }
}

/// Options for `backup_database`.
#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub backup_type: BackupType,
    pub compression: bool,
    pub checksum: bool,
    pub encryption_key: Option<Vec<u8>>,
    pub description: Option<String>,
    pub name: Option<String>,
    pub media_name: Option<String>,
    /// `true` = `WITH INIT` (overwrite/create fresh MTF container);
    /// `false` = `WITH NOINIT` (append as next backup set `FILE = N + 1`).
    pub init: bool,
    /// BAK: `WITH COPY_ONLY` on any backup kind (does not become the differential/log base).
    pub copy_only: bool,
    /// BAK: `WITH STATS = n` (None = no progress messages).
    pub stats: Option<u8>,
    /// BAK: user that issued the backup (`msdb.dbo.backupset.user_name`).
    pub user_name: String,
    /// BAK: stripe slice `(index, count)`: this file holds contiguous row range `index` of `count` per table.
    pub stripe: Option<(u32, u32)>,
    /// BAK: `MIRROR TO` copies of this file (written after the primary is complete).
    pub mirrors: Vec<PathBuf>,
    /// BAK: logical device (`sp_addumpdevice`) the backup was addressed through.
    pub logical_device: Option<String>,
    /// BAK: `EXPIREDATE` / `RETAINDAYS` as RFC 3339.
    pub expire_date: Option<String>,
    /// BAK: server certificate named in `ENCRYPTION (... SERVER CERTIFICATE = x)`.
    pub encryptor: Option<String>,
    /// BAK: every stripe file of the media set (for `msdb.dbo.backupmediafamily`).
    pub all_devices: Vec<String>,
    /// BAK: backup set GUID shared by every file of a stripe set (None = fresh GUID).
    pub set_guid: Option<String>,
    /// BAK: write the msdb history record (only the first stripe file does).
    pub record_history: bool,
    /// Linhas confirmadas, por storage key, das tabelas que uma transação aberta mudou: vão no lugar das gravadas.
    pub committed_rows: std::collections::HashMap<String, Vec<Vec<u8>>>,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            backup_type: BackupType::Full,
            compression: false,
            checksum: false,
            encryption_key: None,
            description: None,
            name: None,
            media_name: None,
            init: true,
            copy_only: false,
            stats: None,
            user_name: "sa".to_string(),
            stripe: None,
            mirrors: Vec::new(),
            logical_device: None,
            expire_date: None,
            encryptor: None,
            all_devices: Vec::new(),
            set_guid: None,
            record_history: true,
            committed_rows: Default::default(),
        }
    }
}

fn no_checksum_err() -> CasError {
    sql_err(
        3187,
        "RESTORE WITH CHECKSUM cannot be specified because the backup set does not contain checksum information.",
    )
}

/// 3201 when the target folder does not exist / the target is a directory.
fn check_backup_target(dest: &Path) -> CasResult<()> {
    if dest.as_os_str().is_empty() {
        return Err(os_code_err(dest, 123));
    }
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(os_code_err(dest, 3));
        }
    }
    if dest.is_dir() {
        return Err(os_code_err(dest, 5));
    }
    let s = dest.to_string_lossy();
    if s.chars().any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*')) {
        return Err(os_code_err(dest, 123));
    }
    Ok(())
}

/// Database recovery mode upon restore completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryMode {
    /// Bring the database ONLINE immediately (`WITH RECOVERY`).
    Recovery,
    /// Leave the database in `RESTORING` state for subsequent differential/log backups (`WITH NORECOVERY`).
    NoRecovery,
    /// Leave the database in read-only `STANDBY` state with an undo file (`WITH STANDBY = '...'`).
    Standby(PathBuf),
}

/// Options for `restore_database_full`.
#[derive(Debug, Clone)]
pub struct RestoreOptions {
    pub broker: Option<BrokerDatabaseOption>,
    pub target_db_name: Option<String>,
    pub file_moves: Vec<(String, PathBuf)>,
    pub replace: bool,
    pub recovery_mode: RecoveryMode,
    /// 1-based backup set index (`WITH FILE = n`, default `1`).
    pub file_number: usize,
    pub checksum: bool,
    pub stats_percent: Option<u8>,
    pub stop_at: Option<String>,
    pub decryption_key: Option<Vec<u8>>,
    /// `true` = `RESTORE LOG` (the backup set must be a transaction-log backup).
    pub is_log_restore: bool,
    /// BAK: `WITH CHECKSUM` typed by the user: fail (3253) when the set carries no checksums.
    pub require_checksum: bool,
    /// BAK: `STOPATMARK` / `STOPBEFOREMARK` name (marked transactions are not supported => error).
    pub stop_mark: Option<String>,
    /// BAK: extra stripe devices (`FROM DISK=a, DISK=b`).
    pub extra_sources: Vec<PathBuf>,
    /// BAK: user that issued the restore (`msdb.dbo.restorehistory.user_name`).
    pub user_name: String,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            broker: None,
            target_db_name: None,
            file_moves: Vec::new(),
            replace: false,
            recovery_mode: RecoveryMode::Recovery,
            file_number: 1,
            checksum: true,
            stats_percent: None,
            stop_at: None,
            decryption_key: None,
            is_log_restore: false,
            require_checksum: false,
            stop_mark: None,
            extra_sources: Vec::new(),
            user_name: "sa".to_string(),
        }
    }
}

/// Detected container origin format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupSourceFormat {
    CasSqlMtf,
    MicrosoftSqlServerMtf,
    GenericMtf,
}

/// Row returned by `RESTORE HEADERONLY`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupHeaderInfo {
    pub backup_name: String,
    pub backup_description: String,
    pub backup_type: u8,
    pub backup_type_name: String,
    pub database_name: String,
    pub server_name: String,
    pub user_name: String,
    pub position: usize,
    pub backup_start_date: String,
    pub backup_finish_date: String,
    pub backup_size_bytes: u64,
    pub compressed_backup_size_bytes: u64,
    pub is_compressed: bool,
    pub is_encrypted: bool,
    pub is_copy_only: bool,
    pub has_checksum: bool,
    pub compatibility_level: u8,
    pub software_version_major: u8,
    pub software_version_minor: u8,
    pub first_lsn: u64,
    pub last_lsn: u64,
    pub checkpoint_lsn: u64,
    pub database_backup_lsn: u64,
    pub backup_set_guid: String,
    pub media_family_id: u32,
    pub source_format: BackupSourceFormat,
    pub collation: String,
    /// BAK: `D` database, `I` differential, `L` log, `F` file/filegroup (msdb `type`).
    #[serde(default)]
    pub backup_kind: String,
    #[serde(default)]
    pub database_creation_ms: i64,
    /// BAK: 1 FULL, 2 BULK_LOGGED, 3 SIMPLE.
    #[serde(default)]
    pub recovery_model: u8,
    #[serde(default)]
    pub expiration_date: Option<String>,
    #[serde(default)]
    pub stripe_count: u32,
    /// Internal database version (`DatabaseVersion`); 0 in records written before this field existed.
    #[serde(default)]
    pub database_version: u16,
}

/// Row returned by `RESTORE FILELISTONLY`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFileEntry {
    pub logical_name: String,
    pub physical_name: String,
    /// `"D"` for data file, `"L"` for transaction log file.
    pub file_type: String,
    pub file_group_name: Option<String>,
    /// `FileGroupId`: 0 for the log, 1 for PRIMARY. Missing in backups written before it existed.
    #[serde(default)]
    pub file_group_id: u32,
    pub size_bytes: u64,
    pub max_size_bytes: i64,
    pub file_id: u32,
    pub create_lsn: u64,
    pub drop_lsn: u64,
    pub is_read_only: bool,
    pub is_present: bool,
}

/// Media header info returned by `RESTORE LABELONLY`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupLabelInfo {
    pub media_name: String,
    pub media_set_id: String,
    pub media_family_id: u32,
    pub family_count: u16,
    pub family_sequence_number: u16,
    pub media_sequence_number: u16,
    pub media_label_present: bool,
    pub media_description: String,
    pub software_name: String,
    pub software_vendor_id: u16,
    pub mtf_major_version: u8,
    pub block_size: usize,
    pub media_date: String,
    pub backup_set_count: usize,
    #[serde(default)]
    pub is_compressed: bool,
}

/// Verification result returned by `RESTORE VERIFYONLY`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub valid: bool,
    pub backup_set_count: usize,
    pub checked_file_number: usize,
    pub source_format: BackupSourceFormat,
    pub checksum_verified: bool,
    pub is_compressed: bool,
    pub is_encrypted: bool,
    pub message: String,
    pub warnings: Vec<String>,
}

/// Detailed report returned by `restore_database_full`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreReport {
    pub db_name: String,
    pub target_dir: String,
    pub recovery_state: String,
    pub tables_restored: usize,
    pub rows_restored: usize,
    pub indexes_restored: usize,
    pub views_restored: usize,
    pub procedures_restored: usize,
    pub functions_restored: usize,
    pub triggers_restored: usize,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
    pub source_format: BackupSourceFormat,
    /// BAK: GUID of the restored backup set and its kind (`D`/`I`/`L`).
    #[serde(default)]
    pub backup_set_guid: String,
    #[serde(default)]
    pub backup_kind: String,
    /// BAK: `(logical name, destination physical name)` of the database files.
    #[serde(default)]
    pub restored_files: Vec<(String, String)>,
}

/// Optional additional catalog objects to embed in `CSMD` alongside `DatabaseSnapshot`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtendedCatalogObjects {
    pub constraints: Vec<CatalogObjectEntry>,
    pub indexes: Vec<CatalogObjectEntry>,
    pub views: Vec<CatalogObjectEntry>,
    pub procedures: Vec<CatalogObjectEntry>,
    pub functions: Vec<CatalogObjectEntry>,
    pub triggers: Vec<CatalogObjectEntry>,
    pub sequences: Vec<CatalogObjectEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogObjectEntry {
    pub schema: String,
    pub name: String,
    pub definition_sql: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupColumnRecord {
    name: String,
    type_name: String,
    nullable: bool,
    is_pk: bool,
    #[serde(default)]
    raw_meta: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupTableSchema {
    schema: String,
    name: String,
    columns: Vec<BackupColumnRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CasSqlBackupMetadata {
    format_version: u32,
    backup_set_guid: String,
    db_name: String,
    backup_name: String,
    backup_description: String,
    backup_type: BackupType,
    is_copy_only: bool,
    server_name: String,
    user_name: String,
    compatibility_level: u8,
    collation: String,
    backup_start_date: String,
    backup_finish_date: String,
    first_lsn: u64,
    last_lsn: u64,
    checkpoint_lsn: u64,
    database_backup_lsn: u64,
    uncompressed_data_bytes: u64,
    compressed_data_bytes: u64,
    is_compressed: bool,
    is_encrypted: bool,
    has_checksum: bool,
    files: Vec<BackupFileEntry>,
    schemas: Vec<String>,
    tables: Vec<BackupTableSchema>,
    /// Full `CatalogManager` `DatabaseSnapshot` containing schemas, tables, constraints,
    /// indexes, views, procedures, functions, triggers, sequences, and synonyms.
    #[serde(default)]
    snapshot: Option<DatabaseSnapshot>,
    #[serde(default)]
    objects: ExtendedCatalogObjects,
    /// BAK: stripe set (`TO DISK=a, DISK=b`): every file holds one slice of the data stream.
    #[serde(default = "one_u32")]
    stripe_count: u32,
    #[serde(default)]
    stripe_index: u32,
    /// BAK: server certificate protecting an encrypted backup (`ENCRYPTION (SERVER CERTIFICATE = x)`).
    #[serde(default)]
    encryptor: Option<String>,
    #[serde(default)]
    recovery_model: u8,
    #[serde(default)]
    database_creation_ms: i64,
    #[serde(default)]
    backup_kind: String,
    #[serde(default)]
    expiration_date: Option<String>,
}

fn one_u32() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupTableData {
    schema: String,
    name: String,
    #[serde(with = "rowbytes")]
    rows: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CasSqlDataPayload {
    tables: Vec<BackupTableData>,
}

/// Persisted on disk in `<target_dir>/restore_state.json` when a restore completes
/// with `WITH NORECOVERY` or `WITH STANDBY`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingRestoreState {
    pub db_name: String,
    pub state: String, // "RESTORING" | "STANDBY" | "ONLINE"
    pub last_lsn: u64,
    /// LSN of the restored full backup (the base a differential must match).
    pub database_backup_lsn: u64,
    pub standby_file: Option<String>,
    pub applied_backup_guids: Vec<String>,
    pub updated_at: String,
    /// BAK: incarnation of the database this state belongs to (`DatabaseMeta::created_at_ms`).
    #[serde(default)]
    pub db_created_ms: i64,
}

/// Keep the applied-set list bounded (it only exists for diagnostics).
const MAX_APPLIED_GUIDS: usize = 32;

/// 12-byte `CSCK` checksum stream payload:
/// `[csmd_crc32: u32 LE, cspg_stream_crc32: u32 LE, cspg_raw_crc32: u32 LE]`.
#[derive(Debug, Clone, Copy)]
struct CasSqlChecksums {
    csmd_crc32: u32,
    cspg_stream_crc32: u32,
    cspg_raw_crc32: u32,
}

impl CasSqlChecksums {
    fn encode(self) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[0..4].copy_from_slice(&self.csmd_crc32.to_le_bytes());
        out[4..8].copy_from_slice(&self.cspg_stream_crc32.to_le_bytes());
        out[8..12].copy_from_slice(&self.cspg_raw_crc32.to_le_bytes());
        out
    }

    fn decode(b: &[u8]) -> CasResult<Self> {
        if b.len() < 12 {
            return Err(CasError::Storage(format!(
                "corrupted CSCK checksum stream: expected 12 bytes, got {}",
                b.len()
            )));
        }
        Ok(Self {
            csmd_crc32: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            cspg_stream_crc32: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            cspg_raw_crc32: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        })
    }
}

/// Back up a live casSQL database into a real MTF 1.0 `.bak` file.
pub fn backup_database(
    catalog: &CatalogManager,
    db_name: &str,
    dest_path: &Path,
    opts: &BackupOptions,
) -> CasResult<BackupHeaderInfo> {
    backup_database_with_objects(
        catalog,
        db_name,
        dest_path,
        opts,
        ExtendedCatalogObjects::default(),
    )
}

/// Back up a live casSQL database plus optional extra catalog objects into a real MTF 1.0 `.bak` file.
pub fn backup_database_with_objects(
    catalog: &CatalogManager,
    db_name: &str,
    dest_path: &Path,
    opts: &BackupOptions,
    objects: ExtendedCatalogObjects,
) -> CasResult<BackupHeaderInfo> {
    if db_name.trim().is_empty() {
        return Err(CasError::Invalid("database name cannot be empty".into()));
    }
    // SQL Server never creates the target directory (3201 + OS error 3 when it does not exist).
    check_backup_target(dest_path)?;
    for m in &opts.mirrors {
        check_backup_target(m)?;
    }

    let start_dt = cassql_core::det::now_utc();
    let backup_set_guid = opts
        .set_guid
        .clone()
        .unwrap_or_else(|| cassql_core::det::uuid_v4().to_string());
    let hist = crate::history::load_history(catalog.data_dir());
    let (db_created_ms, rec_model) = catalog
        .get_database(db_name)
        .map(|d| (d.created_at_ms, d.recovery_model.code()))
        .unwrap_or((0, 1));
    let is_copy_only = opts.copy_only || opts.backup_type == BackupType::CopyOnly;
    let kind_letter = match opts.backup_type {
        BackupType::TransactionLog => "L",
        BackupType::Differential => "I",
        _ => "D",
    };
    let (stripe_idx, stripe_cnt) = opts.stripe.unwrap_or((0, 1));

    // Export full DatabaseSnapshot from CatalogManager (falling back to current_database
    // if the caller created tables in the active DB and passed a custom logical backup name).
    let mut snapshot = if catalog.database_exists(db_name) {
        catalog.export_database_snapshot(db_name)?
    } else {
        let mut s = catalog.export_database_snapshot(catalog.current_database())?;
        s.database.name = db_name.to_string();
        s
    };

    let compatibility_level = snapshot.database.compatibility_level;
    let collation = snapshot.database.collation_name.clone();

    snapshot
        .tables
        .sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));

    let mut schema_set = BTreeSet::new();
    schema_set.insert("dbo".to_string());
    for sc in &snapshot.schemas {
        schema_set.insert(sc.name.clone());
    }

    let mut backup_tables = Vec::with_capacity(snapshot.tables.len());
    let mut table_data_list = Vec::with_capacity(snapshot.tables.len());
    let mut total_row_bytes: u64 = 0;

    for tm in &snapshot.tables {
        schema_set.insert(tm.schema.clone());
        let sk = if !tm.storage_key.is_empty() {
            tm.storage_key.clone()
        } else {
            format!("{}.{}", tm.schema, tm.name)
        };
        let rows = match opts.committed_rows.get(&sk) {
            Some(rows) => rows.clone(),
            None => catalog.storage_ref().scan_rows(&sk)?,
        };
        for r in &rows {
            total_row_bytes += r.len() as u64;
        }
        // BAK: stripe set => this file carries one contiguous slice of every table.
        let rows = if stripe_cnt > 1 {
            let (n, i, c) = (rows.len(), stripe_idx as usize, stripe_cnt as usize);
            rows[n * i / c..n * (i + 1) / c].to_vec()
        } else {
            rows
        };
        let mut cols = Vec::with_capacity(tm.columns.len());
        for c in &tm.columns {
            let raw_meta = serde_json::to_value(c).unwrap_or(serde_json::Value::Null);
            cols.push(BackupColumnRecord {
                name: c.name.clone(),
                type_name: c.type_name.clone(),
                nullable: c.nullable,
                is_pk: c.is_pk,
                raw_meta,
            });
        }
        backup_tables.push(BackupTableSchema {
            schema: tm.schema.clone(),
            name: tm.name.clone(),
            columns: cols,
        });
        table_data_list.push(BackupTableData {
            schema: tm.schema.clone(),
            name: tm.name.clone(),
            rows,
        });
    }

    // Serialize CSPG payload.
    let data_payload = CasSqlDataPayload {
        tables: table_data_list,
    };
    let raw_cspg = serde_json::to_vec(&data_payload)?;
    let raw_cspg_crc32 = crc32fast::hash(&raw_cspg);
    let uncompressed_data_bytes = raw_cspg.len() as u64;

    // Optional gzip compression.
    let after_compress = if opts.compression {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw_cspg)?;
        enc.finish()?
    } else {
        raw_cspg
    };

    // Optional AES-256-GCM encryption.
    let is_encrypted = opts.encryption_key.is_some();
    let final_cspg = if let Some(ref key) = opts.encryption_key {
        encrypt_aes256_gcm(key, db_name.as_bytes(), &after_compress)?
    } else {
        after_compress
    };

    let compressed_data_bytes = final_cspg.len() as u64;
    let stream_cspg_crc32 = crc32fast::hash(&final_cspg);

    let finish_dt = cassql_core::det::now_utc();
    // LSNs are microsecond clocks forced strictly above anything recorded before for this database.
    let floor = hist.max_lsn(db_name);
    let now_lsn = ((finish_dt.timestamp_micros().max(1)) as u64).max(floor + 2);
    let start_lsn = ((start_dt.timestamp_micros().max(1)) as u64).max(floor + 1);
    let full_base = hist.last_full(db_name, db_created_ms);
    let (first_lsn, db_backup_lsn) = match opts.backup_type {
        // a log backup starts where the previous log/full of the chain ended
        BackupType::TransactionLog => (
            hist.chain_tail(db_name, db_created_ms)
                .map(|b| b.last_lsn)
                .unwrap_or(start_lsn),
            full_base.map(|b| b.first_lsn).unwrap_or(0),
        ),
        BackupType::Differential => (
            full_base.map(|b| b.first_lsn).unwrap_or(start_lsn),
            full_base.map(|b| b.first_lsn).unwrap_or(0),
        ),
        _ => (start_lsn, start_lsn),
    };

    let backup_name = opts
        .name
        .clone()
        .unwrap_or_else(|| format!("{}-{} Backup", db_name, opts.backup_type.display_name()));
    let backup_description = opts.description.clone().unwrap_or_default();
    let media_name = opts
        .media_name
        .clone()
        .unwrap_or_else(|| format!("casSQL Media - {}", db_name));

    let data_file_size = total_row_bytes.max(65_536);
    let files = vec![
        BackupFileEntry {
            logical_name: db_name.to_string(),
            physical_name: format!("{}.mdf", db_name),
            file_type: "D".to_string(),
            file_group_name: Some("PRIMARY".to_string()),
            file_group_id: 1,
            size_bytes: data_file_size,
            max_size_bytes: -1,
            file_id: 1,
            create_lsn: 0,
            drop_lsn: 0,
            is_read_only: false,
            is_present: true,
        },
        BackupFileEntry {
            logical_name: format!("{}_log", db_name),
            physical_name: format!("{}_log.ldf", db_name),
            file_type: "L".to_string(),
            file_group_name: None,
            file_group_id: 0,
            size_bytes: 65_536,
            max_size_bytes: -1,
            file_id: 2,
            create_lsn: 0,
            drop_lsn: 0,
            is_read_only: false,
            is_present: true,
        },
    ];

    let metadata = CasSqlBackupMetadata {
        format_version: if snapshot.has_new_features() { BACKUP_FORMAT_VERSION } else { LEGACY_BACKUP_FORMAT_VERSION },
        backup_set_guid: backup_set_guid.clone(),
        db_name: db_name.to_string(),
        backup_name: backup_name.clone(),
        backup_description: backup_description.clone(),
        backup_type: opts.backup_type,
        is_copy_only,
        server_name: "casSQL".to_string(),
        user_name: opts.user_name.clone(),
        compatibility_level,
        collation: collation.clone(),
        backup_start_date: start_dt.to_rfc3339(),
        backup_finish_date: finish_dt.to_rfc3339(),
        first_lsn,
        last_lsn: now_lsn,
        checkpoint_lsn: start_lsn,
        database_backup_lsn: db_backup_lsn,
        uncompressed_data_bytes,
        compressed_data_bytes,
        is_compressed: opts.compression,
        is_encrypted,
        has_checksum: opts.checksum,
        files,
        schemas: schema_set.into_iter().collect(),
        tables: backup_tables,
        snapshot: Some(snapshot),
        objects,
        stripe_count: stripe_cnt,
        stripe_index: stripe_idx,
        encryptor: opts.encryptor.clone(),
        recovery_model: rec_model,
        database_creation_ms: db_created_ms,
        backup_kind: kind_letter.to_string(),
        expiration_date: opts.expire_date.clone(),
    };

    let csmd_bytes = serde_json::to_vec(&metadata)?;
    let csmd_crc32 = crc32fast::hash(&csmd_bytes);
    let csql_marker = if metadata.format_version == BACKUP_FORMAT_VERSION {
        br#"{"engine":"casSQL","format_version":3}"#
    } else {
        br#"{"engine":"casSQL","format_version":2}"#
    };
    let csck_bytes = CasSqlChecksums {
        csmd_crc32,
        cspg_stream_crc32: stream_cspg_crc32,
        cspg_raw_crc32: raw_cspg_crc32,
    }
    .encode();

    // Determine whether we create fresh (INIT or non-existent file) or append (NOINIT).
    let append_existing = if !opts.init && dest_path.exists() {
        let meta_fs = std::fs::metadata(dest_path).map_err(|e| os_open_err(dest_path, &e))?;
        if meta_fs.len() > 0 {
            let mut rf = File::open(dest_path).map_err(|e| os_open_err(dest_path, &e))?;
            Some(open_container(&mut rf, dest_path)?)
        } else {
            None
        }
    } else {
        None
    };

    let media_family_id: u32 = if let Some(ref existing) = append_existing {
        existing.tape.media_family_id
    } else {
        crc32fast::hash(backup_set_guid.as_bytes())
    };

    let mut mtf_writer = if let Some(ref existing) = append_existing {
        let f = OpenOptions::new().read(true).write(true).open(dest_path)?;
        MtfWriter::open_for_append(f, existing)?
    } else {
        let f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(dest_path)?;
        let tape = TapeDblk {
            common: CommonDblkHeader::new(DblkType::Tape, 0, 1),
            media_family_id,
            tape_attributes: 0,
            media_sequence_number: 1,
            password_encryption_algorithm: MTF_ENCRYPT_NONE,
            soft_filemark_block_size: 2, // 2 * 512 = 1024
            media_based_catalog_type: 0,
            media_name: media_name.clone(),
            media_description: backup_description.clone(),
            media_password: String::new(),
            software_name: CASSQL_SOFTWARE_NAME.to_string(),
            format_logical_block_size: MTF_DEFAULT_BLOCK_SIZE as u16,
            software_vendor_id: CASSQL_VENDOR_ID,
            media_date: MtfDateTime::from_utc(start_dt),
            mtf_major_version: 1,
        };
        MtfWriter::create(f, &tape)?
    };

    let mut sset_stream_attrs: u16 = 0;
    if opts.compression {
        sset_stream_attrs |= MTF_STREAM_COMPRESSED;
    }
    if is_encrypted {
        sset_stream_attrs |= MTF_STREAM_ENCRYPTED;
    }
    if opts.checksum {
        sset_stream_attrs |= MTF_STREAM_CHECKSUMMED;
    }

    let sset = SsetDblk {
        common: CommonDblkHeader::new(DblkType::Sset, 0, 0),
        sset_attributes: opts.backup_type.sset_attributes(),
        password_encryption_algorithm: if is_encrypted {
            MTF_ENCRYPT_CASSQL_AES256GCM
        } else {
            MTF_ENCRYPT_NONE
        },
        software_compression_algorithm: if opts.compression {
            MTF_COMPRESS_CASSQL_GZIP
        } else {
            MTF_COMPRESS_NONE
        },
        software_vendor_id: CASSQL_VENDOR_ID,
        data_set_number: mtf_writer.next_set_number(),
        data_set_name: backup_name.clone(),
        data_set_description: backup_description.clone(),
        data_set_password: String::new(),
        user_name: "sa".to_string(),
        physical_block_address: 0,
        media_write_date: MtfDateTime::from_utc(start_dt),
        software_major_version: cassql_core::version::PRODUCT_MAJOR,
        software_minor_version: cassql_core::version::PRODUCT_MINOR,
        time_zone: 0,
        mtf_minor_version: 0,
        media_catalog_version: 1,
    };

    let volb = VolbDblk {
        common: CommonDblkHeader::new(DblkType::Volb, 0, 0),
        volb_attributes: 0,
        device_name: "DISK".to_string(),
        volume_name: db_name.to_string(),
        machine_name: "casSQL".to_string(),
        media_write_date: MtfDateTime::from_utc(start_dt),
    };

    let mut streams = vec![
        MtfStreamWrite {
            stream_id: *b"CSQL",
            media_format_attributes: 0,
            encryption_algorithm: MTF_ENCRYPT_NONE,
            compression_algorithm: MTF_COMPRESS_NONE,
            payload: csql_marker,
        },
        MtfStreamWrite {
            stream_id: *b"CSMD",
            media_format_attributes: if opts.checksum {
                MTF_STREAM_CHECKSUMMED
            } else {
                0
            },
            encryption_algorithm: MTF_ENCRYPT_NONE,
            compression_algorithm: MTF_COMPRESS_NONE,
            payload: &csmd_bytes,
        },
        MtfStreamWrite {
            stream_id: *b"CSPG",
            media_format_attributes: sset_stream_attrs,
            encryption_algorithm: if is_encrypted {
                MTF_ENCRYPT_CASSQL_AES256GCM
            } else {
                MTF_ENCRYPT_NONE
            },
            compression_algorithm: if opts.compression {
                MTF_COMPRESS_CASSQL_GZIP
            } else {
                MTF_COMPRESS_NONE
            },
            payload: &final_cspg,
        },
    ];
    if opts.checksum {
        streams.push(MtfStreamWrite {
            stream_id: *b"CSCK",
            media_format_attributes: MTF_STREAM_CHECKSUMMED,
            encryption_algorithm: MTF_ENCRYPT_NONE,
            compression_algorithm: MTF_COMPRESS_NONE,
            payload: &csck_bytes,
        });
    }

    let (set_number, eset_pba) = mtf_writer.write_backup_set(sset, Some(volb), &streams)?;
    let f = mtf_writer.finish(eset_pba)?;
    f.sync_all()?;
    drop(f);
    // Every byte of the container is covered by a whole-file CRC32 (only with CHECKSUM).
    if opts.checksum {
        stamp_file_crc(dest_path)?;
    }
    for m in &opts.mirrors {
        std::fs::copy(dest_path, m).map_err(|e| os_open_err(m, &e))?;
    }
    let file_len = std::fs::metadata(dest_path).map(|m| m.len()).unwrap_or(0);

    let header = BackupHeaderInfo {
        backup_name,
        backup_description,
        backup_type: opts.backup_type.sql_code(),
        backup_type_name: opts.backup_type.display_name().to_string(),
        database_name: db_name.to_string(),
        server_name: "casSQL".to_string(),
        user_name: opts.user_name.clone(),
        position: set_number as usize,
        backup_start_date: metadata.backup_start_date,
        backup_finish_date: metadata.backup_finish_date,
        backup_size_bytes: uncompressed_data_bytes,
        // honest on-disk size of this device: what COMPRESSION really saved is visible here
        compressed_backup_size_bytes: if opts.compression { file_len } else { uncompressed_data_bytes },
        is_compressed: opts.compression,
        is_encrypted,
        is_copy_only,
        has_checksum: opts.checksum,
        compatibility_level,
        software_version_major: cassql_core::version::PRODUCT_MAJOR,
        software_version_minor: cassql_core::version::PRODUCT_MINOR,
        first_lsn,
        last_lsn: now_lsn,
        checkpoint_lsn: start_lsn,
        database_backup_lsn: db_backup_lsn,
        backup_set_guid,
        media_family_id,
        source_format: BackupSourceFormat::CasSqlMtf,
        collation,
        backup_kind: metadata.backup_kind.clone(),
        database_creation_ms: metadata.database_creation_ms,
        recovery_model: metadata.recovery_model,
        expiration_date: metadata.expiration_date.clone(),
        stripe_count: metadata.stripe_count,
        database_version: cassql_core::version::DATABASE_INTERNAL_VERSION,
    };

    if opts.record_history {
        let dev = |p: &Path| p.display().to_string();
        let rec = crate::history::BackupRecord {
            backup_set_id: 0,
            backup_set_uuid: header.backup_set_guid.clone(),
            media_set_id: 0,
            media_uuid: format!("{:08x}", header.media_family_id),
            media_name: media_name.clone(),
            media_description: header.backup_description.clone(),
            software_name: CASSQL_SOFTWARE_NAME.to_string(),
            media_date: start_dt.to_rfc3339(),
            position: header.position as i32,
            name: header.backup_name.clone(),
            description: header.backup_description.clone(),
            user_name: header.user_name.clone(),
            server_name: header.server_name.clone(),
            database_name: header.database_name.clone(),
            backup_type: kind_letter.to_string(),
            is_copy_only,
            is_compressed: header.is_compressed,
            has_checksum: header.has_checksum,
            recovery_model: rec_model,
            collation: header.collation.clone(),
            compatibility_level: header.compatibility_level,
            first_lsn: header.first_lsn,
            last_lsn: header.last_lsn,
            checkpoint_lsn: header.checkpoint_lsn,
            database_backup_lsn: header.database_backup_lsn,
            database_creation_ms: db_created_ms,
            backup_start_date: header.backup_start_date.clone(),
            backup_finish_date: header.backup_finish_date.clone(),
            backup_size: header.backup_size_bytes,
            compressed_backup_size: header.compressed_backup_size_bytes,
            device: dev(dest_path),
            extra_devices: opts
                .all_devices
                .iter()
                .filter(|d| **d != dev(dest_path))
                .cloned()
                .collect(),
            mirrors: opts.mirrors.iter().map(|m| dev(m)).collect(),
            logical_device: opts.logical_device.clone(),
            files: metadata.files.clone(),
        };
        crate::history::append_backup(catalog.data_dir(), rec)?;
    }
    Ok(header)
}

/// `RESTORE HEADERONLY`: inspect all backup sets in an MTF `.bak` file (both casSQL & MSSQL).
pub fn restore_headeronly(backup_path: &Path) -> CasResult<Vec<BackupHeaderInfo>> {
    if let Some(ms) = crate::msbak::MsBackup::open_metadata(backup_path)? {
        return Ok(ms.headers());
    }
    let mut f = open_backup_file(backup_path)?;
    let container = open_container(&mut f, backup_path)?;
    let mut headers = Vec::with_capacity(container.sets.len());

    for set in &container.sets {
        headers.push(build_header_info(&mut f, &container, set)?);
    }
    Ok(headers)
}

/// Falta o fim de um conjunto ou do arquivo: a gravação foi interrompida, ou o arquivo foi cortado. O CRC do arquivo inteiro fica
/// no bloco final, e um conjunto posterior pode ter sumido.
fn is_incomplete(container: &MtfContainer) -> bool {
    container.is_cassql_backup() && (container.eotm.is_none() || container.sets.iter().any(|set| set.eset.is_none()))
}

/// O arquivo de backup do casSQL está sem o fim?
pub fn backup_is_incomplete(backup_path: &Path) -> CasResult<bool> {
    Ok(is_incomplete(&open_container(&mut open_backup_file(backup_path)?, backup_path)?))
}

/// Certificado de servidor que cifrou o conjunto `file_number` (a partir de 1). `None`: não cifrado, ou não é do casSQL.
pub fn backup_encryptor(backup_path: &Path, file_number: usize) -> CasResult<Option<String>> {
    let mut f = open_backup_file(backup_path)?;
    let container = open_container(&mut f, backup_path)?;
    let set = container.sets.get(file_number.saturating_sub(1));
    let Some(csmd) = set.and_then(|set| set.find_stream(b"CSMD")) else { return Ok(None) };
    Ok(parse_csmd(&read_stream_data(&mut f, csmd)?)?.encryptor)
}

/// `RESTORE FILELISTONLY`: list logical & physical files in backup set `file_number` (1-based).
pub fn restore_filelistonly(
    backup_path: &Path,
    file_number: usize,
) -> CasResult<Vec<BackupFileEntry>> {
    if let Some(ms) = crate::msbak::MsBackup::open_metadata(backup_path)? {
        return ms.file_list(file_number);
    }
    let mut f = open_backup_file(backup_path)?;
    let container = open_container(&mut f, backup_path)?;
    let set = container.get_set(file_number.max(1))?;

    if let Some(csmd) = set.find_stream(b"CSMD") {
        let bytes = read_stream_data(&mut f, csmd)?;
        let meta = parse_csmd(&bytes)?;
        return Ok(meta.files);
    }

    // External Microsoft SQL Server MTF backup: extract FileHeader (Page 0, type 15) pages from MQDA.
    if let Some(mqda_ref) = set.find_stream(b"MQDA") {
        if set.has_encryption() {
            return Err(CasError::Permission(
                "external SQL Server backup MQDA stream is encrypted; cannot list files without decryption key"
                    .into(),
            ));
        }
        let mqda = read_stream_data(&mut f, mqda_ref)?;
        let summary = scan_mqda_pages(&mqda);
        if !summary.file_headers.is_empty() {
            let entries = summary
                .file_headers
                .into_iter()
                .map(|fh| BackupFileEntry {
                    logical_name: if fh.logical_name.is_empty() {
                        format!("File_{}", fh.file_id)
                    } else {
                        fh.logical_name
                    },
                    physical_name: fh.physical_name,
                    file_type: if fh.file_id == 2 { "L" } else { "D" }.to_string(),
                    file_group_name: if fh.file_id == 2 {
                        None
                    } else {
                        Some("PRIMARY".to_string())
                    },
                    file_group_id: (fh.file_id != 2) as u32,
                    size_bytes: (fh.size_pages as u64) * 8192,
                    max_size_bytes: -1,
                    file_id: fh.file_id as u32,
                    create_lsn: fh.lsn.vlf_seq as u64,
                    drop_lsn: 0,
                    is_read_only: false,
                    is_present: true,
                })
                .collect();
            return Ok(entries);
        }
        return Err(CasError::NotImplemented(format!(
            "external SQL Server MQDA stream ({} bytes, compressed={}) did not contain readable uncompressed FileHeader (Page 0, type 15) pages",
            mqda.len(),
            set.has_compression()
        )));
    }

    Err(CasError::Storage(
        "backup set contains neither casSQL CSMD metadata nor SQL Server MQDA data stream".into(),
    ))
}

/// `RESTORE LABELONLY`: read the MTF `TAPE` media label block.
pub fn restore_labelonly(backup_path: &Path) -> CasResult<BackupLabelInfo> {
    if let Some(ms) = crate::msbak::MsBackup::open_metadata(backup_path)? {
        return Ok(ms.label());
    }
    let mut f = open_backup_file(backup_path)?;
    let container = open_container(&mut f, backup_path)?;
    Ok(BackupLabelInfo {
        media_name: container.tape.media_name.clone(),
        media_set_id: format!("{:08x}", container.tape.media_family_id),
        media_family_id: container.tape.media_family_id,
        family_count: 1,
        family_sequence_number: 1,
        media_sequence_number: container.tape.media_sequence_number,
        media_label_present: !container.tape.media_name.is_empty(),
        media_description: container.tape.media_description.clone(),
        software_name: container.tape.software_name.clone(),
        software_vendor_id: container.tape.software_vendor_id,
        mtf_major_version: container.tape.mtf_major_version,
        block_size: container.block_size,
        media_date: container.tape.media_date.to_iso_string(),
        backup_set_count: container.sets.len(),
        is_compressed: false,
    })
}

/// `RESTORE VERIFYONLY`: validate MTF structure, header checksums, truncation, and CRC32 / page checksums.
pub fn restore_verifyonly(backup_path: &Path, file_number: usize) -> CasResult<VerifyResult> {
    restore_verifyonly_opts(backup_path, file_number, false)
}

/// BAK: `RESTORE VERIFYONLY [WITH CHECKSUM]`. With `require_checksum` a set without checksums is 3187.
pub fn restore_verifyonly_opts(
    backup_path: &Path,
    file_number: usize,
    require_checksum: bool,
) -> CasResult<VerifyResult> {
    if let Some(ms) = crate::msbak::MsBackup::open(backup_path)? {
        return ms.verify(file_number, require_checksum);
    }
    let mut f = open_backup_file(backup_path)?;
    let container = open_container(&mut f, backup_path)?;
    if is_incomplete(&container) {
        return Err(CasError::Storage(format!("backup verification failed: '{}' is incomplete, its closing blocks are missing", backup_path.display())));
    }
    let checked_file_number = file_number.max(1);
    let set = container.get_set(checked_file_number).map_err(|_| {
        sql_err(
            3013,
            format!(
                "Cannot restore FILE = {}: the backup device '{}' only holds {} backup set(s).",
                checked_file_number,
                backup_path.display(),
                container.sets.len()
            ),
        )
    })?;
    let source_format = detect_source_format(&container, set);
    let mut warnings = container.warnings.clone();

    if set.is_cassql_format() {
        let csmd_ref = set.find_stream(b"CSMD").ok_or_else(|| {
            CasError::Storage("corrupted casSQL backup: missing CSMD metadata stream".into())
        })?;
        let cspg_ref = set.find_stream(b"CSPG").ok_or_else(|| {
            CasError::Storage("corrupted casSQL backup: missing CSPG data stream".into())
        })?;
        let csmd_bytes = read_stream_data(&mut f, csmd_ref)?;
        let cspg_bytes = read_stream_data(&mut f, cspg_ref)?;
        let meta = parse_csmd(&csmd_bytes)?;
        if require_checksum && !meta.has_checksum {
            return Err(no_checksum_err());
        }
        // whole-file CRC32: any altered byte of the container is detected here
        let file_crc_ok = verify_file_crc(backup_path, &container)?;

        let mut checksum_verified = file_crc_ok;
        let csck = if let Some(csck_ref) = set.find_stream(b"CSCK") {
            let csck_bytes = read_stream_data(&mut f, csck_ref)?;
            let cks = CasSqlChecksums::decode(&csck_bytes)?;
            let actual_csmd = crc32fast::hash(&csmd_bytes);
            if actual_csmd != cks.csmd_crc32 {
                return Err(CasError::Storage(format!(
                    "backup verification failed: CSMD metadata CRC32 mismatch (expected 0x{:08X}, got 0x{:08X})",
                    cks.csmd_crc32, actual_csmd
                )));
            }
            let actual_cspg = crc32fast::hash(&cspg_bytes);
            if actual_cspg != cks.cspg_stream_crc32 {
                return Err(CasError::Storage(format!(
                    "backup verification failed: CSPG data stream CRC32 mismatch (expected 0x{:08X}, got 0x{:08X})",
                    cks.cspg_stream_crc32, actual_cspg
                )));
            }
            checksum_verified = true;
            Some(cks)
        } else {
            None
        };

        // If unencrypted, also verify decompression and payload deserialization!
        if !meta.is_encrypted {
            let raw = if meta.is_compressed {
                decompress_gzip(&cspg_bytes)?
            } else {
                cspg_bytes
            };
            if let Some(cks) = csck {
                let actual_raw = crc32fast::hash(&raw);
                if actual_raw != cks.cspg_raw_crc32 {
                    return Err(CasError::Storage(format!(
                        "backup verification failed: uncompressed CSPG CRC32 mismatch (expected 0x{:08X}, got 0x{:08X})",
                        cks.cspg_raw_crc32, actual_raw
                    )));
                }
            }
            let _: CasSqlDataPayload = serde_json::from_slice(&raw)?;
        }

        return Ok(VerifyResult {
            valid: true,
            backup_set_count: container.sets.len(),
            checked_file_number,
            source_format,
            checksum_verified,
            is_compressed: meta.is_compressed,
            is_encrypted: meta.is_encrypted,
            message: format!(
                "The backup set on file {} ('{}') is valid (casSQL MTF 1.0, {} tables).",
                checked_file_number,
                meta.db_name,
                meta.tables.len()
            ),
            warnings,
        });
    }

    // External Microsoft SQL Server MTF verification
    let mut checksum_verified = false;
    let mut page_msg = String::new();
    if let Some(mqda_ref) = set.find_stream(b"MQDA") {
        let mqda = read_stream_data(&mut f, mqda_ref)?;
        if set.has_encryption() {
            warnings.push(
                "MQDA stream is encrypted with SQL Server encryption; inner page checksums could not be verified without key"
                    .into(),
            );
        } else if set.has_compression() {
            warnings.push(
                "MQDA stream uses SQL Server native compression; inner 8KB page checksums require SQL Server decompressor"
                    .into(),
            );
        } else {
            let summary = scan_mqda_pages(&mqda);
            if summary.checksum_invalid_pages > 0 {
                return Err(CasError::Storage(format!(
                    "SQL Server MQDA verification failed: {} page(s) failed SQL Server 16-sector checksum validation",
                    summary.checksum_invalid_pages
                )));
            }
            checksum_verified = summary.checksum_valid_pages > 0;
            page_msg = format!(
                " Scanned {} 8KB SQL Server page(s) ({} valid checksums).",
                summary.valid_pages_found, summary.checksum_valid_pages
            );
        }
    }

    Ok(VerifyResult {
        valid: true,
        backup_set_count: container.sets.len(),
        checked_file_number,
        source_format,
        checksum_verified,
        is_compressed: set.has_compression(),
        is_encrypted: set.has_encryption(),
        message: format!(
            "MTF 1.0 container structure on file {} verified ({} DBLK/stream headers valid).{}",
            checked_file_number,
            set.streams.len(),
            page_msg
        ),
        warnings,
    })
}

/// Complete recovery of a database previously restored with `WITH NORECOVERY` or `WITH STANDBY`,
/// bringing it ONLINE (`RESTORE DATABASE db WITH RECOVERY`).
pub fn complete_recovery(target_dir: &Path) -> CasResult<RestoreReport> {
    recover_pending_restore(target_dir)?;
    // legacy entry point: the (single) database that is still waiting in `target_dir`
    let db = std::fs::read_dir(target_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("restore_state_") && n.ends_with(".json")
        })
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<PendingRestoreState>(&s).ok())
        .find(|s| s.state != "ONLINE")
        .map(|s| s.db_name);
    match db {
        Some(db) => complete_recovery_db(target_dir, &db),
        None => Err(CasError::Invalid(format!(
            "no pending NORECOVERY/STANDBY restore state found in {}",
            target_dir.display()
        ))),
    }
}

/// `RESTORE DATABASE <db> WITH RECOVERY` (no FROM): brings a RESTORING/STANDBY database ONLINE.
pub fn complete_recovery_db(target_dir: &Path, db: &str) -> CasResult<RestoreReport> {
    recover_pending_restore(target_dir)?;
    let started = Instant::now();
    let state_path = target_dir.join(state_file_name(db));
    let mut state: PendingRestoreState = read_state(target_dir, db).ok_or_else(|| {
        sql_err(
            3153,
            format!("The database '{}' is already fully recovered.", db),
        )
    })?;
    if state.state == "ONLINE" {
        return Err(sql_err(
            3153,
            format!("The database '{}' is already fully recovered.", db),
        ));
    }
    state.state = "ONLINE".to_string();
    state.updated_at = cassql_core::det::now_utc().to_rfc3339();
    atomic_write_json(&state_path, &state)?;

    let mut catalog = CatalogManager::open(target_dir.to_path_buf())?;
    if catalog.database_exists(&state.db_name) {
        catalog.alter_database_state(&state.db_name, DatabaseState::Online)?;
        let ua = catalog
            .get_database(&state.db_name)
            .map(|d| d.user_access.clone())
            .unwrap_or_default();
        // leaving STANDBY: writable again
        catalog.alter_database_access(&state.db_name, false, &ua)?;
    }

    let tables = if catalog.database_exists(&state.db_name) {
        catalog.all_tables_in_db(&state.db_name).cloned().collect()
    } else {
        catalog.list_tables(None)
    };
    let mut total_rows = 0usize;
    let mut total_indexes = 0usize;
    for t in &tables {
        let sk = if !t.storage_key.is_empty() {
            t.storage_key.clone()
        } else {
            format!("{}.{}", t.schema, t.name)
        };
        total_rows += catalog.storage_ref().scan_rows(&sk)?.len();
        total_indexes += t.indexes.len();
    }

    let views_restored = catalog.list_views_in_db(&state.db_name, None).len();
    let procedures_restored = catalog.list_procedures_in_db(&state.db_name, None).len();
    let functions_restored = catalog.list_functions_in_db(&state.db_name, None).len();
    let triggers_restored = catalog.list_triggers_in_db(&state.db_name, None).len();

    Ok(RestoreReport {
        backup_set_guid: state.applied_backup_guids.last().cloned().unwrap_or_default(),
        backup_kind: String::new(),
        restored_files: Vec::new(),
        db_name: state.db_name,
        target_dir: target_dir.display().to_string(),
        recovery_state: "ONLINE".to_string(),
        tables_restored: tables.len(),
        rows_restored: total_rows,
        indexes_restored: total_indexes,
        views_restored,
        procedures_restored,
        functions_restored,
        triggers_restored,
        warnings: Vec::new(),
        duration_ms: started.elapsed().as_millis() as u64,
        source_format: BackupSourceFormat::CasSqlMtf,
    })
}

pub fn complete_recovery_with_broker(target_dir: &Path, db: &str, option: BrokerDatabaseOption, capacity: usize)
    -> CasResult<(RestoreReport, CatalogManager)> {
    recover_pending_restore(target_dir)?;
    let stage_dir = target_dir.join(format!(".restore-{}", Uuid::new_v4()));
    std::fs::create_dir(&stage_dir)?;
    let result = (|| {
        copy_engine_files(target_dir, &stage_dir)?;
        let extended = target_dir.join("extended_catalog.json");
        if extended.try_exists()? { std::fs::copy(extended, stage_dir.join("extended_catalog.json"))?; }
        else { atomic_write_json(&stage_dir.join("extended_catalog.json"), &serde_json::json!({}))?; }
        let state = state_file_name(db);
        std::fs::copy(target_dir.join(&state), stage_dir.join(&state))?;
        let mut report = complete_recovery_db(&stage_dir, db)?;
        report.target_dir = target_dir.display().to_string();
        let mut staged = CatalogManager::open_for_restore(stage_dir.clone(), capacity)?;
        cassql_catalog::restore_broker(&mut staged, db, option)?;
        staged.storage().checkpoint()?;
        drop(staged);
        let opts = RestoreOptions { target_db_name: Some(db.into()), broker: Some(option), ..RestoreOptions::default() };
        let catalog = commit_staged_restore(&stage_dir, target_dir, &report, capacity, &opts)?;
        Ok((report, catalog))
    })();
    if let Err(error) = std::fs::remove_dir_all(&stage_dir) {
        tracing::warn!(%error, "Falha ao limpar staging da recuperação do RESTORE");
    }
    result
}

/// Full native restore engine supporting casSQL MTF `.bak` files (with `FILE = n`, `MOVE`,
/// `REPLACE`, `RECOVERY`/`NORECOVERY`/`STANDBY`, gzip compression, CRC32 checksum, AES-256-GCM
/// decryption) and honest binary analysis of external Microsoft SQL Server MTF `.bak` files.
pub fn restore_database_full(
    backup_path: &Path,
    target_dir: &Path,
    opts: &RestoreOptions,
) -> CasResult<RestoreReport> {
    restore_database_live(backup_path, target_dir, opts, 256).map(|(report, _)| report)
}

pub fn restore_database_live(
    backup_path: &Path,
    target_dir: &Path,
    opts: &RestoreOptions,
    capacity: usize,
) -> CasResult<(RestoreReport, CatalogManager)> {
    std::fs::create_dir_all(target_dir)?;
    recover_pending_restore(target_dir)?;
    let stage_dir = target_dir.join(format!(".restore-{}", Uuid::new_v4()));
    std::fs::create_dir(&stage_dir)?;
    let result = (|| {
        copy_engine_files(target_dir, &stage_dir)?;
        let report = restore_database_full_in_dir(backup_path, target_dir, &stage_dir, opts)?;
        let catalog = commit_staged_restore(&stage_dir, target_dir, &report, capacity, opts)?;
        Ok((report, catalog))
    })();
    if let Err(e) = std::fs::remove_dir_all(&stage_dir) {
        tracing::warn!(error = %e, "Falha ao limpar staging do RESTORE");
    }
    result
}

fn copy_engine_files(source_dir: &Path, stage_dir: &Path) -> CasResult<()> {
    for name in RESTORE_FILES.into_iter().chain(["indexes.dirty"]) {
        let src = source_dir.join(name);
        match src.symlink_metadata() {
            Ok(m) if m.is_file() => {
                std::fs::copy(src, stage_dir.join(name))?;
            }
            Ok(_) => return Err(CasError::Storage(format!("Arquivo de catálogo inválido: {name}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn invalid_pages(catalog: &CatalogManager) -> CasResult<BTreeSet<u64>> {
    Ok(catalog.storage_ref().verify_all_pages()?.corrupt_pages.into_iter().map(|page| page.page_id).collect())
}

/// Recusa só o que o RESTORE estragou ou o banco restaurado usa: a página que já era inválida em outro lugar fica como está.
fn verify_staged_pages(
    staged: &CatalogManager,
    db_name: &str,
    invalid_before: &BTreeSet<u64>,
    warnings: &mut Vec<String>,
) -> CasResult<()> {
    let invalid_after = invalid_pages(staged)?;
    let restored_unreadable = staged.all_tables_in_db(db_name)
        .any(|table| staged.storage_ref().scan_rows(&table.storage_key).is_err());
    if restored_unreadable || !invalid_after.is_subset(invalid_before) {
        return Err(CasError::Storage("Páginas inválidas no staging do RESTORE".into()));
    }
    if !invalid_after.is_empty() {
        warnings.push("Há dados ilegíveis fora do banco restaurado.".into());
    }
    Ok(())
}

fn restore_database_full_in_dir(
    backup_path: &Path,
    target_dir: &Path,
    stage_dir: &Path,
    opts: &RestoreOptions,
) -> CasResult<RestoreReport> {
    let started = Instant::now();
    if crate::msbak::MsBackup::open_metadata(backup_path)?.is_some() {
        // the rows go through the SQL engine, not this file-level path: see `cassql-exec::attach`
        return Err(CasError::NotImplemented(
            "Microsoft SQL Server backups are restored with the RESTORE DATABASE statement".into(),
        ));
    }
    let mut f = open_backup_file(backup_path)?;
    let container = open_container(&mut f, backup_path)?;
    let file_num = opts.file_number.max(1);
    let set = container.get_set(file_num).map_err(|_| {
        sql_err(
            3013,
            format!(
                "Cannot restore FILE = {}: the backup device '{}' only holds {} backup set(s).",
                file_num,
                backup_path.display(),
                container.sets.len()
            ),
        )
    })?;
    let source_format = detect_source_format(&container, set);

    // Handle external Microsoft SQL Server MTF .bak honestly: never fake or silently drop data!
    if !set.is_cassql_format() {
        return handle_external_sql_server_restore(&mut f, &container, set, opts);
    }

    let csmd_ref = set.find_stream(b"CSMD").ok_or_else(|| {
        CasError::Storage("casSQL backup set is missing CSMD metadata stream".into())
    })?;
    let cspg_ref = set.find_stream(b"CSPG").ok_or_else(|| {
        CasError::Storage("casSQL backup set is missing CSPG data stream".into())
    })?;

    let csmd_bytes = read_stream_data(&mut f, csmd_ref)?;
    let cspg_bytes = read_stream_data(&mut f, cspg_ref)?;

    // Validate CSCK CRC32 checksums before decrypt/decompress when requested.
    let csck = if let Some(csck_ref) = set.find_stream(b"CSCK") {
        Some(CasSqlChecksums::decode(&read_stream_data(&mut f, csck_ref)?)?)
    } else {
        None
    };
    // 824 for damaged metadata (same number as VERIFYONLY) and 3187 for WITH CHECKSUM without checksums.
    let meta_pre = parse_csmd(&csmd_bytes)?;
    if opts.require_checksum && !meta_pre.has_checksum {
        return Err(no_checksum_err());
    }
    if opts.checksum {
        // whole-file CRC32 (covers every byte, padding and trailer included)
        verify_file_crc(backup_path, &container)?;
    }

    // BAK: stripe set => the other devices carry the remaining row slices of every table.
    let mut extra_payloads: Vec<(u32, CasSqlDataPayload)> = Vec::new();
    if meta_pre.stripe_count > 1 {
        for p in &opts.extra_sources {
            let mut ff = open_backup_file(p)?;
            let cc = open_container(&mut ff, p)?;
            let ss = cc.get_set(file_num).map_err(|_| {
                sql_err(3013, format!("Stripe device '{}' has no backup set FILE = {}.", p.display(), file_num))
            })?;
            let mm_ref = ss
                .find_stream(b"CSMD")
                .ok_or_else(|| CasError::Storage("stripe device is missing CSMD".into()))?;
            let mm = parse_csmd(&read_stream_data(&mut ff, mm_ref)?)?;
            if mm.backup_set_guid != meta_pre.backup_set_guid {
                return Err(sql_err(
                    3231,
                    format!("The media family on device '{}' belongs to a different media set.", p.display()),
                ));
            }
            if opts.checksum {
                verify_file_crc(p, &cc)?;
            }
            let data_ref = ss
                .find_stream(b"CSPG")
                .ok_or_else(|| CasError::Storage("stripe device is missing CSPG".into()))?;
            let data = read_stream_data(&mut ff, data_ref)?;
            extra_payloads.push((mm.stripe_index, decode_cspg(&data, &mm, opts, file_num)?));
        }
        let have = 1 + extra_payloads.len();
        if have < meta_pre.stripe_count as usize
            || (0..meta_pre.stripe_count).any(|i| {
                i != meta_pre.stripe_index && !extra_payloads.iter().any(|(j, _)| *j == i)
            })
        {
            return Err(sql_err(
                3231,
                format!(
                    "The media set has {} families, but only {} were provided to RESTORE. All the devices of the stripe set must be specified.",
                    meta_pre.stripe_count, have
                ),
            ));
        }
    }

    if opts.checksum {
        if let Some(cks) = csck {
            let actual_csmd = crc32fast::hash(&csmd_bytes);
            if actual_csmd != cks.csmd_crc32 {
                return Err(CasError::Storage(format!(
                    "CSMD metadata CRC32 mismatch: expected 0x{:08X}, got 0x{:08X}",
                    cks.csmd_crc32, actual_csmd
                )));
            }
            let actual_cspg = crc32fast::hash(&cspg_bytes);
            if actual_cspg != cks.cspg_stream_crc32 {
                return Err(CasError::Storage(format!(
                    "CSPG data stream CRC32 mismatch: expected 0x{:08X}, got 0x{:08X}",
                    cks.cspg_stream_crc32, actual_cspg
                )));
            }
        }
    }

    let meta = meta_pre;
    let db_name = opts
        .target_db_name
        .clone()
        .unwrap_or_else(|| meta.db_name.clone());

    // BAK: logical files always go to the MOVE destinations; the catalog stays in `target_dir`.
    let restored_files = resolve_restored_files(&meta, &db_name, opts)?;
    let effective_dir = stage_dir.to_path_buf();

    let mut payload = decode_cspg_checked(cspg_bytes, &meta, opts, file_num, csck)?;
    for (_, extra) in extra_payloads {
        for t in extra.tables {
            if let Some(dst) = payload
                .tables
                .iter_mut()
                .find(|d| d.schema.eq_ignore_ascii_case(&t.schema) && d.name.eq_ignore_ascii_case(&t.name))
            {
                // slices were cut in order: stripe index order == original row order
                dst.rows.extend(t.rows);
            }
        }
    }

    let kind = if meta.backup_kind.is_empty() {
        match meta.backup_type {
            BackupType::TransactionLog => "L",
            BackupType::Differential => "I",
            _ => "D",
        }
        .to_string()
    } else {
        meta.backup_kind.clone()
    };

    // Existing state of THIS database (restore_state_<db>.json) and its catalog entry.
    let state_path = target_dir.join(state_file_name(&db_name));
    if state_path.is_symlink() {
        return Err(CasError::Storage("Estado de restauração inválido".into()));
    }
    let existing_state = match std::fs::read(state_path) {
        Ok(bytes) => {
            let state: PendingRestoreState = serde_json::from_slice(&bytes)?;
            if !state.db_name.eq_ignore_ascii_case(&db_name) {
                return Err(CasError::Storage("Estado de restauração pertence a outro banco".into()));
            }
            Some(state)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let mut catalog = CatalogManager::open_for_restore(effective_dir.clone(), 256)?;
    let invalid_before = invalid_pages(&catalog)?;
    let existing_db = catalog.get_database(&db_name).cloned();
    // RESTORING (NORECOVERY) or STANDBY (online + read-only, waiting for more logs)
    let is_continuing_chain = existing_db
        .as_ref()
        .map(|d| d.state == DatabaseState::Restoring)
        .unwrap_or(false)
        || existing_state.as_ref().map(|s| s.state == "STANDBY").unwrap_or(false);

    if opts.is_log_restore && kind != "L" {
        return Err(sql_err(
            3153,
            "The backup set is not a transaction log backup. RESTORE LOG can only be used with log backups.",
        ));
    }
    if !opts.is_log_restore && kind == "L" {
        return Err(sql_err(
            3153,
            "This backup set is a transaction log backup. Use RESTORE LOG to apply it (RESTORE DATABASE only accepts full or differential backups).",
        ));
    }

    if opts.is_log_restore || kind == "I" {
        // a log or differential backup needs a database waiting in RESTORING/STANDBY
        if !is_continuing_chain {
            return Err(sql_err(
                if existing_db.is_some() { 3117 } else { 4319 },
                if existing_db.is_some() {
                    "The log or differential backup cannot be restored because no files are ready to rollforward."
                        .to_string()
                } else {
                    format!(
                        "RESTORE cannot continue: database '{}' does not exist or has no full database restore in progress (RESTORE DATABASE ... WITH NORECOVERY).",
                        db_name
                    )
                },
            ));
        }
        let st = existing_state.as_ref();
        // the chain must contain the full backup this differential/log was taken after
        let base = st.map(|s| s.database_backup_lsn).unwrap_or(0);
        if kind == "I" && meta.database_backup_lsn != base {
            return Err(sql_err(
                3136,
                "This differential backup cannot be restored because the database has not been restored to the correct earlier state.",
            ));
        }
        if opts.is_log_restore {
            let last = st.map(|s| s.last_lsn).unwrap_or(0);
            if meta.first_lsn > last {
                return Err(sql_err(
                    4305,
                    format!(
                        "The log in this backup set begins at LSN {}, which is too recent to apply to the database. An earlier log backup that includes LSN {} can be restored.",
                        meta.first_lsn, last
                    ),
                ));
            }
            if meta.last_lsn <= last {
                return Err(sql_err(
                    4326,
                    format!(
                        "The log in this backup set terminates at LSN {}, which is too early to apply to the database. A more recent log backup that includes LSN {} can be restored.",
                        meta.last_lsn, last
                    ),
                ));
            }
        }
    } else if existing_db.is_some() && !opts.replace && !is_continuing_chain {
        // overwriting a database: 3154 when the backup is of another database, 3159 when it is the same one
        if !meta.db_name.eq_ignore_ascii_case(&db_name) {
            return Err(sql_err(
                3154,
                format!(
                    "The backup set holds a backup of a database other than the existing '{}' database.",
                    db_name
                ),
            ));
        }
        return Err(sql_err(
            3159,
            format!(
                "The tail of the log for the database \"{}\" has not been backed up. Use BACKUP LOG WITH NORECOVERY to back up the log if it contains work you do not want to lose. Use the WITH REPLACE or WITH STOPAT clause of the RESTORE statement to just overwrite the contents of the log.",
                db_name
            ),
        ));
    }

    // STOPAT / STOPATMARK
    let mut stop_reached = false;
    if let Some(ref mark) = opts.stop_mark {
        return Err(sql_err(
            4344,
            format!("The log mark '{}' was not found: marked transactions are not supported.", mark),
        ));
    }
    let mut warnings = container.warnings.clone();
    if let Some(ref stop_at) = opts.stop_at {
        let stop = parse_stop_at(stop_at).ok_or_else(|| {
            sql_err(
                241,
                format!("Conversion failed when converting date and/or time from character string ('{}').", stop_at),
            )
        })?;
        if opts.is_log_restore || kind == "I" {
            if (meta.first_lsn as i64) > stop {
                // the whole backup set was taken after the stop point
                return Err(sql_err(
                    4338,
                    "The STOPAT clause specifies a point too early to allow this backup set to be restored. Choose a different stop point or use RESTORE DATABASE WITH RECOVERY to recover at the current point.",
                ));
            }
            if (meta.last_lsn as i64) > stop {
                stop_reached = true;
                warnings.push(
                    "This backup set contains records that were logged after the designated point in time; the database is left in the restoring state."
                        .to_string(),
                );
            }
        } else if (meta.first_lsn as i64) > stop {
            return Err(sql_err(
                4338,
                "The STOPAT clause specifies a point too early to allow this backup set to be restored. Choose a different stop point or use RESTORE DATABASE WITH RECOVERY to recover at the current point.",
            ));
        }
    }

    let mut tables_restored = 0usize;
    let mut rows_restored = 0usize;
    let mut indexes_restored = meta.objects.indexes.len();
    let mut views_restored = meta.objects.views.len();
    let mut procedures_restored = meta.objects.procedures.len();
    let mut functions_restored = meta.objects.functions.len();
    let mut triggers_restored = meta.objects.triggers.len();

    // ponytail: log/differential sets are full snapshots (no row-level log), so STOPAT inside one cannot be
    // replayed up to the instant; the database stays at the end of the previous set of the chain.
    if !stop_reached {
        let mut expected = BTreeSet::new();
        for t in &meta.tables {
            expected.insert((t.schema.to_ascii_lowercase(), t.name.to_ascii_lowercase()));
        }
        if expected.len() != meta.tables.len() || payload.tables.iter().any(|t| {
            !expected.remove(&(t.schema.to_ascii_lowercase(), t.name.to_ascii_lowercase()))
        }) || !expected.is_empty() {
            return Err(CasError::Storage("Tabelas do backup divergentes do catálogo".into()));
        }
    }
    if stop_reached {
        // nothing to apply
    } else if let Some(mut snap) = meta.snapshot.clone() {
        if opts.broker.is_none() {
            if let Some(broker) = snap.database.broker.as_mut() { broker.enabled = false; }
        }
        // O backup não inclui o catálogo de segurança. Nome e ID isolados não provam que o
        // principal no destino é o mesmo, inclusive para backups externos com o nome original.
        let mut owner_reset = snap.reset_schema_owners();
        for assembly in &mut snap.database.assemblies {
            if assembly.principal_id != 1 || !assembly.owner.eq_ignore_ascii_case("dbo") {
                assembly.owner = "dbo".into();
                assembly.principal_id = 1;
                owner_reset = true;
            }
        }
        if let Some(broker) = snap.database.broker.as_mut() {
            for principal in broker.services.iter_mut().map(|item| &mut item.principal_id)
                .chain(broker.contracts.iter_mut().map(|item| &mut item.principal_id))
                .chain(broker.message_types.iter_mut().map(|item| &mut item.principal_id))
                .chain(broker.routes.iter_mut().flatten().map(|item| &mut item.principal_id))
                .chain(broker.remote_bindings.iter_mut().map(|item| &mut item.principal_id)) {
                owner_reset |= *principal != 1;
                *principal = 1;
            }
            for binding in &mut broker.remote_bindings { binding.remote_principal_id = 0; }
            // Um backup de banco não instala um listener nem transfere a identidade TLS da instância.
            broker.endpoint = None;
        }
        if owner_reset {
            warnings.push("Schemas de usuário, assemblies e objetos do Service Broker sem proprietário verificável foram atribuídos a dbo.".into());
        }
        let mut activation_disabled = false;
        for queue in snap.tables.iter_mut().filter_map(|table| table.queue.as_mut()) {
            if let Some(activation) = queue.activation.as_mut() {
                activation_disabled |= activation.enabled;
                activation.principal_id = 0;
                activation.enabled = false;
            }
        }
        if activation_disabled {
            warnings.push("Ativações do Service Broker foram desabilitadas. Informe EXECUTE AS para associá-las a um principal deste banco.".into());
        }
        if meta.format_version == BACKUP_FORMAT_VERSION {
            catalog.storage().ensure_new_format()?;
        }
        tables_restored = snap.tables.len();
        indexes_restored += snap.tables.iter().map(|t| t.indexes.len()).sum::<usize>();
        views_restored += snap.views.len();
        procedures_restored += snap.procedures.len();
        functions_restored += snap.functions.len();
        triggers_restored += snap.triggers.len();

        catalog.import_database_snapshot(
            snap,
            Some(&db_name),
            opts.replace || is_continuing_chain,
        )?;

    } else {
        // Fallback path for minimal CSMD payloads without full DatabaseSnapshot
        if !catalog.database_exists(&db_name) {
            catalog.create_database(&db_name)?;
        }
        for sc in &meta.schemas {
            if !catalog.schema_exists(&db_name, sc) {
                catalog.create_schema_in_db(&db_name, sc)?;
            }
        }
        for tbl in &meta.tables {
            let mut col_metas: Vec<ColumnMeta> = Vec::with_capacity(tbl.columns.len());
            for c in &tbl.columns {
                let cm: ColumnMeta = if c.raw_meta.is_object() {
                    serde_json::from_value(c.raw_meta.clone()).or_else(|_| {
                        serde_json::from_value(serde_json::json!({
                            "name": c.name,
                            "type_name": c.type_name,
                            "nullable": c.nullable,
                            "is_pk": c.is_pk,
                        }))
                    })?
                } else {
                    serde_json::from_value(serde_json::json!({
                        "name": c.name,
                        "type_name": c.type_name,
                        "nullable": c.nullable,
                        "is_pk": c.is_pk,
                    }))?
                };
                col_metas.push(cm);
            }
            if catalog.table_exists_in_db(&db_name, &tbl.schema, &tbl.name) {
                catalog.drop_table_in_db(&db_name, &tbl.schema, &tbl.name)?;
            }
            catalog.create_table_in_db(&db_name, &tbl.schema, &tbl.name, col_metas)?;
            tables_restored += 1;
        }
    }
    if !stop_reached {
        if tables_restored != payload.tables.len() {
            return Err(CasError::Storage("Quantidade de tabelas divergente no RESTORE".into()));
        }
        for tdata in &payload.tables {
            let sk = catalog
                .storage_key_for(&db_name, &tdata.schema, &tdata.name)
                .ok_or_else(|| CasError::Storage("Tabela ausente no catálogo restaurado".into()))?;
            rows_restored += tdata.rows.len();
            catalog.storage().insert_rows_bulk(&sk, tdata.rows.clone())?;
        }
        if opts.broker.is_some() || meta.snapshot.is_none() {
            cassql_catalog::restore_broker(&mut catalog, &db_name, opts.broker.unwrap_or_default())?;
        }
        warnings.extend(cassql_catalog::reconcile_indexes(&mut catalog)?);
        catalog.storage().checkpoint()?;
    }

    // Persist extra extended catalog objects if provided (atomic temp + sync + rename).
    let ext_path = effective_dir.join("extended_catalog.json");
    atomic_write_json(&ext_path, &meta.objects)?;

    // Apply database recovery state (`ONLINE`, `RESTORING`, or `STANDBY`) in CatalogManager & disk.
    let mut applied_guids = existing_state
        .map(|s| s.applied_backup_guids)
        .unwrap_or_default();
    applied_guids.push(meta.backup_set_guid.clone());
    // bounded, de-duplicated list (was an ever-growing global one)
    applied_guids.dedup();
    if applied_guids.len() > MAX_APPLIED_GUIDS {
        let cut = applied_guids.len() - MAX_APPLIED_GUIDS;
        applied_guids.drain(..cut);
    }
    // the database keeps the incarnation/recovery model recorded in the backup
    let db_created_ms = catalog.get_database(&db_name).map(|d| d.created_at_ms).unwrap_or(0);

    let (recovery_state_str, standby_file) = match &opts.recovery_mode {
        RecoveryMode::Recovery if stop_reached => {
            catalog.alter_database_state(&db_name, DatabaseState::Restoring)?;
            ("RESTORING".to_string(), None)
        }
        RecoveryMode::Recovery => {
            catalog.alter_database_state(&db_name, DatabaseState::Online)?;
            ("ONLINE".to_string(), None)
        }
        RecoveryMode::NoRecovery => {
            catalog.alter_database_state(&db_name, DatabaseState::Restoring)?;
            let ua = catalog.get_database(&db_name).map(|d| d.user_access.clone()).unwrap_or_default();
            catalog.alter_database_access(&db_name, false, &ua)?;
            ("RESTORING".to_string(), None)
        }
        RecoveryMode::Standby(undo_path) => {
            // STANDBY: ONLINE + read-only (is_in_standby = 1 comes from the state file)
            catalog.alter_database_state(&db_name, DatabaseState::Online)?;
            let ua = catalog.get_database(&db_name).map(|d| d.user_access.clone()).unwrap_or_default();
            catalog.alter_database_access(&db_name, true, &ua)?;
            if let Some(parent) = undo_path.parent() {
                if !parent.as_os_str().is_empty() && !parent.is_dir() {
                    return Err(os_code_err(undo_path, 3));
                }
            }
            let undo_info = serde_json::json!({
                "db_name": db_name,
                "standby": true,
                "last_lsn": meta.last_lsn,
        "created_at": cassql_core::det::now_utc().to_rfc3339(),
            });
            atomic_write_json(&stage_dir.join("standby.json"), &undo_info)?;
            (
                "STANDBY".to_string(),
                Some(undo_path.display().to_string()),
            )
        }
    };

    let new_state = PendingRestoreState {
        db_name: db_name.clone(),
        state: recovery_state_str.clone(),
        last_lsn: meta.last_lsn,
        database_backup_lsn: if kind == "D" { meta.first_lsn } else { meta.database_backup_lsn },
        standby_file,
        applied_backup_guids: applied_guids,
        updated_at: cassql_core::det::now_utc().to_rfc3339(),
        db_created_ms,
    };
    atomic_write_json(&effective_dir.join(state_file_name(&db_name)), &new_state)?;
    drop(catalog);
    let staged = CatalogManager::open_for_restore(effective_dir, 256)?;
    if !stop_reached {
        for table in &payload.tables {
            let key = staged.storage_key_for(&db_name, &table.schema, &table.name)
                .ok_or_else(|| CasError::Storage("Tabela ausente após reabertura".into()))?;
            let broker_changed = matches!(opts.broker, Some(BrokerDatabaseOption::New | BrokerDatabaseOption::ErrorConversations))
                && staged.get_table_in_db(&db_name, &table.schema, &table.name).is_some_and(|table| table.queue.is_some()
                    || (table.internal && matches!(table.name.as_str(), cassql_catalog::BROKER_ENDPOINTS_TABLE | cassql_catalog::BROKER_TRANSMISSION_TABLE)));
            if !broker_changed && staged.storage_ref().scan_rows(&key)? != table.rows {
                return Err(CasError::Storage(format!("Conteúdo divergente na tabela {key}")));
            }
        }
    }
    verify_staged_pages(&staged, &db_name, &invalid_before, &mut warnings)?;

    Ok(RestoreReport {
        db_name,
        target_dir: target_dir.display().to_string(),
        recovery_state: recovery_state_str,
        tables_restored,
        rows_restored,
        indexes_restored,
        views_restored,
        procedures_restored,
        functions_restored,
        triggers_restored,
        warnings,
        duration_ms: started.elapsed().as_millis() as u64,
        source_format,
        backup_set_guid: meta.backup_set_guid.clone(),
        backup_kind: kind,
        restored_files,
    })
}

fn commit_staged_restore(
    stage_dir: &Path,
    target_dir: &Path,
    report: &RestoreReport,
    capacity: usize,
    opts: &RestoreOptions,
) -> CasResult<CatalogManager> {
    if cassql_core::version::open_catalog_json(stage_dir)?.is_some_and(|(format, _)| format != 0) {
        cassql_storage::StorageManager::mark_catalog_before_restore(target_dir)?;
    }
    let state = state_file_name(&report.db_name);
    let mut files = Vec::new();
    for name in RESTORE_FILES.into_iter().chain(["extended_catalog.json", &state]) {
        let src = stage_dir.join(name);
        if name == "indexes.json" && !src.try_exists()? {
            continue;
        }
        OpenOptions::new().write(true).open(&src)?.sync_all()?;
        let existed = match target_dir.join(name).symlink_metadata() {
            Ok(m) if m.is_file() => true,
            Ok(_) => return Err(CasError::Storage(format!("Destino de RESTORE inválido: {name}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        files.push((name.to_string(), existed));
    }
    let pending = PendingRestoreSwap { id: Uuid::new_v4(), files };
    let rollback_dir = target_dir.join(format!(".restore-rollback-{}", pending.id));
    std::fs::create_dir(&rollback_dir)?;
    let marker = target_dir.join(PENDING_RESTORE);
    let temp = stage_dir.join(PENDING_RESTORE);
    atomic_write_json(&temp, &pending)?;
    let guard = File::open(&temp)?;
    guard.try_lock().map_err(|e| CasError::Storage(e.to_string()))?;
    #[cfg(windows)]
    move_restore_file(&temp, &marker, false)?;
    #[cfg(not(windows))]
    std::fs::hard_link(&temp, &marker)?;
    let result: CasResult<CatalogManager> = (|| {
        sync_restore_dir(target_dir)?;
        for (name, existed) in &pending.files {
            let dst = target_dir.join(name);
            let src = stage_dir.join(name);
            if name == "catalog.json" && *existed {
                let saved = rollback_dir.join(name);
                let copy = stage_dir.join("catalog.original.json");
                std::fs::copy(&dst, &copy)?;
                OpenOptions::new().write(true).open(&copy)?.sync_all()?;
                move_restore_file(&copy, &saved, false)?;
                sync_restore_dir(&rollback_dir)?;
                move_restore_file(&src, &dst, true)?;
                continue;
            }
            if *existed {
                move_restore_file(&dst, &rollback_dir.join(name), false)?;
                sync_restore_dir(&rollback_dir)?;
            }
            move_restore_file(&src, &dst, false)?;
        }
        sync_restore_dir(target_dir)?;
        let catalog = CatalogManager::open_for_restore(target_dir.to_path_buf(), capacity)?;
        if !catalog.database_exists(&report.db_name) {
            return Err(CasError::Storage("Banco ausente após RESTORE".into()));
        }
        if let RecoveryMode::Standby(path) = &opts.recovery_mode {
            let undo: serde_json::Value = serde_json::from_slice(&std::fs::read(stage_dir.join("standby.json"))?)?;
            atomic_write_json(path, &undo)?;
        }
        sync_restore_dir(target_dir)?;
        move_restore_file(&marker, &rollback_dir.join(PENDING_RESTORE), false)?;
        Ok(catalog)
    })();
    drop(guard);
    if let Err(err) = &result {
        if let Err(e) = recover_pending_restore(target_dir) {
            return Err(CasError::Sql {
                number: 3414,
                message: format!("RESTORE com reversão incompleta: {err}; {e}. Originais preservados. Reinicie o motor."),
            });
        }
        return result;
    }
    sync_restore_dir(target_dir).map_err(|e| CasError::Sql {
        number: 3414,
        message: format!("RESTORE com resultado indeterminado ao sincronizar a confirmação: {e}. Originais preservados. Reinicie o motor."),
    })?;
    if let Err(e) = std::fs::remove_dir_all(&rollback_dir) {
        tracing::warn!(error = %e, "Falha ao limpar reversão do RESTORE");
    }
    result
}

/// BAK: destination of every logical file: `WITH MOVE` wins, otherwise `<data dir>/<db>[ _log].mdf|ldf`.
/// Unknown logical names are error 3234.
fn resolve_restored_files(
    meta: &CasSqlBackupMetadata,
    db_name: &str,
    opts: &RestoreOptions,
) -> CasResult<Vec<(String, String)>> {
    for (logical, _) in &opts.file_moves {
        if !meta.files.iter().any(|f| f.logical_name.eq_ignore_ascii_case(logical)) {
            return Err(sql_err(
                3234,
                format!(
                    "Logical file '{}' is not part of database '{}'. Use RESTORE FILELISTONLY to list the logical file names.",
                    logical, db_name
                ),
            ));
        }
    }
    // SQL Server never creates the destination folder of a MOVE (5133), checked before anything changes.
    for (_, dest) in &opts.file_moves {
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() && !parent.is_dir() {
                return Err(sql_err(
                    5133,
                    format!(
                        "Directory lookup for the file \"{}\" failed with the operating system error 3(The system cannot find the path specified.).",
                        dest.display()
                    ),
                ));
            }
        }
    }
    Ok(meta
        .files
        .iter()
        .map(|f| {
            let dest = opts
                .file_moves
                .iter()
                .find(|(l, _)| l.eq_ignore_ascii_case(&f.logical_name))
                .map(|(_, p)| p.display().to_string())
                .unwrap_or_else(|| {
                    let ext = if f.file_type == "L" { "ldf" } else { "mdf" };
                    let stem = if f.file_type == "L" { format!("{}_log", db_name) } else { db_name.to_string() };
                    format!("{}.{}", stem, ext)
                });
            (f.logical_name.clone(), dest)
        })
        .collect())
}

/// Decrypt + decompress one `CSPG` stream and deserialize it.
fn decode_cspg(
    cspg: &[u8],
    meta: &CasSqlBackupMetadata,
    opts: &RestoreOptions,
    file_num: usize,
) -> CasResult<CasSqlDataPayload> {
    let after_decrypt = if meta.is_encrypted {
        let key = opts.decryption_key.as_ref().ok_or_else(|| {
            CasError::Permission(format!(
                "backup set {} ('{}') is AES-256-GCM encrypted; decryption_key is required",
                file_num, meta.db_name
            ))
        })?;
        decrypt_aes256_gcm(key, meta.db_name.as_bytes(), cspg)?
    } else {
        cspg.to_vec()
    };
    let raw = if meta.is_compressed { decompress_gzip(&after_decrypt)? } else { after_decrypt };
    serde_json::from_slice(&raw).map_err(|e| {
        CasError::Storage(format!("corrupted CSPG data stream: payload could not be parsed ({})", e))
    })
}

/// Same as [`decode_cspg`] for the primary device, also checking the CSCK stream/raw CRC32s.
fn decode_cspg_checked(
    cspg: Vec<u8>,
    meta: &CasSqlBackupMetadata,
    opts: &RestoreOptions,
    file_num: usize,
    csck: Option<CasSqlChecksums>,
) -> CasResult<CasSqlDataPayload> {
    let after_decrypt = if meta.is_encrypted {
        let key = opts.decryption_key.as_ref().ok_or_else(|| {
            CasError::Permission(format!(
                "backup set {} ('{}') is AES-256-GCM encrypted; decryption_key is required",
                file_num, meta.db_name
            ))
        })?;
        decrypt_aes256_gcm(key, meta.db_name.as_bytes(), &cspg)?
    } else {
        cspg
    };
    let raw = if meta.is_compressed { decompress_gzip(&after_decrypt)? } else { after_decrypt };
    if opts.checksum {
        if let Some(cks) = csck {
            let actual = crc32fast::hash(&raw);
            if actual != cks.cspg_raw_crc32 {
                return Err(CasError::Storage(format!(
                    "uncompressed CSPG payload CRC32 mismatch: expected 0x{:08X}, got 0x{:08X}",
                    cks.cspg_raw_crc32, actual
                )));
            }
        }
    }
    serde_json::from_slice(&raw).map_err(|e| {
        CasError::Storage(format!("corrupted CSPG data stream: payload could not be parsed ({})", e))
    })
}

/// Inspect an external Microsoft SQL Server MTF `.bak` set cleanly and honestly.
/// Extracts real MTF headers and `MQDA` 8KB SQL Server pages (Boot page, File headers,
/// Data pages & records), and returns an explicit diagnostic error explaining why lossless
/// direct import cannot proceed without complete unencrypted system catalog reconstruction.
fn handle_external_sql_server_restore(
    file: &mut File,
    container: &MtfContainer,
    set: &MtfBackupSet,
    opts: &RestoreOptions,
) -> CasResult<RestoreReport> {
    if set.has_encryption() && opts.decryption_key.is_none() {
        return Err(CasError::Permission(format!(
            "external Microsoft SQL Server backup (software='{}', FILE={}) is encrypted (SSET encryption algo={}); decryption key/certificate required",
            container.tape.software_name,
            set.set_index,
            set.sset.password_encryption_algorithm
        )));
    }
    if set.has_compression() {
        return Err(CasError::NotImplemented(format!(
            "external Microsoft SQL Server backup (software='{}', FILE={}) uses proprietary SQL Server backup compression (algo={}); MTF headers parsed successfully, but proprietary compressed MQDA stream decompression is not yet supported",
            container.tape.software_name,
            set.set_index,
            set.sset.software_compression_algorithm
        )));
    }

    let mqda_summary: Option<MqdaScanSummary> = if let Some(mqda_ref) = set.find_stream(b"MQDA") {
        let mqda = read_stream_data(file, mqda_ref)?;
        Some(scan_mqda_pages(&mqda))
    } else {
        None
    };

    let diag = match mqda_summary {
        Some(s) => {
            let boot_desc = match &s.boot_page {
                Some(bp) => format!(
                    "db_name='{}', version={} ({}), compat_level={}, create_lsn={}",
                    bp.db_name,
                    bp.db_version,
                    bp.sql_server_version_name(),
                    bp.compatibility_level,
                    bp.create_lsn
                ),
                None => "Boot Page (Page 9, type 13) not present".to_string(),
            };
            format!(
                "Parsed external Microsoft SQL Server MTF 1.0 backup (software='{}', FILE={}, streams={:?}). \
                 MQDA 8KB page scan: {} valid pages ({} data pages, {} index pages, {} decoded data records, \
                 {} file header pages, {} distinct obj_ids, checksums valid={}/invalid={}). Boot page: [{}]. \
                 Full schema-accurate restore requires complete SQL Server system catalog pages \
                 (sys.sysallocunits / sys.sysschobjs / sys.syscolpars) which are incomplete or unavailable; \
                 refusing to silently drop schema/objects.",
                container.tape.software_name,
                set.set_index,
                set.stream_ids(),
                s.valid_pages_found,
                s.data_pages,
                s.index_pages,
                s.decoded_data_records,
                s.file_headers.len(),
                s.distinct_object_ids.len(),
                s.checksum_valid_pages,
                s.checksum_invalid_pages,
                boot_desc,
            )
        }
        None => format!(
            "Parsed external MTF 1.0 backup (software='{}', FILE={}, streams={:?}), \
             but no MQDA SQL Server page stream or casSQL CSMD/CSPG stream was found.",
            container.tape.software_name,
            set.set_index,
            set.stream_ids()
        ),
    };

    Err(CasError::NotImplemented(diag))
}

fn build_header_info(
    file: &mut File,
    container: &MtfContainer,
    set: &MtfBackupSet,
) -> CasResult<BackupHeaderInfo> {
    let source_format = detect_source_format(container, set);

    if let Some(csmd_ref) = set.find_stream(b"CSMD") {
        let bytes = read_stream_data(file, csmd_ref)?;
        let meta = parse_csmd(&bytes)?;
        let has_checksum = meta.has_checksum && set.find_stream(b"CSCK").is_some();
        return Ok(BackupHeaderInfo {
            backup_name: meta.backup_name,
            backup_description: meta.backup_description,
            backup_type: meta.backup_type.sql_code(),
            backup_type_name: meta.backup_type.display_name().to_string(),
            database_name: meta.db_name,
            server_name: meta.server_name,
            user_name: meta.user_name,
            position: set.set_index,
            backup_start_date: meta.backup_start_date,
            backup_finish_date: meta.backup_finish_date,
            backup_size_bytes: meta.uncompressed_data_bytes,
            compressed_backup_size_bytes: meta.compressed_data_bytes,
            is_compressed: meta.is_compressed,
            is_encrypted: meta.is_encrypted,
            is_copy_only: meta.is_copy_only,
            has_checksum,
            compatibility_level: meta.compatibility_level,
            software_version_major: set.sset.software_major_version,
            software_version_minor: set.sset.software_minor_version,
            first_lsn: meta.first_lsn,
            last_lsn: meta.last_lsn,
            checkpoint_lsn: meta.checkpoint_lsn,
            database_backup_lsn: meta.database_backup_lsn,
            backup_set_guid: meta.backup_set_guid,
            media_family_id: container.tape.media_family_id,
            source_format,
            collation: meta.collation,
            backup_kind: meta.backup_kind,
            database_creation_ms: meta.database_creation_ms,
            recovery_model: meta.recovery_model,
            expiration_date: meta.expiration_date,
            stripe_count: meta.stripe_count,
            // backup da v0.1.1 gravou SSET major 16 (SQL Server 2022): mantém a versão interna dele.
            database_version: if set.sset.software_major_version >= cassql_core::version::PRODUCT_MAJOR {
                cassql_core::version::DATABASE_INTERNAL_VERSION
            } else {
                cassql_core::version::LEGACY_DATABASE_INTERNAL_VERSION
            },
        });
    }

    // External Microsoft SQL Server (or generic MTF) set: decode SSET + Boot Page if readable!
    let mut db_name = set
        .volb
        .as_ref()
        .map(|v| v.volume_name.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| set.sset.data_set_name.clone());
    let mut compat_level = 0u8;
    let mut db_version = 0u16;
    let mut first_lsn = 0u64;
    let mut data_bytes = 0u64;

    if let Some(mqda_ref) = set.find_stream(b"MQDA") {
        data_bytes = mqda_ref.header.stream_length;
        if !set.has_encryption() && !set.has_compression() {
            if let Ok(mqda) = read_stream_data(file, mqda_ref) {
                let summary = scan_mqda_pages(&mqda);
                if let Some(boot) = summary.boot_page {
                    if !boot.db_name.is_empty() {
                        db_name = boot.db_name;
                    }
                    compat_level = boot.compatibility_level;
                    db_version = boot.db_version;
                    first_lsn = boot.create_lsn.vlf_seq as u64;
                }
            }
        }
    }

    let btype = BackupType::from_sset_attributes(set.sset.sset_attributes);
    let date_iso = set.sset.media_write_date.to_iso_string();
    let finish_iso = set
        .eset
        .as_ref()
        .map(|e| e.media_write_date.to_iso_string())
        .unwrap_or_else(|| date_iso.clone());

    Ok(BackupHeaderInfo {
        backup_name: set.sset.data_set_name.clone(),
        backup_description: set.sset.data_set_description.clone(),
        backup_type: btype.sql_code(),
        backup_type_name: btype.display_name().to_string(),
        database_name: db_name,
        server_name: set
            .volb
            .as_ref()
            .map(|v| v.machine_name.clone())
            .unwrap_or_default(),
        user_name: set.sset.user_name.clone(),
        position: set.set_index,
        backup_start_date: date_iso,
        backup_finish_date: finish_iso,
        backup_size_bytes: data_bytes,
        compressed_backup_size_bytes: data_bytes,
        is_compressed: set.has_compression(),
        is_encrypted: set.has_encryption(),
        is_copy_only: btype == BackupType::CopyOnly,
        has_checksum: false,
        compatibility_level: compat_level,
        software_version_major: set.sset.software_major_version,
        software_version_minor: set.sset.software_minor_version,
        first_lsn,
        last_lsn: first_lsn,
        checkpoint_lsn: first_lsn,
        database_backup_lsn: first_lsn,
        backup_set_guid: format!("{:08x}-{:04x}", container.tape.media_family_id, set.set_index),
        media_family_id: container.tape.media_family_id,
        source_format,
        collation: String::new(),
        backup_kind: match btype {
            BackupType::TransactionLog => "L",
            BackupType::Differential => "I",
            _ => "D",
        }
        .to_string(),
        database_creation_ms: 0,
        recovery_model: 1,
        expiration_date: None,
        stripe_count: 1,
        // boot page ilegível (backup comprimido ou criptografado): a versão interna vem do major do SSET, como no caminho
        // do casSQL acima (antes ficava 0 e o HEADERONLY mostrava 957 fixo, mesmo num backup do SQL Server 2025).
        database_version: if db_version != 0 {
            db_version
        } else if set.sset.software_major_version >= cassql_core::version::PRODUCT_MAJOR {
            cassql_core::version::DATABASE_INTERNAL_VERSION
        } else {
            cassql_core::version::LEGACY_DATABASE_INTERNAL_VERSION
        },
    })
}

pub(crate) fn detect_source_format(
    container: &MtfContainer,
    set: &MtfBackupSet,
) -> BackupSourceFormat {
    if set.is_cassql_format() || container.tape.is_cassql() {
        BackupSourceFormat::CasSqlMtf
    } else if set.is_sql_server_format() || container.tape.is_sql_server() {
        BackupSourceFormat::MicrosoftSqlServerMtf
    } else {
        BackupSourceFormat::GenericMtf
    }
}

/// Encrypt backup payload via `cassql_crypto::BackupCrypto` (PBKDF2-HMAC-SHA256 100k iterations
/// with 16-byte `OsRng` salt for UTF-8 passphrases, direct 256-bit `OsRng`-nonce AES-256-GCM for
/// raw 32-byte binary keys, or salted domain-separated certificate KDF for arbitrary binary keys).
fn encrypt_aes256_gcm(key: &[u8], _aad: &[u8], plaintext: &[u8]) -> CasResult<Vec<u8>> {
    if key.is_empty() {
        return Err(CasError::Invalid(
            "backup encryption key cannot be empty".into(),
        ));
    }
    if let Ok(passphrase) = std::str::from_utf8(key) {
        BackupCrypto::encrypt_with_passphrase(plaintext, passphrase)
    } else if key.len() == 32 {
        let mut raw_key = [0u8; 32];
        raw_key.copy_from_slice(key);
        let res = BackupCrypto::encrypt_with_key(plaintext, &raw_key);
        raw_key.fill(0);
        res
    } else {
        BackupCrypto::encrypt_with_certificate_key(plaintext, key)
    }
}

/// Decrypt backup payload via `cassql_crypto::BackupCrypto`.
/// Wrong key or tampered ciphertext always returns `CasError::Permission`.
fn decrypt_aes256_gcm(key: &[u8], _aad: &[u8], data: &[u8]) -> CasResult<Vec<u8>> {
    if key.is_empty() {
        return Err(CasError::Permission(
            "backup decryption failed: empty decryption key".into(),
        ));
    }
    let res = if let Ok(passphrase) = std::str::from_utf8(key) {
        BackupCrypto::decrypt_with_passphrase(data, passphrase)
    } else if key.len() == 32 {
        let mut raw_key = [0u8; 32];
        raw_key.copy_from_slice(key);
        let r = BackupCrypto::decrypt_with_key(data, &raw_key);
        raw_key.fill(0);
        r
    } else {
        BackupCrypto::decrypt_with_certificate_key(data, key)
    };
    res.map_err(|e| {
        CasError::Permission(format!(
            "backup decryption failed: invalid decryption key or tampered ciphertext ({})",
            e
        ))
    })
}

/// Atomically persist a JSON value using a sibling temporary file + `sync_all()` + `rename()`.
pub(crate) fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> CasResult<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("cassql_state");
    let tmp_path = parent.join(format!(".{}.tmp.{}", file_name, Uuid::new_v4()));
    {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = cassql_core::replace::replace_file(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    Ok(())
}

fn decompress_gzip(compressed: &[u8]) -> CasResult<Vec<u8>> {
    let mut dec = GzDecoder::new(compressed);
    let mut out = Vec::new();
    dec.read_to_end(&mut out)
        .map_err(|e| CasError::Storage(format!("backup gzip decompression failed: {}", e)))?;
    Ok(out)
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    fn damage_page(dir: &Path, page: u64) -> CasResult<()> {
        let mut file = OpenOptions::new().write(true).open(dir.join("casdata.db"))?;
        file.seek(SeekFrom::Start(page * cassql_storage::PAGE_SIZE as u64))?;
        file.write_all(&[0; cassql_storage::PAGE_SIZE])?;
        Ok(())
    }

    #[test]
    fn restore_separa_paginas_invalidas_anteriores_das_do_banco_restaurado() -> CasResult<()> {
        let dir = std::env::temp_dir().join(format!("cassql_restore_invalid_{}", Uuid::new_v4()));
        let mut catalog = CatalogManager::open(dir.clone())?;
        for db in ["alvo", "ruim"] {
            catalog.create_database(db)?;
            catalog.create_table_in_db(db, "dbo", "t", vec![ColumnMeta::new("id", "int", false, false)])?;
            let key = catalog.storage_key_for(db, "dbo", "t").unwrap();
            catalog.storage().insert_row(&key, serde_json::to_vec(&[db])?)?;
        }
        let ruim = catalog.storage_key_for("ruim", "dbo", "t").unwrap();
        let ruim_page = catalog.storage_ref().table_pages(&ruim)?[0];
        catalog.storage().checkpoint()?;
        drop(catalog);
        damage_page(&dir, ruim_page)?;

        let staged = CatalogManager::open_for_restore(dir.clone(), 256)?;
        let before: BTreeSet<_> = staged.storage_ref().verify_all_pages()?.corrupt_pages
            .into_iter().map(|page| page.page_id).collect();
        let mut warnings = Vec::new();
        verify_staged_pages(&staged, "alvo", &before, &mut warnings)?;
        assert_eq!(warnings, ["Há dados ilegíveis fora do banco restaurado."]);
        assert!(verify_staged_pages(&staged, "ruim", &before, &mut Vec::new()).is_err());
        drop(staged);

        let mut clean = CatalogManager::open_for_restore(dir.clone(), 256)?;
        clean.drop_database("ruim")?;
        clean.storage().checkpoint()?;
        let new_page = clean.storage_ref().verify_all_pages()?.total_pages;
        drop(clean);
        damage_page(&dir, new_page)?;
        let staged = CatalogManager::open_for_restore(dir.clone(), 256)?;
        assert!(verify_staged_pages(&staged, "alvo", &before, &mut Vec::new()).is_err());
        drop(staged);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn restore_preserva_dano_externo_e_replace_remove_o_dono_antigo() -> CasResult<()> {
        let dir = std::env::temp_dir().join(format!("cassql_restore_external_invalid_{}", Uuid::new_v4()));
        let bak = dir.join("fonte.bak");
        let mut catalog = CatalogManager::open(dir.clone())?;
        for db in ["fonte", "destino", "ruim"] {
            catalog.create_database(db)?;
            catalog.create_table_in_db(db, "dbo", "t", vec![ColumnMeta::new("v", "varchar(max)", false, false)])?;
            let key = catalog.storage_key_for(db, "dbo", "t").unwrap();
            let row = if db == "ruim" { vec![b'x'; 20_000] } else { db.as_bytes().to_vec() };
            catalog.storage().insert_row(&key, row)?;
        }
        catalog.storage().checkpoint()?;
        backup_database(&catalog, "fonte", &bak, &BackupOptions::default())?;
        let damaged = catalog.storage_ref().verify_all_pages()?.total_pages - 1;
        drop(catalog);
        damage_page(&dir, damaged)?;

        let opts = |name: &str| RestoreOptions { target_db_name: Some(name.into()), replace: true, ..Default::default() };
        let report = restore_database_full(&bak, &dir, &opts("destino"))?;
        assert_eq!(report.warnings, ["Há dados ilegíveis fora do banco restaurado."]);
        let reopened = CatalogManager::open_for_restore(dir.clone(), 256)?;
        let rows = |cat: &CatalogManager, db: &str| {
            cat.storage_ref().scan_rows(&cat.storage_key_for(db, "dbo", "t").unwrap())
        };
        assert_eq!(rows(&reopened, "destino")?, [b"fonte".to_vec()]);
        assert!(rows(&reopened, "ruim").is_err());
        drop(reopened);

        let report = restore_database_full(&bak, &dir, &opts("ruim"))?;
        assert_eq!(report.warnings, ["Há dados ilegíveis fora do banco restaurado."]);
        let reopened = CatalogManager::open_for_restore(dir.clone(), 256)?;
        assert_eq!(rows(&reopened, "destino")?, [b"fonte".to_vec()]);
        assert_eq!(rows(&reopened, "ruim")?, [b"fonte".to_vec()]);
        assert_eq!(reopened.storage_ref().verify_all_pages()?.corrupt_pages.iter().map(|page| page.page_id).collect::<Vec<_>>(), [damaged]);
        drop(reopened);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reabre_apos_cada_troca_do_restore() -> CasResult<()> {
        let dir = std::env::temp_dir().join(format!("cassql_swap_{}", Uuid::new_v4()));
        let mut original = CatalogManager::open(dir.clone())?;
        original.create_database("vizinho")?;
        original.storage().checkpoint()?;
        drop(original);
        let state = state_file_name("vizinho");
        let files: Vec<_> = RESTORE_FILES.into_iter().chain(["extended_catalog.json", &state])
            .map(|n| (n.to_owned(), dir.join(n).is_file())).collect();
        let snapshot = || files.iter().map(|(n, _)| std::fs::read(dir.join(n)).ok()).collect::<Vec<_>>();
        let before = snapshot();
        let steps = files.len() + files.iter().filter(|(_, exists)| *exists).count();
        for stop in 0..=steps {
            let pending = PendingRestoreSwap { id: Uuid::new_v4(), files: files.clone() };
            let rollback = dir.join(format!(".restore-rollback-{}", pending.id));
            std::fs::create_dir(&rollback)?;
            atomic_write_json(&dir.join(PENDING_RESTORE), &pending)?;
            let mut step = 0;
            for (name, existed) in &files {
                let dst = dir.join(name);
                if step == stop { break; }
                if *existed {
                    std::fs::rename(&dst, rollback.join(name))?;
                    step += 1;
                    if step == stop { break; }
                }
                std::fs::write(&dst, before[0].as_ref().unwrap())?;
                step += 1;
            }
            for _ in 0..2 {
                let live = CatalogManager::open(dir.clone())?;
                assert!(live.database_exists("vizinho"));
                assert_eq!(snapshot(), before, "interrupção {stop}");
                assert!(!dir.join(PENDING_RESTORE).exists());
            }
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn restore_replace_reverte_falha_tardia_e_preserva_outro_banco() -> CasResult<()> {
        let dir = std::env::temp_dir().join(format!("cassql_restore_{}", Uuid::new_v4()));
        let bak = dir.join("backup.bak");
        let mut catalog = CatalogManager::open(dir.clone())?;
        for db in ["origem", "destino", "vizinho"] {
            let meta = catalog.create_database(db)?;
            catalog.create_table_in_db(db, "dbo", "ids", vec![ColumnMeta::new("id", "int", false, false)])?;
            let key = catalog.storage_key_for(db, "dbo", "ids").unwrap();
            catalog.storage().insert_row(&key, serde_json::to_vec(&[meta.database_id])?)?;
        }
        catalog.storage().checkpoint()?;
        backup_database(&catalog, "origem", &bak, &BackupOptions::default())?;
        let rows = |cat: &CatalogManager, db: &str| {
            cat.storage_ref().scan_rows(&cat.storage_key_for(db, "dbo", "ids").unwrap()).unwrap()
        };
        let source = rows(&catalog, "origem");
        let other = rows(&catalog, "vizinho");
        drop(catalog);
        let snapshot = || ["casdata.db", "catalog.json", "catalog_meta.json", "backup.bak", "backup_history.json"]
            .map(|name| std::fs::read(dir.join(name)).unwrap());
        let before = snapshot();
        let mut opts = RestoreOptions {
            target_db_name: Some("destino".into()),
            replace: true,
            recovery_mode: RecoveryMode::Standby(dir.clone()),
            ..Default::default()
        };
        assert!(restore_database_full(&bak, &dir, &opts).is_err());
        assert_eq!(before, snapshot());
        assert!(!dir.join(state_file_name("destino")).exists());
        opts.recovery_mode = RecoveryMode::Recovery;
        let (_, live) = restore_database_live(&bak, &dir, &opts, 37)?;
        assert_eq!(live.storage_ref().buffer_pool_stats().capacity, 37);
        assert_eq!(rows(&live, "destino"), source);
        assert_eq!(rows(&live, "vizinho"), other);
        drop(live);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
