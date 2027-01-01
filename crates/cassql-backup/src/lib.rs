//! Native Backup (.bak / MTF 1.0) & Restore Engine for casSQL.

mod codepage;
pub mod engine;
pub mod history;
pub mod mdf_reader;
mod mdf_state;
pub mod mdf_types;
mod ms_log;
pub mod ms_schema;
mod ms_xpress;
mod ms_rowcomp;
pub mod msbak;
pub mod mtf;
pub mod sql_page;

pub use engine::{
    backup_database, backup_database_with_objects, complete_recovery, complete_recovery_db,
    is_standby,
    restore_database_full, restore_filelistonly, restore_headeronly, restore_labelonly,
    restore_verifyonly, restore_verifyonly_opts, validate_backup_request, BackupFileEntry,
    BackupHeaderInfo, BackupLabelInfo, BackupOptions, BackupSourceFormat, BackupType,
    CatalogObjectEntry, ExtendedCatalogObjects, PendingRestoreState, RecoveryMode,
    RestoreOptions, RestoreReport, VerifyResult,
};
pub use history::{
    delete_history, load_history, msdb_view, BackupDevice, BackupHistory, BackupRecord, MsdbView,
    RestoreRecord,
};
pub use mtf::{
    compute_xor16_checksum, parse_mtf_container, read_stream_data, CommonDblkHeader, DblkType,
    EotmDblk, EsetDblk, MtfBackupSet, MtfContainer, MtfDateTime, MtfStreamRef, MtfStreamWrite,
    MtfWriter, SfmbDblk, SsetDblk, StreamHeader, TapeAddress, TapeDblk, VolbDblk,
    MTF_DEFAULT_BLOCK_SIZE,
};
pub use sql_page::{
    build_sql_page, compute_sql_page_checksum, scan_mqda_pages, BootPageInfo, FileHeaderInfo,
    MqdaScanSummary, PageLsn, SqlDataRecord, SqlPage, SqlPageHeader, SqlPageType, SqlRecordType,
    SqlVarColumn, SQL_PAGE_HEADER_SIZE, SQL_PAGE_SIZE,
};

use cassql_core::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Summary returned by `inspect_backup(path)`.
/// Backward-compatible with all original fields (`path`, `size_bytes`, `signature`,
/// `is_mtf_like`, `note`) while exposing parsed MTF 1.0 container metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupInfo {
    pub path: String,
    pub size_bytes: u64,
    pub signature: String,
    pub is_mtf_like: bool,
    pub note: String,
    pub software_name: Option<String>,
    pub media_name: Option<String>,
    pub mtf_major_version: Option<u8>,
    pub block_size: Option<usize>,
    pub backup_set_count: usize,
    pub stream_types: Vec<String>,
    pub sql_server_version: Option<String>,
    pub is_compressed: bool,
    pub is_encrypted: bool,
    pub source_format: Option<BackupSourceFormat>,
}

/// Inspect any `.bak` file using the real MTF 1.0 binary parser and SQL Server 8KB page scanner.
pub fn inspect_backup(path: &Path) -> CasResult<BackupInfo> {
    let meta = std::fs::metadata(path)?;
    let size_bytes = meta.len();
    let mut f = File::open(path)?;
    let mut head = [0u8; 64];
    let n = f.read(&mut head)?;
    let sig = String::from_utf8_lossy(&head[..4.min(n)]).to_string();

    // Backups written by Microsoft SQL Server have their own container reader.
    let ms = msbak::MsBackup::open_metadata(path);
    if let Ok(Some(ms)) = &ms {
        let sets: Vec<String> = ms.sets.iter().map(|s| format!("{} '{}'", s.kind, s.db_name)).collect();
        return Ok(BackupInfo {
            path: path.display().to_string(),
            size_bytes,
            signature: sig,
            is_mtf_like: true,
            note: format!(
                "Microsoft SQL Server backup: {} backup set(s) [{}], media family {} of {}",
                sets.len(),
                sets.join(", "),
                ms.family_sequence,
                ms.family_count
            ),
            software_name: Some(ms.tape.software_name.clone()),
            media_name: Some(ms.tape.media_name.clone()),
            mtf_major_version: Some(ms.tape.mtf_major_version),
            block_size: Some(ms.tape.block_size()),
            backup_set_count: ms.sets.len(),
            stream_types: Vec::new(),
            sql_server_version: ms.sets.first().map(|s| {
                format!("{}.{} (internal version {}, compat {})", s.software_major, s.software_minor, s.db_version, s.compat_level)
            }),
            is_compressed: ms.is_compressed(),
            is_encrypted: false,
            source_format: Some(BackupSourceFormat::MicrosoftSqlServerMtf),
        });
    }

    let container = match ms {
        Err(err @ CasError::NotImplemented(_)) => Err(err),
        _ => parse_mtf_container(&mut f).map_err(|err| ms.err().unwrap_or(err)),
    };
    match container {
        Ok(container) => {
            let mut stream_set = BTreeSet::new();
            let mut is_compressed = false;
            let mut is_encrypted = false;
            let mut sql_server_version = None;

            for set in &container.sets {
                for s in &set.streams {
                    stream_set.insert(s.header.id_str());
                }
                if set.has_compression() {
                    is_compressed = true;
                }
                if set.has_encryption() {
                    is_encrypted = true;
                }
                if sql_server_version.is_none() && !set.has_encryption() && !set.has_compression() {
                    if let Some(mqda_ref) = set.find_stream(b"MQDA") {
                        if let Ok(mqda) = read_stream_data(&mut f, mqda_ref) {
                            let scan = scan_mqda_pages(&mqda);
                            if let Some(boot) = scan.boot_page {
                                sql_server_version = Some(format!(
                                    "{} (internal version {}, compat {})",
                                    boot.sql_server_version_name(),
                                    boot.db_version,
                                    boot.compatibility_level
                                ));
                            }
                        }
                    }
                }
            }

            let source_format = if container.is_cassql_backup() {
                BackupSourceFormat::CasSqlMtf
            } else if container.is_sql_server_backup() {
                BackupSourceFormat::MicrosoftSqlServerMtf
            } else {
                BackupSourceFormat::GenericMtf
            };

            let stream_types: Vec<String> = stream_set.into_iter().collect();
            let note = format!(
                "Valid MTF {}.0 container ({:?}): {} backup set(s), block_size={}, software='{}', streams={:?}, compressed={}, encrypted={}",
                container.tape.mtf_major_version,
                source_format,
                container.sets.len(),
                container.block_size,
                container.tape.software_name,
                stream_types,
                is_compressed,
                is_encrypted
            );

            Ok(BackupInfo {
                path: path.display().to_string(),
                size_bytes,
                signature: sig,
                is_mtf_like: true,
                note,
                software_name: Some(container.tape.software_name),
                media_name: Some(container.tape.media_name),
                mtf_major_version: Some(container.tape.mtf_major_version),
                block_size: Some(container.block_size),
                backup_set_count: container.sets.len(),
                stream_types,
                sql_server_version,
                is_compressed,
                is_encrypted,
                source_format: Some(source_format),
            })
        }
        Err(err) => {
            let is_mtf_like = n >= 4 && (&head[..4] == b"TAPE" || &head[..4] == b"MSSQ");
            Ok(BackupInfo {
                path: path.display().to_string(),
                size_bytes,
                signature: sig,
                is_mtf_like,
                note: format!("Not a valid MTF 1.0 backup container: {}", err),
                software_name: None,
                media_name: None,
                mtf_major_version: None,
                block_size: None,
                backup_set_count: 0,
                stream_types: Vec::new(),
                sql_server_version: None,
                is_compressed: false,
                is_encrypted: false,
                source_format: None,
            })
        }
    }
}

