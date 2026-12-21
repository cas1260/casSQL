//! Reads real Microsoft SQL Server databases with many data files and filegroups (backups and the
//! data files themselves) and compares them with what the server that wrote them exported.
//! Ignored by default, it needs the fixture folder:
//! `CASSQL_MFG_FIXTURES=<dir> cargo test -p cassql-backup --test ms_mfg_fixtures -- --ignored`

use cassql_backup::mdf_reader::{MdfColumn, MdfReader, MdfTableInfo};
use cassql_backup::msbak::MsBackup;
use cassql_types::{datetime, SqlValue};
use sha2::{Digest, Sha256};
use std::path::Path;

type Loaded = Vec<(MdfTableInfo, Vec<Vec<SqlValue>>)>;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

/// `CONVERT(varchar, float, 3)`: 17 significant digits, three-digit exponent.
fn sci(v: f64) -> String {
    let s = format!("{v:.16e}");
    let (m, e) = s.split_once('e').unwrap();
    let e: i32 = e.parse().unwrap();
    format!("{m}e{}{:03}", if e < 0 { '-' } else { '+' }, e.abs())
}

/// Value in the text form the truth files were exported with.
fn text(c: &MdfColumn, v: &SqlValue) -> String {
    match v {
        SqlValue::Null => "\\N".into(),
        SqlValue::Bool(b) => (*b as u8).to_string(),
        SqlValue::I8(n) => (*n as u8).to_string(),
        SqlValue::F32(f) => sci(*f as f64),
        SqlValue::F64(f) => sci(*f),
        SqlValue::Decimal { value, scale } => {
            let (p, a) = (10u128.pow(*scale as u32), value.unsigned_abs());
            let sign = if *value < 0 { "-" } else { "" };
            if *scale == 0 { format!("{sign}{a}") } else { format!("{sign}{}.{:0w$}", a / p, a % p, w = *scale as usize) }
        }
        SqlValue::Bytes(b) => format!("0x{}", hex(b)),
        SqlValue::Date(d) => datetime::format_date(*d),
        SqlValue::Time(t) => datetime::format_time(*t, Some(7)),
        SqlValue::DateTime(t) => datetime::format_datetime(*t, Some(if c.xtype == 42 { 7 } else { 3 })),
        SqlValue::DateTimeOffset(t, o) => datetime::format_datetimeoffset(*t, *o, Some(7)),
        SqlValue::Guid(g) => uuid::Uuid::from_bytes(*g).to_string().to_uppercase(),
        other => other.to_string_repr(),
    }
}

/// Bytes SQL Server stores for the value (`DATALENGTH`, `HASHBYTES`). The fixtures only hold
/// Latin-1 text in their single-byte columns.
fn raw(c: &MdfColumn, v: &SqlValue) -> Vec<u8> {
    match v {
        SqlValue::Bytes(b) => b.clone(),
        SqlValue::String(s) if matches!(c.xtype, 99 | 231 | 239) => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        SqlValue::String(s) if c.code_page == 65001 => s.as_bytes().to_vec(),
        SqlValue::String(s) => s.chars().map(|ch| ch as u8).collect(),
        other => panic!("no raw form for {other:?}"),
    }
}

/// `col` = the value; `col#dl` = `DATALENGTH`; `col#sha` = SHA-256.
fn field(c: &MdfColumn, v: &SqlValue, how: &str) -> String {
    match (how, v) {
        ("", _) => text(c, v),
        (_, SqlValue::Null) => "\\N".into(),
        ("dl", _) => raw(c, v).len().to_string(),
        ("sha", _) => hex(&Sha256::digest(raw(c, v))),
        _ => panic!("{how} of {v:?}"),
    }
}

