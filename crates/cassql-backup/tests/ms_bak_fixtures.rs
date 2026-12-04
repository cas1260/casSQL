//! Reads real Microsoft SQL Server backups and compares every value with what the server that
//! wrote them exported (`truth_*.tsv`). Ignored by default, it needs the fixture folder:
//! `CASSQL_BAK_FIXTURES=<dir> cargo test -p cassql-backup --test ms_bak_fixtures -- --ignored`

use cassql_backup::mdf_reader::{MdfColumn, MdfTableInfo};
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

/// `col` = the value; `col#len` = `LEN`; `col#dl` = `DATALENGTH`; `col#sha` = SHA-256; `col#hex` = bytes.
fn field(c: &MdfColumn, v: &SqlValue, how: &str) -> String {
    match (how, v) {
        ("", _) => text(c, v),
        (_, SqlValue::Null) => "\\N".into(),
        ("len", SqlValue::String(s)) => s.trim_end_matches(' ').chars().count().to_string(),
        ("dl", _) => raw(c, v).len().to_string(),
        ("sha", _) => hex(&Sha256::digest(raw(c, v))),
        ("hex", _) => format!("0x{}", hex(&raw(c, v))),
        _ => panic!("{how} of {v:?}"),
    }
}

/// Every table of backup set `set`; the row count must equal the one kept in the source catalog.
fn load(bak: &Path, set: usize, allow_fuzzy: bool, fails: &mut Vec<String>) -> Loaded {
    let ms = MsBackup::open(bak).unwrap().unwrap_or_else(|| panic!("{}: not a Microsoft backup", bak.display()));
    let (mut r, _) = ms.reader(set, allow_fuzzy).unwrap_or_else(|e| panic!("{}: {e}", bak.display()));
    let mut out: Loaded = r.tables().iter().map(|t| (t.clone(), Vec::new())).collect();
    let rep = r
        .scan_all(&mut |i, row| {
            out[i].1.push(row);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{}: {e}", bak.display()));
    if rep.unsupported_values != 0 {
        fails.push(format!("{}: {} value(s) not decoded", bak.display(), rep.unsupported_values));
    }
    for (t, rows) in &out {
        if rows.len() as i64 != t.rows && !allow_fuzzy {
            fails.push(format!("{} {}.{}: {} rows read, catalog says {}", bak.display(), t.schema, t.name, rows.len(), t.rows));
        }
    }
    out
}

/// Compares `names` of `table` with columns `tcols` of the truth file (empty = all), as multisets.
fn check(tag: &str, tables: &Loaded, table: &str, truth: &Path, names: &[&str], tcols: &[usize], fails: &mut Vec<String>) {
    let Some((t, rows)) = tables.iter().find(|(t, _)| format!("{}.{}", t.schema, t.name) == table) else {
        return fails.push(format!("{tag}: table {table} not found"));
    };
    let all: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    let names = if names.is_empty() { &all[..] } else { names };
    let mut got: Vec<String> = rows
        .iter()
        .map(|r| {
            let f = names.iter().map(|n| {
                let (col, how) = n.split_once('#').unwrap_or((n, ""));
                let i = all.iter().position(|c| *c == col).unwrap_or_else(|| panic!("{table}.{col} not imported"));
                field(&t.columns[i], &r[i], how)
            });
            f.collect::<Vec<_>>().join("\t")
        })
        .collect();
    let file = std::fs::read_to_string(truth).unwrap_or_else(|e| panic!("{}: {e}", truth.display()));
    let mut want: Vec<String> = file
        .split("\r\n")
        .filter(|l| !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let pick: Vec<usize> = if tcols.is_empty() { (0..f.len()).collect() } else { tcols.to_vec() };
            // `ISNULL(char_col, '\N')` pads the marker to the column width
            let f = pick.iter().map(|&i| if f[i].trim_end() == "\\N" { "\\N" } else { f[i] });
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

#[test]
#[ignore]
fn microsoft_backups_read_back_the_values_the_server_exported() {
    let Ok(dir) = std::env::var("CASSQL_BAK_FIXTURES") else { return };
    let root = Path::new(&dir);
    let mut fails = Vec::new();
    let f = &mut fails;
    for v in ["v19", "v25"] {
        let d = root.join(v);
        for bak in ["full.bak", "full_checksum.bak", "variants/bs65536.bak", "variants/mts4m.bak"] {
            let t = load(&d.join(bak), 1, false, f);
            let tag = format!("{v}/{bak}");
            // the `variants` backups were taken after the 10 extra rows of `multi.bak` set 2
            let heap = if bak.starts_with("variants") { "truth_dbo_T_Heap_set2_full.tsv" } else { "truth_dbo_T_Heap.tsv" };
            check(&tag, &t, "dbo.T_Heap", &d.join(heap), &[], &[], f);
            check(&tag, &t, "dbo.T_Clustered", &d.join("truth_dbo_T_Clustered.tsv"), &[], &[], f);
            check(&tag, &t, "sales.T_Schema", &d.join("truth_sales_T_Schema.tsv"), &["id", "note#len", "note#sha"], &[], f);
            check(&tag, &t, "dbo.T_Empty", &d.join("truth_dbo_T_Empty.tsv"), &[], &[], f);
        }
        let t = load(&d.join("multi.bak"), 2, false, f);
        check(&format!("{v}/multi set 2"), &t, "dbo.T_Heap", &d.join("truth_dbo_T_Heap_set2_full.tsv"), &[], &[], f);
        let t = load(&d.join("holes/holes.bak"), 1, false, f);
        check(v, &t, "dbo.Keep1", &d.join("holes/truth_dbo_Keep1.tsv"), &[], &[], f);
        check(v, &t, "dbo.Keep2", &d.join("holes/truth_dbo_Keep2.tsv"), &[], &[], f);
        let t = load(&d.join("mf/multifile.bak"), 1, false, f);
        check(v, &t, "dbo.OnPrimary", &d.join("mf/truth_dbo_OnPrimary.tsv"), &[], &[], f);
        check(v, &t, "dbo.OnFg2", &d.join("mf/truth_dbo_OnFg2.tsv"), &[], &[], f);

        let t = load(&d.join("edge/edge3.bak"), 1, false, f);
        let lob = ["id", "t#dl", "t#sha", "nt#dl", "nt#sha", "im#dl", "im#sha", "vmax#dl", "vmax#sha", "vbmax#dl", "vbmax#sha", "x#dl"];
        let edge: [(&str, &[&str], &[usize]); 12] = [
            ("Child", &[], &[]),
            ("Dropped", &[], &[]),
            ("HeapNc", &[], &[]),
            ("Uniq", &[], &[]),
            ("KeyLast", &["k", "a", "b", "c"], &[]),
            ("Lob", &lob, &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]),
            ("Overflow", &["id", "a#len", "b#len", "c#len"], &[]),
            ("Utf8", &["id", "s", "s#hex", "c", "c#hex"], &[]),
            ("Cp1250", &["id", "s"], &[0, 1]),
            // what is not imported: the non-persisted computed, sparse, sql_variant and hierarchyid columns
            ("Computed", &["id", "a", "c", "d"], &[0, 1, 3, 4]),
            ("Sparse", &["id", "n"], &[0, 3]),
            ("Variant", &["id", "after_v"], &[0, 4]),
        ];
        for (name, cols, tcols) in edge {
            check(v, &t, &format!("dbo.{name}"), &d.join(format!("edge/truth_dbo_{name}.tsv")), cols, tcols, f);
        }
        for skipped in ["RowComp", "PageComp"] {
            if t.iter().any(|(t, _)| t.name == skipped) {
                f.push(format!("{v}: compressed table {skipped} must not be imported"));
            }
        }
        match t.iter().find(|(t, _)| t.name == "Part") {
            Some((_, rows)) if rows.len() == 300 => {}
            other => f.push(format!("{v}: partitioned table Part: {:?} rows, expected 300", other.map(|p| p.1.len()))),
        }

        let refused = [
            ("variants/diff.bak", "differential"),
            ("variants/filegroup.bak", "filegroup"),
            ("variants/logdb_log.bak", "log backup"),
            ("variants/stripe_a.bak", "striped"),
            ("opentx/opentx.bak", "replaying"),
        ];
        for (bak, why) in refused {
            let e = MsBackup::open(&d.join(bak)).unwrap().unwrap().reader(1, false).err().map(|e| e.to_string());
            if !e.as_deref().is_some_and(|e| e.contains(why)) {
                f.push(format!("{v}/{bak}: expected a refusal mentioning '{why}', got {e:?}"));
            }
        }
        // read as it is, the fuzzy backup still holds the 5 rows of the open transaction
        let t = load(&d.join("opentx/opentx.bak"), 1, true, f);
        if t[0].1.len() != 8 {
            f.push(format!("{v}/opentx with CONTINUE_AFTER_ERROR: {} rows, expected 8", t[0].1.len()));
        }
    }
    for year in [2012, 2014, 2016, 2017, 2019, 2022] {
        let t = load(&root.join(format!("ext/AdventureWorksLT{year}.bak")), 1, false, f);
        let count = |name: &str| t.iter().find(|(t, _)| t.schema == "SalesLT" && t.name == name).map(|p| p.1.len());
        if (t.len(), count("Customer"), count("Product"), count("SalesOrderDetail")) != (12, Some(847), Some(295), Some(542)) {
            f.push(format!("AdventureWorksLT{year}: {} tables, Customer {:?}", t.len(), count("Customer")));
        }
    }
    let e = MsBackup::open(&root.join("ext/WideWorldImporters-Full.bak")).err().map(|e| e.to_string());
    if !e.as_deref().is_some_and(|e| e.contains("compression")) {
        fails.push(format!("compressed backup: expected a refusal, got {e:?}"));
    }
    let info = cassql_backup::inspect_backup(&root.join("v19/multi.bak")).unwrap();
    if (info.backup_set_count, info.source_format) != (2, Some(cassql_backup::BackupSourceFormat::MicrosoftSqlServerMtf)) {
        fails.push(format!("inspect_backup: {info:?}"));
    }
    assert!(fails.is_empty(), "{} difference(s):\n{}", fails.len(), fails.join("\n"));
}