/// Backward-compatible single-call restore entry point delegating to `restore_database_full`.
pub fn restore_database(backup: &Path, target_dir: &Path) -> CasResult<String> {
    let report = restore_database_full(backup, target_dir, &RestoreOptions::default())?;
    Ok(format!(
        "Restored database '{}' ({} tables, {} rows) into '{}' [state={}, {}ms]",
        report.db_name,
        report.tables_restored,
        report.rows_restored,
        report.target_dir,
        report.recovery_state,
        report.duration_ms
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cassql_catalog::{CatalogManager, ColumnMeta};
    use std::io::Cursor;
    use std::path::PathBuf;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cassql_backup_test_{}_{}",
            tag,
            uuid::Uuid::new_v4()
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

    fn seed_sample_db(dir: &Path, db_name: &str) -> CatalogManager {
        let mut cat = CatalogManager::open(dir.to_path_buf()).unwrap();
        cat.create_database(db_name).unwrap();
        cat.set_current_database(db_name).unwrap();
        cat.create_schema("sales").unwrap();
        cat.create_table(
            "dbo",
            "users",
            vec![
                make_col("id", "int", false, true),
                make_col("name", "nvarchar", false, false),
            ],
        )
        .unwrap();
        cat.create_table(
            "sales",
            "orders",
            vec![
                make_col("order_id", "bigint", false, true),
                make_col("amount", "decimal", false, false),
            ],
        )
        .unwrap();

        let users_sk = cat.storage_key_for(db_name, "dbo", "users").unwrap();
        let orders_sk = cat.storage_key_for(db_name, "sales", "orders").unwrap();

        cat.storage()
            .insert_row(&users_sk, b"row1:alice".to_vec())
            .unwrap();
        cat.storage()
            .insert_row(&users_sk, b"row2:bob".to_vec())
            .unwrap();
        cat.storage()
            .insert_row(&users_sk, b"row3:carol".to_vec())
            .unwrap();
        cat.storage()
            .insert_row(&orders_sk, b"ord100:49.99".to_vec())
            .unwrap();
        cat.storage()
            .insert_row(&orders_sk, b"ord101:120.50".to_vec())
            .unwrap();
        cat.storage().checkpoint().unwrap();
        cat
    }

    #[test]
    fn test_mtf_date_packing_roundtrip() {
        let dt = MtfDateTime {
            year: 2026,
            month: 11,
            day: 24,
            hour: 15,
            minute: 42,
            second: 59,
        };
        let encoded = dt.encode();
        assert_eq!(encoded.len(), 5);
        let decoded = MtfDateTime::decode(&encoded);
        assert_eq!(decoded, dt);
        assert!(decoded.to_utc().is_some());
    }

    #[test]
    fn test_mtf_full_container_roundtrip_and_multiset_file2() {
        let mut cursor = Cursor::new(Vec::<u8>::new());
        let tape = TapeDblk {
            common: CommonDblkHeader::new(DblkType::Tape, 0, 1),
            media_family_id: 0x1234_5678,
            tape_attributes: 0,
            media_sequence_number: 1,
            password_encryption_algorithm: 0,
            soft_filemark_block_size: 2,
            media_based_catalog_type: 0,
            media_name: "TestMediaSet".to_string(),
            media_description: "Unit test MTF media".to_string(),
            media_password: String::new(),
            software_name: "casSQL Native Backup Engine 1.0".to_string(),
            format_logical_block_size: 1024,
            software_vendor_id: mtf::CASSQL_VENDOR_ID,
            media_date: MtfDateTime {
                year: 2026,
                month: 5,
                day: 10,
                hour: 8,
                minute: 30,
                second: 0,
            },
            mtf_major_version: 1,
        };

        let mut writer = MtfWriter::create(&mut cursor, &tape).unwrap();

        let sset1 = SsetDblk {
            common: CommonDblkHeader::new(DblkType::Sset, 0, 0),
            sset_attributes: mtf::MTF_SSET_NORMAL,
            password_encryption_algorithm: 0,
            software_compression_algorithm: 0,
            software_vendor_id: mtf::CASSQL_VENDOR_ID,
            data_set_number: 1,
            data_set_name: "SetOne".to_string(),
            data_set_description: "First backup set".to_string(),
            data_set_password: String::new(),
            user_name: "sa".to_string(),
            physical_block_address: 0,
            media_write_date: tape.media_date,
            software_major_version: 16,
            software_minor_version: 0,
            time_zone: 0,
            mtf_minor_version: 0,
            media_catalog_version: 1,
        };
        let (n1, _pba1) = writer
            .write_backup_set(
                sset1,
                None,
                &[MtfStreamWrite {
                    stream_id: *b"CSMD",
                    media_format_attributes: 0,
                    encryption_algorithm: 0,
                    compression_algorithm: 0,
                    payload: b"payload_set_1",
                }],
            )
            .unwrap();
        assert_eq!(n1, 1);

        let sset2 = SsetDblk {
            common: CommonDblkHeader::new(DblkType::Sset, 0, 0),
            sset_attributes: mtf::MTF_SSET_DIFFERENTIAL,
            password_encryption_algorithm: 0,
            software_compression_algorithm: 1,
            software_vendor_id: mtf::CASSQL_VENDOR_ID,
            data_set_number: 2,
            data_set_name: "SetTwo".to_string(),
            data_set_description: "Second backup set".to_string(),
            data_set_password: String::new(),
            user_name: "admin".to_string(),
            physical_block_address: 0,
            media_write_date: tape.media_date,
            software_major_version: 16,
            software_minor_version: 0,
            time_zone: 0,
            mtf_minor_version: 0,
            media_catalog_version: 1,
        };
        let (n2, pba2) = writer
            .write_backup_set(
                sset2,
                None,
                &[MtfStreamWrite {
                    stream_id: *b"CSMD",
                    media_format_attributes: mtf::MTF_STREAM_COMPRESSED,
                    encryption_algorithm: 0,
                    compression_algorithm: 1,
                    payload: b"payload_set_2_longer_bytes",
                }],
            )
            .unwrap();
        assert_eq!(n2, 2);

        writer.finish(pba2).unwrap();

        let container = parse_mtf_container(&mut cursor).unwrap();
        assert_eq!(container.tape.media_name, "TestMediaSet");
        assert_eq!(container.tape.media_family_id, 0x1234_5678);
        assert_eq!(container.block_size, 1024);
        assert_eq!(container.sets.len(), 2);
        assert_eq!(container.sfmb_count, 2);
        assert!(container.eotm.is_some());

        let set2 = container.get_set(2).unwrap();
        assert_eq!(set2.sset.data_set_number, 2);
        assert_eq!(set2.sset.data_set_name, "SetTwo");
        assert!(set2.has_compression());
        let stream_ref = set2.find_stream(b"CSMD").unwrap();
        let data = read_stream_data(&mut cursor, stream_ref).unwrap();
        assert_eq!(data, b"payload_set_2_longer_bytes");

        // Corrupt a byte in TAPE header -> XOR checksum validation must fail!
        let mut corrupted = cursor.into_inner();
        corrupted[10] ^= 0xFF;
        let mut bad_cursor = Cursor::new(corrupted);
        let err = parse_mtf_container(&mut bad_cursor).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
    }

    #[test]
    fn test_sql_page_header_slots_records_boot_and_file_header() {
        // 1. Fixed + Variable-length SQL Server data record on Page 1:128 (Data page)
        let mut fixed_cols = Vec::new();
        fixed_cols.extend_from_slice(&42i32.to_le_bytes()); // col 0: INT = 42
        fixed_cols.extend_from_slice(&1000i64.to_le_bytes()); // col 1: BIGINT = 1000

        let rec0 = SqlDataRecord::encode_primary(
            &fixed_cols,
            4,
            &[2], // col 2 is NULL
            &[b"Hello SQL Server", b"\x01\x02\x03"],
        );
        let rec1 = SqlDataRecord::encode_primary(
            &[7, 0, 0, 0, 99, 0, 0, 0, 0, 0, 0, 0],
            4,
            &[],
            &[b"Row Two", b"XYZ"],
        );

        let lsn = PageLsn {
            vlf_seq: 0x0000_0025,
            block_offset: 0x0000_0140,
            slot: 0x0003,
        };
        let raw_page = build_sql_page(SqlPageType::Data, 1, 128, 901578250, lsn, &[rec0, rec1]);
        let page = SqlPage::decode(&raw_page).unwrap();

        assert_eq!(page.header.header_version, 1);
        assert_eq!(page.header.page_type, SqlPageType::Data);
        assert_eq!(page.header.file_id, 1);
        assert_eq!(page.header.page_id, 128);
        assert_eq!(page.header.obj_id, 901578250);
        assert_eq!(page.header.slot_cnt, 2);
        assert_eq!(page.header.lsn, lsn);
        assert_eq!(page.verify_checksum(), Some(true));
        assert_eq!(page.slot_offsets.len(), 2);

        let decoded = page.decode_records();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].record_type, SqlRecordType::Primary);
        assert_eq!(decoded[0].col_count, 4);
        assert!(!decoded[0].is_column_null(0));
        assert!(decoded[0].is_column_null(2));
        assert_eq!(
            i32::from_le_bytes(decoded[0].fixed_data[0..4].try_into().unwrap()),
            42
        );
        assert_eq!(
            i64::from_le_bytes(decoded[0].fixed_data[4..12].try_into().unwrap()),
            1000
        );
        assert_eq!(decoded[0].var_col_count, 2);
        assert_eq!(decoded[0].var_columns[0].bytes, b"Hello SQL Server");
        assert_eq!(decoded[0].var_columns[1].bytes, b"\x01\x02\x03");
        assert_eq!(decoded[1].var_columns[0].bytes, b"Row Two");

        // Corrupt a byte in the 8KB page -> SQL Server 16-sector checksum detects it!
        let mut tampered = raw_page;
        tampered[200] ^= 0x01;
        let bad_page = SqlPage::decode(&tampered).unwrap();
        assert_eq!(bad_page.verify_checksum(), Some(false));

        // 2. Boot Page (Page 9, type 13) round-trip
        let boot = BootPageInfo {
            db_version: 957, // SQL Server 2022
            create_version: 957,
            status: 0x0001_0008,
            db_id: 5,
            db_name: "AdventureWorks2022".to_string(),
            compatibility_level: 160,
            create_lsn: lsn,
        };
        let boot_raw = boot.encode_to_page();
        let boot_page = SqlPage::decode(&boot_raw).unwrap();
        assert_eq!(boot_page.verify_checksum(), Some(true));
        let parsed_boot = BootPageInfo::decode_from_page(&boot_page).unwrap();
        assert_eq!(parsed_boot, boot);
        assert_eq!(parsed_boot.sql_server_version_name(), "SQL Server 2022");

        // Boot page do SQL Server 2025 (dbi_version 998, compat 170) round-trip
        let boot25 = BootPageInfo {
            db_version: 998,
            create_version: 998,
            db_name: "AdventureWorks2025".to_string(),
            compatibility_level: 170,
            ..boot.clone()
        };
        let parsed25 = BootPageInfo::decode_from_page(&SqlPage::decode(&boot25.encode_to_page()).unwrap()).unwrap();
        assert_eq!(parsed25, boot25);
        assert_eq!(parsed25.sql_server_version_name(), "SQL Server 2025");
        // 959..997 são builds de pré-lançamento do 2025 (o 2022 grava 957 e lê até 958) (R15-E)
        assert_eq!(BootPageInfo { db_version: 997, ..boot.clone() }.sql_server_version_name(), "SQL Server 2025");
        assert_eq!(BootPageInfo { db_version: 958, ..boot.clone() }.sql_server_version_name(), "SQL Server 2022");

        // 3. File Header Page (Page 0, type 15) round-trip
        let fh = FileHeaderInfo {
            file_id: 1,
            logical_name: "AdventureWorks2022_Data".to_string(),
            physical_name: r"C:\SQLData\AdventureWorks2022.mdf".to_string(),
            size_pages: 1024,
            sector_size: 4096,
            lsn,
            record_count: 5,
        };
        let fh_raw = fh.encode_to_page();
        let fh_page = SqlPage::decode(&fh_raw).unwrap();
        assert_eq!(fh_page.verify_checksum(), Some(true));
        let parsed_fh = FileHeaderInfo::decode_from_page(&fh_page).unwrap();
        assert_eq!(parsed_fh.logical_name, "AdventureWorks2022_Data");
        assert_eq!(parsed_fh.physical_name, r"C:\SQLData\AdventureWorks2022.mdf");
        assert_eq!(parsed_fh.size_pages, 1024);
        assert_eq!(parsed_fh.sector_size, 4096);
    }

    #[test]
    fn test_backup_and_restore_full_roundtrip_uncompressed_and_compressed() {
        let src_dir = temp_test_dir("src");
        let bak_path = temp_test_dir("bak").join("shop.bak");
        let dst_dir1 = temp_test_dir("dst_raw");
        let dst_dir2 = temp_test_dir("dst_gz");

        let cat = seed_sample_db(&src_dir, "ShopDB");

        // Set 1: Uncompressed Full backup with extended catalog objects
        let mut objs = ExtendedCatalogObjects::default();
        objs.views.push(CatalogObjectEntry {
            schema: "dbo".into(),
            name: "v_users".into(),
            definition_sql: "CREATE VIEW dbo.v_users AS SELECT id, name FROM dbo.users".into(),
            metadata: serde_json::json!({}),
        });
        objs.procedures.push(CatalogObjectEntry {
            schema: "dbo".into(),
            name: "usp_get_users".into(),
            definition_sql: "CREATE PROCEDURE dbo.usp_get_users AS SELECT * FROM dbo.users".into(),
            metadata: serde_json::json!({}),
        });
        objs.indexes.push(CatalogObjectEntry {
            schema: "dbo".into(),
            name: "ix_users_name".into(),
            definition_sql: "CREATE INDEX ix_users_name ON dbo.users(name)".into(),
            metadata: serde_json::json!({}),
        });

        let opts1 = BackupOptions {
            backup_type: BackupType::Full,
            compression: false,
            checksum: true,
            encryption_key: None,
            description: Some("Full uncompressed backup".into()),
            name: Some("ShopFull1".into()),
            media_name: Some("ShopMedia".into()),
            init: true,
            ..Default::default()
        };
        let hdr1 = backup_database_with_objects(&cat, "ShopDB", &bak_path, &opts1, objs).unwrap();
        assert_eq!(hdr1.position, 1);
        assert!(!hdr1.is_compressed);
        assert!(hdr1.has_checksum);

        // Set 2 (NOINIT append!): Compressed backup into the SAME .bak container!
        let opts2 = BackupOptions {
            backup_type: BackupType::Full,
            compression: true,
            checksum: true,
            encryption_key: None,
            description: Some("Full gzip compressed backup".into()),
            name: Some("ShopFull2Compressed".into()),
            media_name: None,
            init: false,
            ..Default::default()
        };
        let hdr2 = backup_database(&cat, "ShopDB", &bak_path, &opts2).unwrap();
        assert_eq!(hdr2.position, 2);
        assert!(hdr2.is_compressed);

        // inspect_backup uses real MTF parser
        let info = inspect_backup(&bak_path).unwrap();
        assert!(info.is_mtf_like);
        assert_eq!(info.backup_set_count, 2);
        assert_eq!(info.source_format, Some(BackupSourceFormat::CasSqlMtf));
        assert!(info.is_compressed);
        assert!(!info.is_encrypted);
        assert!(info.stream_types.contains(&"CSMD".to_string()));
        assert!(info.stream_types.contains(&"CSPG".to_string()));

        // RESTORE LABELONLY
        let label = restore_labelonly(&bak_path).unwrap();
        assert_eq!(label.media_name, "ShopMedia");
        assert_eq!(label.backup_set_count, 2);
        assert_eq!(label.mtf_major_version, 1);

        // RESTORE HEADERONLY returns BOTH sets
        let headers = restore_headeronly(&bak_path).unwrap();
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].backup_name, "ShopFull1");
        assert_eq!(headers[0].position, 1);
        assert_eq!(headers[1].backup_name, "ShopFull2Compressed");
        assert_eq!(headers[1].position, 2);
        assert!(headers[1].is_compressed);

        // RESTORE FILELISTONLY
        let files = restore_filelistonly(&bak_path, 1).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].logical_name, "ShopDB");
        assert_eq!(files[0].file_type, "D");
        assert_eq!(files[1].logical_name, "ShopDB_log");
        assert_eq!(files[1].file_type, "L");

        // RESTORE VERIFYONLY on both FILE = 1 and FILE = 2
        let v1 = restore_verifyonly(&bak_path, 1).unwrap();
        assert!(v1.valid && v1.checksum_verified);
        let v2 = restore_verifyonly(&bak_path, 2).unwrap();
        assert!(v2.valid && v2.checksum_verified && v2.is_compressed);

        // RESTORE DATABASE FILE = 1 (uncompressed)
        let rep1 = restore_database_full(
            &bak_path,
            &dst_dir1,
            &RestoreOptions {
                file_number: 1,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep1.db_name, "ShopDB");
        assert_eq!(rep1.tables_restored, 2);
        assert_eq!(rep1.rows_restored, 5);
        assert_eq!(rep1.views_restored, 1);
        assert_eq!(rep1.procedures_restored, 1);
        assert_eq!(rep1.indexes_restored, 3); // 2 PK indexes from catalog + 1 explicit index
        assert_eq!(rep1.recovery_state, "ONLINE");

        // Verify restored rows directly from CatalogManager + StorageManager on disk!
        let restored_cat1 = CatalogManager::open(dst_dir1.clone()).unwrap();
        assert!(restored_cat1.database_exists("ShopDB"));
        assert!(restored_cat1.table_exists_in_db("ShopDB", "dbo", "users"));
        assert!(restored_cat1.table_exists_in_db("ShopDB", "sales", "orders"));
        let users_sk = restored_cat1.storage_key_for("ShopDB", "dbo", "users").unwrap();
        let users = restored_cat1.storage_ref().scan_rows(&users_sk).unwrap();
        assert_eq!(users.len(), 3);
        assert_eq!(users[0], b"row1:alice");
        assert_eq!(users[2], b"row3:carol");

        // Attempting restore again WITHOUT WITH REPLACE must fail!
        let err_exists = restore_database_full(&bak_path, &dst_dir1, &RestoreOptions::default())
            .unwrap_err();
        assert!(err_exists.to_string().contains("WITH REPLACE"));

        // RESTORE DATABASE FILE = 2 (compressed) with WITH MOVE
        let moved_dir = dst_dir2.join("moved_data");
        // SQL Server does not create the MOVE folder: restoring into a missing one is an error
        let err_dir = restore_database_full(
            &bak_path,
            &dst_dir2,
            &RestoreOptions {
                file_number: 2,
                target_db_name: Some("ShopDB_Clone".into()),
                file_moves: vec![("ShopDB".into(), moved_dir.join("ShopDB_Clone.mdf"))],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err_dir.to_string().contains("5133"), "{err_dir}");
        // an unknown logical file name is 3234
        let err_logical = restore_database_full(
            &bak_path,
            &dst_dir2,
            &RestoreOptions {
                file_number: 2,
                target_db_name: Some("ShopDB_Clone".into()),
                file_moves: vec![("nope".into(), moved_dir.join("x.mdf"))],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err_logical.to_string().contains("3234"), "{err_logical}");
        std::fs::create_dir_all(&moved_dir).unwrap();
        let rep2 = restore_database_full(
            &bak_path,
            &dst_dir2,
            &RestoreOptions {
                file_number: 2,
                target_db_name: Some("ShopDB_Clone".into()),
                file_moves: vec![("ShopDB".into(), moved_dir.join("ShopDB_Clone.mdf"))],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep2.db_name, "ShopDB_Clone");
        assert_eq!(rep2.tables_restored, 2);
        assert_eq!(rep2.rows_restored, 5);
        // the logical files go to the MOVE destination, the catalog stays in the data dir
        assert!(rep2
            .restored_files
            .iter()
            .any(|(l, p)| l == "ShopDB" && p.ends_with("ShopDB_Clone.mdf")));
        assert!(!moved_dir.join("casdata.db").exists());
        let restored_cat2 = CatalogManager::open(dst_dir2.clone()).unwrap();
        let orders_sk = restored_cat2
            .storage_key_for("ShopDB_Clone", "sales", "orders")
            .unwrap();
        assert_eq!(
            restored_cat2.storage_ref().scan_rows(&orders_sk).unwrap().len(),
            2
        );
    }

    #[test]
    fn test_encrypted_backup_wrong_key_rejected_and_right_key_succeeds() {
        let src_dir = temp_test_dir("enc_src");
        let bak_path = temp_test_dir("enc_bak").join("secret.bak");
        let dst_dir = temp_test_dir("enc_dst");
        let cat = seed_sample_db(&src_dir, "ShopDB");

        let opts = BackupOptions {
            compression: true,
            checksum: true,
            encryption_key: Some(b"MySuperSecretPassphrase!2026".to_vec()),
            ..Default::default()
        };
        let hdr = backup_database(&cat, "VaultDB", &bak_path, &opts).unwrap();
        assert!(hdr.is_encrypted && hdr.is_compressed);

        // VERIFYONLY works on encrypted backup (verifying MTF + CSCK stream CRC32)
        let ver = restore_verifyonly(&bak_path, 1).unwrap();
        assert!(ver.valid && ver.is_encrypted && ver.checksum_verified);

        // Missing key rejected
        let err_missing = restore_database_full(&bak_path, &dst_dir, &RestoreOptions::default())
            .unwrap_err();
        assert!(err_missing.to_string().contains("decryption_key"));

        // Wrong key rejected
        let err_wrong = restore_database_full(
            &bak_path,
            &dst_dir,
            &RestoreOptions {
                decryption_key: Some(b"WrongKey!".to_vec()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err_wrong.to_string().contains("decryption failed"));

        // Correct key restores cleanly
        let rep = restore_database_full(
            &bak_path,
            &dst_dir,
            &RestoreOptions {
                decryption_key: Some(b"MySuperSecretPassphrase!2026".to_vec()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.rows_restored, 5);
    }

    #[test]
    fn test_corrupted_and_truncated_backup_rejected() {
        let src_dir = temp_test_dir("corrupt_src");
        let bak_path = temp_test_dir("corrupt_bak").join("integrity.bak");
        let dst_dir = temp_test_dir("corrupt_dst");
        let cat = seed_sample_db(&src_dir, "ShopDB");

        backup_database(
            &cat,
            "CheckDB",
            &bak_path,
            &BackupOptions {
                checksum: true,
                ..Default::default()
            },
        )
        .unwrap();

        // 1. Corrupt a byte inside CSPG payload -> CSCK CRC32 catches it!
        let mut bytes = std::fs::read(&bak_path).unwrap();
        let container = parse_mtf_container(&mut Cursor::new(&bytes)).unwrap();
        let cspg = container.sets[0].find_stream(b"CSPG").unwrap();
        let flip_idx = cspg.data_offset as usize + 5;
        bytes[flip_idx] ^= 0xAA;

        let corrupt_path = bak_path.with_file_name("corrupt.bak");
        std::fs::write(&corrupt_path, &bytes).unwrap();
        let v_err = restore_verifyonly(&corrupt_path, 1).unwrap_err();
        assert!(v_err.to_string().contains("CRC32 mismatch"));
        let r_err = restore_database_full(&corrupt_path, &dst_dir, &RestoreOptions::default())
            .unwrap_err();
        assert!(r_err.to_string().contains("CRC32 mismatch"));

        // 2. Truncated file rejected!
        let orig = std::fs::read(&bak_path).unwrap();
        let trunc_path = bak_path.with_file_name("truncated.bak");
        std::fs::write(&trunc_path, &orig[..orig.len() / 2]).unwrap();
        assert!(restore_verifyonly(&trunc_path, 1).is_err());
        assert!(restore_database_full(&trunc_path, &dst_dir, &RestoreOptions::default()).is_err());
    }

    #[test]
    fn test_norecovery_differential_to_recovery_chain() {
        let src_dir = temp_test_dir("chain_src");
        let bak_dir = temp_test_dir("chain_bak");
        let full_bak = bak_dir.join("full.bak");
        let diff_bak = bak_dir.join("diff.bak");
        let dst_dir = temp_test_dir("chain_dst");

        let mut cat = seed_sample_db(&src_dir, "ChainDB");
        backup_database(
            &cat,
            "ChainDB",
            &full_bak,
            &BackupOptions {
                backup_type: BackupType::Full,
                ..Default::default()
            },
        )
        .unwrap();

        // Insert another row after Full backup and take Differential backup
        let users_sk = cat.storage_key_for("ChainDB", "dbo", "users").unwrap();
        cat.storage()
            .insert_row(&users_sk, b"row4:dave".to_vec())
            .unwrap();
        cat.storage().checkpoint().unwrap();

        backup_database(
            &cat,
            "ChainDB",
            &diff_bak,
            &BackupOptions {
                backup_type: BackupType::Differential,
                ..Default::default()
            },
        )
        .unwrap();

        // Step 1: Restore Full WITH NORECOVERY -> leaves DB in RESTORING state
        let rep1 = restore_database_full(
            &full_bak,
            &dst_dir,
            &RestoreOptions {
                recovery_mode: RecoveryMode::NoRecovery,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep1.recovery_state, "RESTORING");
        assert_eq!(rep1.rows_restored, 5);

        // Step 2: Restore Differential WITH NORECOVERY (allowed without WITH REPLACE!)
        let rep2 = restore_database_full(
            &diff_bak,
            &dst_dir,
            &RestoreOptions {
                recovery_mode: RecoveryMode::NoRecovery,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep2.recovery_state, "RESTORING");
        assert_eq!(rep2.rows_restored, 6);

        // Step 3: RESTORE DATABASE ChainDB WITH RECOVERY -> brings ONLINE!
        let rep3 = complete_recovery(&dst_dir).unwrap();
        assert_eq!(rep3.recovery_state, "ONLINE");
        assert_eq!(rep3.rows_restored, 6);

        let restored = CatalogManager::open(dst_dir).unwrap();
        assert_eq!(
            restored.get_database("ChainDB").unwrap().state,
            cassql_catalog::DatabaseState::Online
        );
        let restored_sk = restored.storage_key_for("ChainDB", "dbo", "users").unwrap();
        let rows = restored.storage_ref().scan_rows(&restored_sk).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3], b"row4:dave");
    }

    #[test]
    fn test_external_sql_server_mtf_bak_honest_inspection_and_diagnostics() {
        // Construct a real binary MTF 1.0 container mimicking Microsoft SQL Server's
        // TAPE + SSET + MQDA containing real 8KB Boot Page, File Header Page, and Data Page!
        let bak_path = temp_test_dir("mssql_ext").join("northwind.bak");
        let dst_dir = temp_test_dir("mssql_dst");

        let lsn = PageLsn {
            vlf_seq: 40,
            block_offset: 128,
            slot: 1,
        };
        let boot_page = BootPageInfo {
            db_version: 957,
            create_version: 957,
            status: 0,
            db_id: 7,
            db_name: "Northwind".to_string(),
            compatibility_level: 160,
            create_lsn: lsn,
        }
        .encode_to_page();

        let fh_page = FileHeaderInfo {
            file_id: 1,
            logical_name: "Northwind".to_string(),
            physical_name: r"C:\MSSQL\DATA\Northwind.mdf".to_string(),
            size_pages: 512,
            sector_size: 4096,
            lsn,
            record_count: 5,
        }
        .encode_to_page();

        let rec = SqlDataRecord::encode_primary(&101i32.to_le_bytes(), 2, &[], &[b"Chai Tea"]);
        let data_page = build_sql_page(SqlPageType::Data, 1, 200, 555777, lsn, &[rec]);

        let mut mqda = Vec::with_capacity(SQL_PAGE_SIZE * 3);
        mqda.extend_from_slice(&fh_page);
        mqda.extend_from_slice(&boot_page);
        mqda.extend_from_slice(&data_page);

        {
            let f = File::create(&bak_path).unwrap();
            let tape = TapeDblk {
                common: CommonDblkHeader::new(DblkType::Tape, 0, 1),
                media_family_id: 0xABCD_EF01,
                tape_attributes: 0,
                media_sequence_number: 1,
                password_encryption_algorithm: 0,
                soft_filemark_block_size: 2,
                media_based_catalog_type: 0,
                media_name: "MSSQL_Northwind_Media".to_string(),
                media_description: String::new(),
                media_password: String::new(),
                software_name: "Microsoft SQL Server".to_string(),
                format_logical_block_size: 1024,
                software_vendor_id: 0x0001,
                media_date: MtfDateTime::now(),
                mtf_major_version: 1,
            };
            let mut w = MtfWriter::create(f, &tape).unwrap();
            let sset = SsetDblk {
                common: CommonDblkHeader::new(DblkType::Sset, 0, 0),
                sset_attributes: mtf::MTF_SSET_NORMAL,
                password_encryption_algorithm: 0,
                software_compression_algorithm: 0,
                software_vendor_id: 0x0001,
                data_set_number: 1,
                data_set_name: "Northwind-Full Database Backup".to_string(),
                data_set_description: String::new(),
                data_set_password: String::new(),
                user_name: "BUILTIN\\Administrators".to_string(),
                physical_block_address: 0,
                media_write_date: MtfDateTime::now(),
                software_major_version: 16,
                software_minor_version: 0,
                time_zone: 0,
                mtf_minor_version: 0,
                media_catalog_version: 1,
            };
            let (_n, eset_pba) = w
                .write_backup_set(
                    sset,
                    None,
                    &[MtfStreamWrite {
                        stream_id: *b"MQDA",
                        media_format_attributes: 0,
                        encryption_algorithm: 0,
                        compression_algorithm: 0,
                        payload: &mqda,
                    }],
                )
                .unwrap();
            w.finish(eset_pba).unwrap();
        }

        // inspect_backup identifies Microsoft SQL Server MTF + SQL Server 2022 Boot Page!
        let info = inspect_backup(&bak_path).unwrap();
        assert!(info.is_mtf_like);
        assert_eq!(
            info.source_format,
            Some(BackupSourceFormat::MicrosoftSqlServerMtf)
        );
        assert!(info
            .sql_server_version
            .as_deref()
            .unwrap()
            .contains("SQL Server 2022"));

        // HEADERONLY / FILELISTONLY / LABELONLY / VERIFYONLY all work on external MSSQL MTF!
        let hdrs = restore_headeronly(&bak_path).unwrap();
        assert_eq!(hdrs.len(), 1);
        assert_eq!(hdrs[0].database_name, "Northwind");
        assert_eq!(hdrs[0].compatibility_level, 160);
        assert_eq!(hdrs[0].database_version, 957);
        assert_eq!(hdrs[0].software_version_major, 16);
        assert_eq!(hdrs[0].source_format, BackupSourceFormat::MicrosoftSqlServerMtf);

        let files = restore_filelistonly(&bak_path, 1).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].logical_name, "Northwind");
        assert_eq!(files[0].size_bytes, 512 * 8192);

        let label = restore_labelonly(&bak_path).unwrap();
        assert_eq!(label.software_name, "Microsoft SQL Server");

        let ver = restore_verifyonly(&bak_path, 1).unwrap();
        assert!(ver.valid && ver.checksum_verified);

        // restore_database_full refuses to fake/drop schema and returns detailed diagnostic report!
        let err = restore_database_full(&bak_path, &dst_dir, &RestoreOptions::default())
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Northwind"));
        assert!(msg.contains("3 valid pages"));
        assert!(msg.contains("1 data pages"));
        assert!(msg.contains("1 decoded data records"));
    }

    #[test]
    fn test_with_replace_standby_and_legacy_restore_database_wrapper() {
        let src_dir = temp_test_dir("rep_src");
        let bak_path = temp_test_dir("rep_bak").join("replace.bak");
        let dst_dir = temp_test_dir("rep_dst");
        let standby_file = temp_test_dir("rep_standby").join("undo.trn");

        let mut cat = seed_sample_db(&src_dir, "ReplaceDB");
        // Add real catalog objects (view, index, procedure) to verify snapshot round-trip!
        cat.create_view("dbo", "v_all_users", "SELECT id, name FROM dbo.users")
            .unwrap();
        cat.create_index(cassql_catalog::IndexCatalogMeta {
            index_id: 0,
            database: "ReplaceDB".into(),
            name: "ix_users_name".into(),
            schema: "dbo".into(),
            table: "users".into(),
            is_unique: false,
            is_clustered: false,
            is_primary_key: false,
            is_unique_constraint: false,
            columns: vec![cassql_catalog::IndexColumnMeta {
                name: "name".into(),
                is_descending: false,
            }],
            include_columns: vec![],
            filter_expr: None,
            is_disabled: false,
        })
        .unwrap();

        backup_database(&cat, "ReplaceDB", &bak_path, &BackupOptions::default()).unwrap();

        // Backward-compatible restore_database() wrapper works cleanly!
        let summary = restore_database(&bak_path, &dst_dir).unwrap();
        assert!(summary.contains("ReplaceDB"));
        assert!(summary.contains("2 tables"));
        assert!(summary.contains("5 rows"));

        // Verify restored view and index exist in CatalogManager!
        let restored = CatalogManager::open(dst_dir.clone()).unwrap();
        assert_eq!(restored.list_views_in_db("ReplaceDB", None).len(), 1);
        assert!(restored
            .list_indexes_in_db("ReplaceDB", Some("dbo"), Some("users"))
            .iter()
            .any(|idx| idx.name == "ix_users_name"));

        // Restore with WITH REPLACE + WITH STANDBY
        let rep = restore_database_full(
            &bak_path,
            &dst_dir,
            &RestoreOptions {
                replace: true,
                recovery_mode: RecoveryMode::Standby(standby_file.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.recovery_state, "STANDBY");
        assert_eq!(rep.views_restored, 1);
        assert!(rep.indexes_restored >= 1);
        assert!(standby_file.exists());
    }

    #[test]
    fn test_external_sql_server_encrypted_and_compressed_errors() {
        let dir = temp_test_dir("mssql_flags");
        let enc_bak = dir.join("enc_mssql.bak");
        let cmp_bak = dir.join("cmp_mssql.bak");
        let dst = temp_test_dir("mssql_flags_dst");

        let write_ext = |path: &Path, enc_algo: u16, cmp_algo: u16| {
            let f = File::create(path).unwrap();
            let tape = TapeDblk {
                common: CommonDblkHeader::new(DblkType::Tape, 0, 1),
                media_family_id: 0x9988_7766,
                tape_attributes: 0,
                media_sequence_number: 1,
                password_encryption_algorithm: enc_algo,
                soft_filemark_block_size: 2,
                media_based_catalog_type: 0,
                media_name: "ExtMedia".into(),
                media_description: String::new(),
                media_password: String::new(),
                software_name: "Microsoft SQL Server".into(),
                format_logical_block_size: 1024,
                software_vendor_id: 0x0001,
                media_date: MtfDateTime::now(),
                mtf_major_version: 1,
            };
            let mut w = MtfWriter::create(f, &tape).unwrap();
            let sset = SsetDblk {
                common: CommonDblkHeader::new(DblkType::Sset, 0, 0),
                sset_attributes: mtf::MTF_SSET_NORMAL,
                password_encryption_algorithm: enc_algo,
                software_compression_algorithm: cmp_algo,
                software_vendor_id: 0x0001,
                data_set_number: 1,
                data_set_name: "ExtDB".into(),
                data_set_description: String::new(),
                data_set_password: String::new(),
                user_name: "sa".into(),
                physical_block_address: 0,
                media_write_date: MtfDateTime::now(),
                software_major_version: 16,
                software_minor_version: 0,
                time_zone: 0,
                mtf_minor_version: 0,
                media_catalog_version: 1,
            };
            let (_n, pba) = w
                .write_backup_set(
                    sset,
                    None,
                    &[MtfStreamWrite {
                        stream_id: *b"MQDA",
                        media_format_attributes: 0,
                        encryption_algorithm: enc_algo,
                        compression_algorithm: cmp_algo,
                        payload: b"opaque_sql_server_stream_bytes",
                    }],
                )
                .unwrap();
            w.finish(pba).unwrap();
        };

        write_ext(&enc_bak, 3, 0);
        write_ext(&cmp_bak, 0, 2);

        let err_enc = restore_database_full(&enc_bak, &dst, &RestoreOptions::default()).unwrap_err();
        assert!(err_enc.to_string().contains("encrypted"));

        let err_cmp = restore_database_full(&cmp_bak, &dst, &RestoreOptions::default()).unwrap_err();
        assert!(err_cmp.to_string().contains("compression"));
    }

    #[test]
    fn test_regression_sset_pba_overflow_rejected_cleanly() {
        // Finding #9: crafted SSET with physical_block_address = u64::MAX must not overflow/panic
        let tape = TapeDblk {
            common: CommonDblkHeader::new(DblkType::Tape, 0, 1),
            media_family_id: 0x1122_3344,
            tape_attributes: 0,
            media_sequence_number: 1,
            password_encryption_algorithm: 0,
            soft_filemark_block_size: 2,
            media_based_catalog_type: 0,
            media_name: "OverflowTest".into(),
            media_description: String::new(),
            media_password: String::new(),
            software_name: "casSQL Native Backup Engine 1.0".into(),
            format_logical_block_size: 1024,
            software_vendor_id: mtf::CASSQL_VENDOR_ID,
            media_date: MtfDateTime::now(),
            mtf_major_version: 1,
        };
        let mut raw = tape.encode();

        let sset = SsetDblk {
            common: CommonDblkHeader::new(DblkType::Sset, 1, 2),
            sset_attributes: mtf::MTF_SSET_NORMAL,
            password_encryption_algorithm: 0,
            software_compression_algorithm: 0,
            software_vendor_id: mtf::CASSQL_VENDOR_ID,
            data_set_number: 1,
            data_set_name: "OverflowSet".into(),
            data_set_description: String::new(),
            data_set_password: String::new(),
            user_name: "sa".into(),
            physical_block_address: u64::MAX,
            media_write_date: MtfDateTime::now(),
            software_major_version: 16,
            software_minor_version: 0,
            time_zone: 0,
            mtf_minor_version: 0,
            media_catalog_version: 1,
        };
        let mut sset_block = sset.encode_header_only();
        // Append SPAD to pad SSET to 1024 bytes so framing is valid up to overflow check
        let spad_len = (1024 - sset_block.len() - mtf::MTF_STREAM_HDR_SIZE) as u64;
        let mut spad_hdr = [0u8; mtf::MTF_STREAM_HDR_SIZE];
        StreamHeader::new(*b"SPAD", spad_len).encode(&mut spad_hdr);
        sset_block.extend_from_slice(&spad_hdr);
        sset_block.resize(1024, 0);
        raw.extend_from_slice(&sset_block);

        let mut cursor = Cursor::new(raw);
        let err = parse_mtf_container(&mut cursor).unwrap_err();
        assert!(
            err.to_string().contains("overflows byte offset"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn test_regression_backup_crypto_salted_pbkdf2_raw_key_and_atomic_state_writes() {
        // Finding #11: verify salted PBKDF2-HMAC-SHA256 + OsRng (BackupCrypto), raw 32-byte key
        // support, and atomic temp+sync+rename JSON state persistence with zero leftover temp files.
        let src_dir = temp_test_dir("reg11_src");
        let bak_dir = temp_test_dir("reg11_bak");
        let bak1 = bak_dir.join("pass1.bak");
        let bak2 = bak_dir.join("pass2.bak");
        let bak_raw = bak_dir.join("rawkey.bak");
        let dst_pass = temp_test_dir("reg11_dst_pass");
        let dst_raw = temp_test_dir("reg11_dst_raw");

        let cat = seed_sample_db(&src_dir, "HardenedDB");

        // Two backups with identical passphrase MUST produce distinct CSPG envelopes (fresh OsRng salt + nonce)
        let pass_opts = BackupOptions {
            compression: true,
            checksum: true,
            encryption_key: Some(b"SamePassphrase2026!".to_vec()),
            ..Default::default()
        };
        backup_database(&cat, "HardenedDB", &bak1, &pass_opts).unwrap();
        backup_database(&cat, "HardenedDB", &bak2, &pass_opts).unwrap();

        let mut f1 = File::open(&bak1).unwrap();
        let c1 = parse_mtf_container(&mut f1).unwrap();
        let ct1 = read_stream_data(&mut f1, c1.sets[0].find_stream(b"CSPG").unwrap()).unwrap();

        let mut f2 = File::open(&bak2).unwrap();
        let c2 = parse_mtf_container(&mut f2).unwrap();
        let ct2 = read_stream_data(&mut f2, c2.sets[0].find_stream(b"CSPG").unwrap()).unwrap();

        assert_ne!(ct1, ct2, "identical passphrases must use unique random salt/nonce");
        assert_eq!(&ct1[0..8], b"CSBKENC1", "CSPG must use cassql-crypto BackupCrypto envelope");

        // Restore passphrase backup and verify atomic JSON writes leave no leftover .tmp files
        let rep = restore_database_full(
            &bak1,
            &dst_pass,
            &RestoreOptions {
                decryption_key: Some(b"SamePassphrase2026!".to_vec()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.rows_restored, 5);
        assert!(dst_pass.join("restore_state_hardeneddb.json").exists());
        assert!(dst_pass.join("extended_catalog.json").exists());
        for entry in std::fs::read_dir(&dst_pass).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.contains(".tmp."), "leftover temp file found: {}", name);
        }

        // Non-UTF-8 raw 32-byte key round-trip + wrong-key rejection
        let raw_key = vec![0xFEu8; 32];
        let mut wrong_raw_key = raw_key.clone();
        wrong_raw_key[0] ^= 0x01;

        backup_database(
            &cat,
            "HardenedDB",
            &bak_raw,
            &BackupOptions {
                encryption_key: Some(raw_key.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(restore_database_full(
            &bak_raw,
            &dst_raw,
            &RestoreOptions {
                decryption_key: Some(wrong_raw_key),
                ..Default::default()
            },
        )
        .is_err());

        let rep_raw = restore_database_full(
            &bak_raw,
            &dst_raw,
            &RestoreOptions {
                decryption_key: Some(raw_key),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_raw.rows_restored, 5);
    }

    fn sql_no(e: &cassql_core::CasError) -> i32 {
        match e {
            cassql_core::CasError::Sql { number, .. } => *number,
            cassql_core::CasError::Storage(_) => 824,
            _ => -1,
        }
    }

    #[test]
    fn test_bak_whole_file_crc_detects_any_single_byte_change() {
        let src = temp_test_dir("crc_src");
        let dir = temp_test_dir("crc_bak");
        let cat = seed_sample_db(&src, "CrcDB");
        let bak = dir.join("c.bak");
        backup_database(
            &cat,
            "CrcDB",
            &bak,
            &BackupOptions {
                checksum: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(restore_verifyonly_opts(&bak, 1, true).unwrap().checksum_verified);
        let orig = std::fs::read(&bak).unwrap();
        // every 7th byte, plus first and last ones: padding and trailer included
        let mut idx: Vec<usize> = (0..orig.len()).step_by(7).collect();
        idx.push(orig.len() - 1);
        for i in idx {
            let mut b = orig.clone();
            b[i] ^= 0xFF;
            let p = dir.join("x.bak");
            std::fs::write(&p, &b).unwrap();
            assert!(
                restore_verifyonly_opts(&p, 1, true).is_err(),
                "byte {i} of {} not detected",
                orig.len()
            );
        }
    }

    #[test]
    fn test_bak_verifyonly_with_checksum_without_checksum_is_3187() {
        let src = temp_test_dir("nock_src");
        let dir = temp_test_dir("nock_bak");
        let cat = seed_sample_db(&src, "NoCkDB");
        let bak = dir.join("n.bak");
        backup_database(
            &cat,
            "NoCkDB",
            &bak,
            &BackupOptions { checksum: false, ..Default::default() },
        )
        .unwrap();
        let e = restore_verifyonly_opts(&bak, 1, true).unwrap_err();
        assert_eq!(sql_no(&e), 3187);
        assert!(restore_verifyonly_opts(&bak, 1, false).is_ok());
    }

    #[test]
    fn test_bak_missing_file_and_folder_errors_3201_3241() {
        let dir = temp_test_dir("err_dir");
        let e = restore_headeronly(&dir.join("nada.bak")).unwrap_err();
        assert_eq!(sql_no(&e), 3201);
        let junk = dir.join("junk.bak");
        std::fs::write(&junk, b"this is not a backup file at all, just text").unwrap();
        assert_eq!(sql_no(&restore_labelonly(&junk).unwrap_err()), 3241);
        let src = temp_test_dir("err_src");
        let cat = seed_sample_db(&src, "ErrDB");
        let e = backup_database(&cat, "ErrDB", &dir.join("no_such_dir").join("x.bak"), &BackupOptions::default())
            .unwrap_err();
        assert_eq!(sql_no(&e), 3201);
        assert!(!dir.join("no_such_dir").exists(), "BACKUP must not create folders");
    }

    #[test]
    fn test_bak_log_chain_rules_4305_4319_3153_3117_and_stopat() {
        let src = temp_test_dir("lc_src");
        let dir = temp_test_dir("lc_bak");
        let dst = temp_test_dir("lc_dst");
        let mut cat = seed_sample_db(&src, "LogDB");
        let users_sk = cat.storage_key_for("LogDB", "dbo", "users").unwrap();
        fn rec(
            cat: &CatalogManager,
            dir: &Path,
            h: &mut Vec<BackupHeaderInfo>,
            kind: BackupType,
            name: &str,
        ) {
            h.push(
                backup_database(
                    cat,
                    "LogDB",
                    &dir.join(name),
                    &BackupOptions { backup_type: kind, record_history: true, ..Default::default() },
                )
                .unwrap(),
            );
        }
        let mut hs = Vec::new();
        // LOG / DIFF without a full backup are rejected by the pre-flight check (4214 / 3035)
        let e = validate_backup_request(&cat, "LogDB", BackupType::TransactionLog, false).unwrap_err();
        assert_eq!(sql_no(&e), 4214);
        let e = validate_backup_request(&cat, "LogDB", BackupType::Differential, false).unwrap_err();
        assert_eq!(sql_no(&e), 3035);
        let e = validate_backup_request(&cat, "nao_existe", BackupType::Full, false).unwrap_err();
        assert_eq!(sql_no(&e), 911);
        rec(&cat, &dir, &mut hs, BackupType::Full, "full.bak");
        cat.storage().insert_row(&users_sk, b"row4:dave".to_vec()).unwrap();
        rec(&cat, &dir, &mut hs, BackupType::TransactionLog, "l1.trn");
        cat.storage().insert_row(&users_sk, b"row5:erin".to_vec()).unwrap();
        rec(&cat, &dir, &mut hs, BackupType::TransactionLog, "l2.trn");
        // chain LSNs are contiguous: log2 starts where log1 ended
        assert_eq!(hs[2].first_lsn, hs[1].last_lsn);
        assert_eq!(hs[1].first_lsn, hs[0].last_lsn);
        // BACKUP LOG on a SIMPLE database is 4208
        let mut simple = seed_sample_db(&temp_test_dir("lc_simple"), "SimpleDB");
        simple
            .alter_database_recovery_model("SimpleDB", cassql_catalog::RecoveryModel::Simple)
            .unwrap();
        let e = validate_backup_request(&simple, "SimpleDB", BackupType::TransactionLog, false).unwrap_err();
        assert_eq!(sql_no(&e), 4208);

        let nr = |file: &str, log: bool| {
            restore_database_full(
                &dir.join(file),
                &dst,
                &RestoreOptions {
                    is_log_restore: log,
                    recovery_mode: RecoveryMode::NoRecovery,
                    ..Default::default()
                },
            )
        };
        // a log backup cannot create the database (4319) nor be restored with RESTORE DATABASE (3153)
        assert_eq!(sql_no(&nr("l1.trn", true).unwrap_err()), 4319);
        assert_eq!(sql_no(&nr("l1.trn", false).unwrap_err()), 3153);
        // a full backup cannot be restored with RESTORE LOG
        assert_eq!(sql_no(&nr("full.bak", true).unwrap_err()), 3153);
        nr("full.bak", false).unwrap();
        // skipping log1 => 4305
        assert_eq!(sql_no(&nr("l2.trn", true).unwrap_err()), 4305);
        nr("l1.trn", true).unwrap();
        // log1 again: already applied => 4326
        assert_eq!(sql_no(&nr("l1.trn", true).unwrap_err()), 4326);
        // STOPAT before the whole log starts is 4338
        let e = restore_database_full(
            &dir.join("l2.trn"),
            &dst,
            &RestoreOptions {
                is_log_restore: true,
                stop_at: Some("2000-01-01T00:00:00".into()),
                recovery_mode: RecoveryMode::NoRecovery,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(sql_no(&e), 4338);
        nr("l2.trn", true).unwrap();
        // the state file is per database and its guid list stays bounded
        let st = std::fs::read_to_string(dst.join("restore_state_logdb.json")).unwrap();
        assert!(st.contains("RESTORING"));
        assert!(!dst.join("restore_state.json").exists());
        let rep = complete_recovery_db(&dst, "LogDB").unwrap();
        assert_eq!(rep.recovery_state, "ONLINE");
        assert_eq!(sql_no(&complete_recovery_db(&dst, "LogDB").unwrap_err()), 3153);
    }

    #[test]
    fn test_bak_stripe_set_splits_and_restore_joins() {
        let src = temp_test_dir("st_src");
        let dir = temp_test_dir("st_bak");
        let dst = temp_test_dir("st_dst");
        let cat = seed_sample_db(&src, "StripeDB");
        let guid = uuid::Uuid::new_v4().to_string();
        let files: Vec<_> = (0..3).map(|i| dir.join(format!("s{i}.bak"))).collect();
        for (i, p) in files.iter().enumerate() {
            backup_database(
                &cat,
                "StripeDB",
                p,
                &BackupOptions {
                    stripe: Some((i as u32, 3)),
                    set_guid: Some(guid.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        // one device alone: 3231
        let e = restore_database_full(&files[0], &dst, &RestoreOptions::default()).unwrap_err();
        assert_eq!(sql_no(&e), 3231);
        let rep = restore_database_full(
            &files[1],
            &dst,
            &RestoreOptions {
                extra_sources: vec![files[0].clone(), files[2].clone()],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep.rows_restored, 5);
        let c = CatalogManager::open(dst).unwrap();
        let sk = c.storage_key_for("StripeDB", "dbo", "users").unwrap();
        let mut rows = c.storage_ref().scan_rows(&sk).unwrap();
        rows.sort();
        assert_eq!(rows, vec![b"row1:alice".to_vec(), b"row2:bob".to_vec(), b"row3:carol".to_vec()]);
    }

    #[test]
    fn test_bak_history_msdb_views_and_devices() {
        let src = temp_test_dir("h_src");
        let dir = temp_test_dir("h_bak");
        let cat = seed_sample_db(&src, "HistDB");
        backup_database(&cat, "HistDB", &dir.join("h.bak"), &BackupOptions::default()).unwrap();
        let (cols, rows) = msdb_view(&src, "backupset").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(cols.iter().any(|(n, _)| n == "backup_finish_date"));
        assert_eq!(cols.len(), rows[0].len());
        for v in ["backupmediafamily", "backupmediaset", "backupfile", "backupfilegroup", "restorehistory", "restorefile", "logmarkhistory"] {
            let (c, r) = msdb_view(&src, v).unwrap();
            assert!(r.iter().all(|row| row.len() == c.len()), "{v}");
        }
        history::add_device(&src, "dev1", &dir.join("d.bak").display().to_string()).unwrap();
        assert_eq!(sql_no(&history::add_device(&src, "DEV1", "x").unwrap_err()), 15026);
        assert_eq!(history::resolve_device(&src, "Dev1").unwrap().name, "dev1");
        history::drop_device(&src, "dev1").unwrap();
        assert!(history::resolve_device(&src, "dev1").is_none());
        assert_eq!(history::delete_history(&src, None, Some("HistDB")).unwrap(), 1);
        assert!(msdb_view(&src, "backupset").unwrap().1.is_empty());
    }

    #[test]
    fn test_bak_volume_20k_rows_backup_restore_is_fast() {
        let src = temp_test_dir("vol_src");
        let dir = temp_test_dir("vol_bak");
        let dst = temp_test_dir("vol_dst");
        let mut cat = seed_sample_db(&src, "VolDB");
        let sk = cat.storage_key_for("VolDB", "dbo", "users").unwrap();
        let rows: Vec<Vec<u8>> = (0..20_000).map(|i| format!("row{i}:nome repetido {i}").into_bytes()).collect();
        let t = std::time::Instant::now();
        cat.storage().insert_rows_bulk(&sk, rows).unwrap();
        let t_ins = t.elapsed();
        let bak = dir.join("v.bak");
        let t = std::time::Instant::now();
        backup_database(&cat, "VolDB", &bak, &BackupOptions::default()).unwrap();
        let t_bak = t.elapsed();
        let t = std::time::Instant::now();
        let rep = restore_database_full(&bak, &dst, &RestoreOptions::default()).unwrap();
        let t_res = t.elapsed();
        eprintln!("VOL insert={t_ins:?} backup={t_bak:?} restore={t_res:?}");
        assert_eq!(rep.rows_restored, 20_005);
        assert!(t_res.as_secs() < 20, "restore too slow: {t_res:?}");
    }

    #[test]
    fn test_headeronly_has_checksum_reflects_backup_option() {
        let src = temp_test_dir("hdr_ck_src");
        let dir = temp_test_dir("hdr_ck_bak");
        let cat = seed_sample_db(&src, "HdrCkDB");

        // Default BackupOptions must have checksum == false (SQL Server default NO_CHECKSUM)
        assert!(!BackupOptions::default().checksum);

        // 1. Backup with checksum: false -> HEADERONLY must report has_checksum == false
        let bak_no_ck = dir.join("no_ck.bak");
        let hdr_no = backup_database(
            &cat,
            "HdrCkDB",
            &bak_no_ck,
            &BackupOptions {
                checksum: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!hdr_no.has_checksum);
        let read_no = restore_headeronly(&bak_no_ck).unwrap();
        assert_eq!(read_no.len(), 1);
        assert!(!read_no[0].has_checksum);
        let ver_no = restore_verifyonly(&bak_no_ck, 1).unwrap();
        assert!(ver_no.valid && !ver_no.checksum_verified);
        assert_eq!(sql_no(&restore_verifyonly_opts(&bak_no_ck, 1, true).unwrap_err()), 3187);

        // 2. Backup with checksum: true -> HEADERONLY must report has_checksum == true
        let bak_with_ck = dir.join("with_ck.bak");
        let hdr_yes = backup_database(
            &cat,
            "HdrCkDB",
            &bak_with_ck,
            &BackupOptions {
                checksum: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(hdr_yes.has_checksum);
        let read_yes = restore_headeronly(&bak_with_ck).unwrap();
        assert_eq!(read_yes.len(), 1);
        assert!(read_yes[0].has_checksum);
        let ver_yes = restore_verifyonly_opts(&bak_with_ck, 1, true).unwrap();
        assert!(ver_yes.valid && ver_yes.checksum_verified);

        // 3. Multi-set NOINIT: set 1 without checksum, set 2 with checksum
        let bak_mixed = dir.join("mixed.bak");
        backup_database(
            &cat,
            "HdrCkDB",
            &bak_mixed,
            &BackupOptions {
                checksum: false,
                init: true,
                ..Default::default()
            },
        )
        .unwrap();
        backup_database(
            &cat,
            "HdrCkDB",
            &bak_mixed,
            &BackupOptions {
                checksum: true,
                init: false,
                ..Default::default()
            },
        )
        .unwrap();
        let mixed_hdrs = restore_headeronly(&bak_mixed).unwrap();
        assert_eq!(mixed_hdrs.len(), 2);
        assert!(!mixed_hdrs[0].has_checksum);
        assert!(mixed_hdrs[1].has_checksum);
    }
}