/// Every table `r` holds; the row count must equal the one kept in the source catalog.
fn load(tag: &str, mut r: MdfReader, fails: &mut Vec<String>) -> (Loaded, Vec<String>) {
    let mut out: Loaded = r.tables().iter().map(|t| (t.clone(), Vec::new())).collect();
    let rep = r
        .scan_all(&mut |i, row| {
            out[i].1.push(row);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{tag}: {e}"));
    if rep.unsupported_values != 0 {
        fails.push(format!("{tag}: {} value(s) not decoded", rep.unsupported_values));
    }
    for (t, rows) in &out {
        if rows.len() as i64 != t.rows {
            fails.push(format!("{tag} {}.{}: {} rows read, catalog says {}", t.schema, t.name, rows.len(), t.rows));
        }
    }
    (out, r.notes().to_vec())
}

fn load_bak(bak: &Path, allow_fuzzy: bool, fails: &mut Vec<String>) -> (Loaded, Vec<String>) {
    let ms = MsBackup::open(bak).unwrap().unwrap_or_else(|| panic!("{}: not a Microsoft backup", bak.display()));
    let (r, _) = ms.reader(1, allow_fuzzy).unwrap_or_else(|e| panic!("{}: {e}", bak.display()));
    load(&bak.display().to_string(), r, fails)
}

/// Compares `names` of `table` with the truth file (empty = all columns), as multisets.
fn check(tag: &str, tables: &Loaded, table: &str, truth: &Path, names: &[&str], fails: &mut Vec<String>) {
    let Some((t, rows)) = tables.iter().find(|(t, _)| format!("{}.{}", t.schema, t.name) == table) else {
        return fails.push(format!("{tag}: table {table} not found"));
    };
    let all: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    let names = if names.is_empty() { &all[..] } else { names };
    let cols: Vec<(usize, &str)> = names
        .iter()
        .map(|n| {
            let (col, how) = n.split_once('#').unwrap_or((n, ""));
            (all.iter().position(|c| *c == col).unwrap_or_else(|| panic!("{table}.{col} not imported")), how)
        })
        .collect();
    let mut got: Vec<String> =
        rows.iter().map(|r| cols.iter().map(|&(i, how)| field(&t.columns[i], &r[i], how)).collect::<Vec<_>>().join("\t")).collect();
    let file = std::fs::read_to_string(truth).unwrap_or_else(|e| panic!("{}: {e}", truth.display()));
    let mut want: Vec<String> = file
        .split("\r\n")
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f = l.split('\t').zip(&cols).map(|(f, &(i, how))| match f.trim_end() {
                // `ISNULL(char_col, '\N')` pads the marker to the column width
                "\\N" => "\\N".to_string(),
                // `CONVERT(varchar, float, 3)` rounds a tie in the 17th digit either way: compare the number
                _ if how.is_empty() && matches!(t.columns[i].xtype, 59 | 62) => sci(f.parse().unwrap()),
                _ => f.to_string(),
            });
            f.collect::<Vec<_>>().join("\t")
        })
        .collect();
    got.sort();
    want.sort();
    if got != want {
        let i = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
        let cut = |s: Option<&String>| s.map(|s| s.chars().take(300).collect::<String>());
        fails.push(format!(
            "{tag} {table}: {} rows read, {} in truth; first difference:\n   got  {:?}\n   want {:?}",
            got.len(),
            want.len(),
            cut(got.get(i)),
            cut(want.get(i))
        ));
    }
}

/// Rows of a TSV with a header line, as `column -> value` lookups.
fn tsv(path: &Path) -> Vec<Vec<(String, String)>> {
    let file = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut lines = file.lines().filter(|l| !l.is_empty());
    let head: Vec<String> = lines.next().unwrap().split('\t').map(String::from).collect();
    lines.map(|l| head.iter().cloned().zip(l.split('\t').map(String::from)).collect()).collect()
}

fn col<'a>(row: &'a [(String, String)], name: &str) -> &'a str {
    row.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).unwrap_or_else(|| panic!("no column {name}"))
}

const LOB: [&str; 16] = [
    "id", "nvmax#dl", "nvmax#sha", "vbmax#dl", "vbmax#sha", "x#dl", "t#dl", "t#sha", "nt#dl", "nt#sha", "im#dl", "im#sha", "v1#dl",
    "v1#sha", "v2#dl", "v2#sha",
];

/// Every table of `mfg1` but those in `skip` matches its truth file, and its row count `rows.tsv`.
fn check_mfg1(tag: &str, d: &Path, t: &Loaded, skip: &[&str], fails: &mut Vec<String>) {
    for r in tsv(&d.join("rows.tsv")).iter().filter(|r| col(r, "db") == "mfg1") {
        let table = col(r, "table");
        if skip.contains(&table) {
            continue;
        }
        let names: &[&str] = if table == "dbo.LobSplit" { &LOB } else { &[] };
        check(tag, t, table, &d.join(format!("truth_{}.tsv", table.replace('.', "_"))), names, fails);
        let n = t.iter().find(|(x, _)| format!("{}.{}", x.schema, x.name) == table).map(|p| p.1.len().to_string());
        if n.as_deref() != Some(col(r, "rows")) {
            fails.push(format!("{tag} {table}: {n:?} rows, rows.tsv says {}", col(r, "rows")));
        }
    }
}

