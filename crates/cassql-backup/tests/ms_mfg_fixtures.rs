//! Real Microsoft SQL Server databases with many data files and filegroups: the sample databases with
//! a memory-optimized container and, in WideWorldImporters, the tables in a filegroup of their own.
//! Ignored by default, it needs the fixture folder:
//! `CASSQL_BAK_FIXTURES=<dir> cargo test -p cassql-backup --test ms_mfg_fixtures -- --ignored`

use cassql_backup::msbak::MsBackup;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    std::env::var_os("CASSQL_BAK_FIXTURES").expect("CASSQL_BAK_FIXTURES must point to the fixture folder").into()
}

/// Rows of a TSV with a header line, as `column -> value` lookups.
fn tsv(path: &Path) -> Vec<HashMap<String, String>> {
    let file = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut lines = file.lines().filter(|l| !l.is_empty());
    let head: Vec<String> = lines.next().unwrap().split('\t').map(String::from).collect();
    lines.map(|l| head.iter().cloned().zip(l.split('\t').map(String::from)).collect()).collect()
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn files_and_filegroups_are_listed_as_the_server_does() {
    for name in ["AdventureWorks2016", "AdventureWorks2016_EXT", "AdventureWorks2019", "AdventureWorks2022", "AdventureWorks2025", "WideWorldImporters-Full"] {
        let bak = root().join(format!("ext/{name}.bak"));
        let d = root().join(format!("v25/completo/ext/{name}"));
        let bit = |b: bool| (b as u8).to_string();
        let mut got: Vec<[String; 8]> = cassql_backup::restore_filelistonly(&bak, 1).unwrap().into_iter().map(|x| [
            x.logical_name, x.file_type, x.file_group_name.unwrap_or_else(|| "\\N".into()), x.size_bytes.to_string(), x.file_id.to_string(),
            x.file_group_id.to_string(), bit(x.is_read_only), bit(x.is_present),
        ]).collect();
        let cols = ["LogicalName", "Type", "FileGroupName", "Size", "FileId", "FileGroupId", "IsReadOnly", "IsPresent"];
        let mut want: Vec<[String; 8]> = tsv(&d.join("FILELISTONLY.tsv")).iter().map(|r| cols.map(|c| r[c].clone())).collect();
        got.sort();
        want.sort();
        assert_eq!(got, want, "{name}: FILELISTONLY");
        let head = &cassql_backup::restore_headeronly(&bak).unwrap()[0];
        assert_eq!(head.backup_type.to_string(), tsv(&d.join("HEADERONLY.tsv"))[0]["BackupType"], "{name}: BackupType");
    }
}

/// The memory-optimized tables of WideWorldImporters: their rows are not in data pages.
const IN_MEMORY: [&str; 2] = ["Warehouse.ColdRoomTemperatures", "Warehouse.VehicleTemperatures"];

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn memory_optimized_tables_are_left_out_by_name() {
    let ms = MsBackup::open(&root().join("ext/WideWorldImporters-Full.bak")).unwrap().unwrap();
    let (r, _) = ms.reader(1, true).unwrap();
    for table in IN_MEMORY {
        assert!(!r.tables().iter().any(|t| format!("{}.{}", t.schema, t.name) == table), "{table} read as an empty table");
        assert!(r.notes().iter().any(|n| n.contains(&format!("table {table} not imported ("))), "{table} has no note");
    }
}

/// The user tables are in the second data file (USERDATA). `CONTINUE_AFTER_ERROR`: this backup has log to apply.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn tables_in_a_second_filegroup_are_read_from_their_own_file() {
    let bak = root().join("ext/WideWorldImporters-Full.bak");
    let ms = MsBackup::open(&bak).unwrap().unwrap();
    let (mut r, _) = ms.reader(1, true).unwrap();
    let names: Vec<(String, String, i64)> = r.tables().iter().map(|t| (t.schema.clone(), t.name.clone(), t.rows)).collect();
    let mut rows = vec![0i64; names.len()];
    r.scan_all(&mut |i, _| {
        rows[i] += 1;
        Ok(())
    }).unwrap();
    let mut seen = 0;
    for w in tsv(&root().join("v25/completo/ext/WideWorldImporters-Full/gabarito/colunas.tsv")) {
        let label = format!("{}.{}", w["schema"], w["tabela"]);
        match names.iter().position(|(s, t, _)| *s == w["schema"] && *t == w["tabela"]) {
            Some(_) if IN_MEMORY.contains(&label.as_str()) => {}
            Some(i) => {
                assert_eq!(rows[i].to_string(), w["linhas"], "{label}");
                assert_eq!(rows[i], names[i].2, "{label}: rows read and rows in the catalog");
                seen += 1;
            }
            None => assert!(r.notes().iter().any(|n| n.contains(&format!("table {label} not imported ("))), "{label}: left out without a note"),
        }
    }
    assert!(seen >= 20, "only {seen} tables compared");
}