#[test]
#[ignore]
fn multi_file_and_filegroup_databases_read_back_the_values_the_server_exported() {
    let Ok(dir) = std::env::var("CASSQL_MFG_FIXTURES") else { return };
    let mut fails = Vec::new();
    let f = &mut fails;
    for v in ["v19", "v25"] {
        let d = Path::new(&dir).join(v);
        for bak in ["full.bak", "full_checksum.bak"] {
            let (t, _) = load_bak(&d.join(bak), false, f);
            check_mfg1(&format!("{v}/{bak}"), &d, &t, &[], f);
        }

        // FOR ATTACH: every data file, primary first and the rest out of order
        let att = d.join("attach");
        let mut names: Vec<String> = tsv(&att.join("files.tsv")).iter().map(|r| col(r, "file_name").to_string()).collect();
        names[1..].reverse();
        names[1..].rotate_left(3);
        let paths: Vec<String> = names.iter().map(|n| att.join(n).display().to_string()).collect();
        let (t, _) = load(&format!("{v}/attach"), MdfReader::open(&paths).unwrap_or_else(|e| panic!("{v}/attach: {e}")), f);
        check_mfg1(&format!("{v}/attach"), &d, &t, &[], f);
        // only the .mdf: the other files are looked for where the primary file recorded them, now gone
        let e = MdfReader::open(&paths[..1]).err().map(|e| e.to_string());
        if !e.as_deref().is_some_and(|e| e.contains("5120") && e.contains(&format!("work\\{v}\\p2.ndf"))) {
            f.push(format!("{v}/attach with p1.mdf only: expected error 5120 naming p2.ndf, got {e:?}"));
        }
        let twice = [paths[0].clone(), paths[1].clone(), paths[1].clone()];
        let e = MdfReader::open(&twice).err().map(|e| e.to_string());
        if !e.as_deref().is_some_and(|e| e.contains("more than once")) {
            f.push(format!("{v}/attach with a file given twice: expected a refusal, got {e:?}"));
        }
        let p = MdfReader::probe(&att.join("p1.mdf")).unwrap();
        let ids: Vec<i16> = p.files.iter().map(|x| x.file_id).collect();
        if ids != [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14] {
            f.push(format!("{v}: DBCC CHECKPRIMARYFILE files {ids:?}"));
        }

        // partial backup: FG_RO is not in it, so dbo.OnRO is left out with a note
        let (t, notes) = load_bak(&d.join("partial.bak"), false, f);
        check_mfg1(&format!("{v}/partial.bak"), &d, &t, &["dbo.OnRO"], f);
        let note = "table dbo.OnRO not imported (it is in filegroup FG_RO, which is not in this backup)";
        if t.iter().any(|(t, _)| t.name == "OnRO") || !notes.iter().any(|n| n == note) {
            f.push(format!("{v}/partial.bak: OnRO must be skipped with a note, notes {notes:?}"));
        }

        for bak in ["fg_primary.bak", "fg_a.bak"] {
            let e = MsBackup::open(&d.join(bak)).unwrap().unwrap().reader(1, false).err().map(|e| e.to_string());
            if !e.as_deref().is_some_and(|e| e.contains("filegroup")) {
                f.push(format!("{v}/{bak}: expected a refusal mentioning 'filegroup', got {e:?}"));
            }
        }

        // the memory-optimized container is listed but holds no pages; the disk table is read.
        // The 2019 set is fuzzy: its HEADERONLY FirstLSN is older than its CheckpointLSN.
        let ms = MsBackup::open(&d.join("mem_full.bak")).unwrap().unwrap();
        if ms.reader(1, false).is_ok() != (v == "v25") {
            f.push(format!("{v}/mem_full.bak: only the 2025 set is consistent without the log"));
        }
        let (t, _) = load_bak(&d.join("mem_full.bak"), true, f);
        check(&format!("{v}/mem_full.bak"), &t, "dbo.DiskSide", &d.join("truth_dbo_DiskSide.tsv"), &[], f);

        for bak in ["full", "partial", "fg_primary", "fg_a", "mem_full"] {
            let ms = MsBackup::open(&d.join(format!("{bak}.bak"))).unwrap().unwrap();
            let want = col(&tsv(&d.join(format!("headeronly_{bak}.tsv")))[0], "BackupType").to_string();
            if ms.headers()[0].backup_type.to_string() != want {
                f.push(format!("{v}/{bak}: HEADERONLY BackupType {}, server says {want}", ms.headers()[0].backup_type));
            }
            if bak == "fg_a" {
                continue;
            }
            let b = |x: bool| (x as u8).to_string();
            let mut got: Vec<String> = ms
                .file_list(1)
                .unwrap()
                .into_iter()
                .map(|x| {
                    let g = x.file_group_name.unwrap_or_else(|| "\\N".into());
                    format!("{} {} {g} {} {} {} {} {}", x.logical_name, x.file_type, x.size_bytes, x.file_id, x.file_group_id, b(x.is_read_only), b(x.is_present))
                })
                .collect();
            let cols = ["LogicalName", "Type", "FileGroupName", "Size", "FileId", "FileGroupId", "IsReadOnly", "IsPresent"];
            let rows = tsv(&d.join(format!("filelist_{bak}.tsv")));
            let mut want: Vec<String> = rows.iter().map(|r| cols.map(|c| col(r, c)).join(" ")).collect();
            got.sort();
            want.sort();
            if got != want {
                f.push(format!("{v}/{bak}: FILELISTONLY\n   got  {got:?}\n   want {want:?}"));
            }
        }
    }
    assert!(fails.is_empty(), "{} difference(s):\n{}", fails.len(), fails.join("\n"));
}
