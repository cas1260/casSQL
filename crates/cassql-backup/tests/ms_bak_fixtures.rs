//! Reads real Microsoft SQL Server backups (2016, 2019, 2022 and 2025) and compares every value with
//! what the server that wrote them exported (`truth_*.tsv`, `colunas.tsv`; format in its `LEIA.md`).
//! The rule: what is accepted must be equal to the truth, what is refused must say why.
//! Ignored by default, it needs the fixture folder:
//! `CASSQL_BAK_FIXTURES=<dir> cargo test -p cassql-backup --test ms_bak_fixtures -- --ignored`

use cassql_backup::mdf_reader::{MdfColumn, MdfReader};
use cassql_backup::msbak::MsBackup;
use cassql_types::{datetime, SqlValue};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const VERSIONS: [&str; 4] = ["v16", "v19", "v22", "v25"];
const MODES: [&str; 2] = ["sem_compressao", "comprimido"];
const ROWCOMP: &str = "(ROW/PAGE data compression)";

/// These tests only run when asked for by name or with `--ignored`: without the folder they must fail.
fn root() -> PathBuf {
    std::env::var_os("CASSQL_BAK_FIXTURES").expect("CASSQL_BAK_FIXTURES must point to the fixture folder").into()
}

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
        SqlValue::DateTime(t) => datetime::format_datetime(*t, Some(if matches!(c.xtype, 58 | 61) { 3 } else { 7 })),
        SqlValue::DateTimeOffset(t, o) => datetime::format_datetimeoffset(*t, *o, Some(7)),
        SqlValue::Guid(g) => uuid::Uuid::from_bytes(*g).to_string().to_uppercase(),
        other => other.to_string_repr(),
    }
}

/// Code page 1252, the one of every single-byte column exported by hash (but the UTF-8 ones).
fn cp1252(c: char) -> u8 {
    const HIGH: &str = "€\u{81}‚ƒ„…†‡ˆ‰Š‹Œ\u{8d}Ž\u{8f}\u{90}‘’“”•–—˜™š›œ\u{9d}žŸ";
    HIGH.chars().position(|h| h == c).map_or_else(|| u8::try_from(c).unwrap_or_else(|_| panic!("{c:?} is not in 1252")), |i| 0x80 + i as u8)
}

/// Bytes SQL Server stores for the value (`DATALENGTH`, `HASHBYTES`).
fn raw(c: &MdfColumn, v: &SqlValue) -> Vec<u8> {
    match v {
        SqlValue::Bytes(b) => b.clone(),
        SqlValue::String(s) if matches!(c.xtype, 99 | 231 | 239 | 241) => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        SqlValue::String(s) if c.code_page == 65001 => s.as_bytes().to_vec(),
        SqlValue::String(s) => s.chars().map(cp1252).collect(),
        other => panic!("no raw form for {other:?}"),
    }
}

/// Raw bytes of a `vector`: 8-byte header (dimensions at +2), then float32, as the server prints them.
fn vector(b: &[u8]) -> String {
    let n = u16::from_le_bytes([b[2], b[3]]) as usize;
    assert_eq!(b.len(), 8 + n * 4, "vector header");
    let items = b[8..].as_chunks::<4>().0.iter().map(|x| {
        let s = format!("{:.7e}", f32::from_le_bytes(*x));
        let (m, e) = s.split_once('e').unwrap();
        let e: i32 = e.parse().unwrap();
        format!("{m}e{}{:03}", if e < 0 { '-' } else { '+' }, e.abs())
    });
    format!("[{}]", items.collect::<Vec<_>>().join(","))
}

/// `col` = the value; `col#dl` = `DATALENGTH`; `col#sha` = SHA-256; `col#txt` = text of a sql_variant.
fn field(c: &MdfColumn, v: &SqlValue, how: &str) -> String {
    match (how, v) {
        ("" | "txt", _) => text(c, v),
        (_, SqlValue::Null) => "\\N".into(),
        ("vector", SqlValue::Bytes(b)) => vector(b),
        ("dl", _) => raw(c, v).len().to_string(),
        ("sha", _) => hex(&Sha256::digest(raw(c, v))),
        _ => panic!("{how} of {v:?}"),
    }
}

/// Truth value in the same form: the exporter gives datetime inside a sql_variant 3 decimals and the
/// decoded value no longer tells which type it was.
fn wanted(fields: &[&str], i: usize, how: &str) -> String {
    let short = how == "txt" && fields[i - 1].split('(').next().is_some_and(|t| matches!(t, "datetime" | "smalldatetime"));
    format!("{}{}", fields[i], if short { "0000" } else { "" })
}

/// One table of the truth and what was read of it.
struct Table {
    label: String,
    file: PathBuf,
    rows: usize,
    /// (index in the truth, index in the reader, form)
    columns: Vec<(usize, usize, &'static str)>,
    index: usize,
    got: Vec<String>,
}

/// Compares everything `r` reads with the truth in `dir`. A table or column may only be missing, or
/// come in another form, when a note names it. Returns the labels of the tables that were left out.
fn compare(tag: &str, mut r: MdfReader, dir: &Path, fails: &mut Vec<String>) -> Vec<String> {
    let infos = r.tables().to_vec();
    let notes = r.notes().to_vec();
    let said = |name: &str, part: &str| notes.iter().any(|n| n.contains(name) && n.contains(part));
    let list = std::fs::read_to_string(dir.join("colunas.tsv")).unwrap_or_else(|e| panic!("{tag}: {}: {e}", dir.display()));
    let (mut tables, mut left_out) = (Vec::new(), Vec::new());
    for line in list.split("\r\n").skip(1).filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let label = format!("{}.{}", f[0], f[1]);
        let Some(index) = infos.iter().position(|t| t.schema == f[0] && t.name == f[1]) else {
            if !said(&format!("table {label} "), "not imported (") {
                fails.push(format!("{tag} {label}: not read, and no note says so"));
            }
            left_out.push(label);
            continue;
        };
        let mut columns = Vec::new();
        for (i, c) in f[4..].iter().enumerate() {
            let (name, how) = c.rsplit_once('#').unwrap_or((c, ""));
            let full = format!("column {label}.{name} ");
            match infos[index].columns.iter().position(|c| c.name == name) {
                // the declared type of a sql_variant is not kept, with a note
                Some(_) if how == "tipo" && said(&full, "sql_variant") => {}
                // a computed column has no stored value unless it is PERSISTED: the engine evaluates it
                Some(p) if infos[index].columns[p].computed.is_some() && infos[index].columns[p].offset == 0 => {}
                // DATALENGTH of xml is the one of the binary form of the server: the hash checks the text
                Some(p) if how == "dl" && infos[index].columns[p].xtype == 241 => {}
                Some(p) if said(&full, "vector values") => columns.push((i, p, "vector")),
                Some(p) => columns.push((i, p, ["", "txt", "dl", "sha"].into_iter().find(|h| *h == how).unwrap_or_else(|| panic!("{full}{how}")))),
                None if said(&full, "not imported (") => {}
                None => fails.push(format!("{tag} {label}.{name}: not read, and no note says so")),
            }
        }
        tables.push(Table { label, file: dir.join(f[2]), rows: f[3].parse().unwrap(), columns, index, got: Vec::new() });
    }
    for t in &infos {
        if !list.lines().any(|l| l.starts_with(&format!("{}\t{}\t", t.schema, t.name))) {
            fails.push(format!("{tag} {}.{}: read, but not in the truth", t.schema, t.name));
        }
    }
    let mut at = vec![None; infos.len()];
    tables.iter().enumerate().for_each(|(i, t)| at[t.index] = Some(i));
    // (table, column, first value of the row): half of a UTF-16 pair comes as U+FFFD, and its hash cannot match
    let mut halves = std::collections::HashSet::new();
    let report = r.scan_all(&mut |i, row| {
        if let Some(t) = at[i].map(|i| &mut tables[i]) {
            // xml kept in the server's binary form is reported as such, not compared
            let line = t.columns.iter().map(|(_, p, how)| match &row[*p] {
                SqlValue::Bytes(_) if infos[i].columns[*p].xtype == 241 => "(xml)".into(),
                SqlValue::String(s) if *how == "sha" && s.contains('\u{FFFD}') => {
                    let (_, key, form) = t.columns[0];
                    halves.insert((i, *p, field(&infos[i].columns[key], &row[key], form)));
                    "U+FFFD".into()
                }
                v => field(&infos[i].columns[*p], v, how),
            });
            t.got.push(line.collect::<Vec<_>>().join("\t"));
        }
        Ok(())
    });
    let report = match report {
        Ok(report) => report,
        Err(e) => {
            fails.push(format!("{tag}: {e}"));
            return left_out;
        }
    };
    if report.unsupported_values != 0 {
        fails.push(format!("{tag}: {} value(s) not decoded: {:?}", report.unsupported_values, report.notes));
    }
    for t in &mut tables {
        for (_, p, _) in halves.iter().filter(|h| h.0 == t.index) {
            let column = format!("column {}.{}: ", t.label, infos[t.index].columns[*p].name);
            if !report.notes.iter().any(|n| n.starts_with(&column) && n.contains("unpaired UTF-16 surrogate")) {
                fails.push(format!("{tag} {column}U+FFFD and no note says so"));
            }
        }
        let binary: Vec<usize> = t.columns.iter().filter(|(_, p, _)| {
            infos[t.index].columns[*p].xtype == 241 && report.notes.iter().any(|n| n.starts_with(&format!("column {}.{}: ", t.label, infos[t.index].columns[*p].name)) && n.contains("raw bytes"))
        }).map(|c| c.0).collect();
        // a schema and count only truth (WideWorldImporters) has `\N` in place of the file name
        if t.file.ends_with("\\N") {
            if t.got.len() != t.rows {
                fails.push(format!("{tag} {}: {} rows read, {} in truth", t.label, t.got.len(), t.rows));
            }
            continue;
        }
        let file = std::fs::read_to_string(&t.file).unwrap_or_else(|e| panic!("{}: {e}", t.file.display()));
        let mut want: Vec<String> = file.split("\r\n").filter(|l| !l.is_empty()).map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let line = t.columns.iter().map(|(i, p, how)| match infos[t.index].columns[*p].xtype {
                _ if binary.contains(i) && f[*i] != "\\N" => "(xml)".into(),
                _ if *how == "sha" && halves.contains(&(t.index, *p, f[t.columns[0].0].to_string())) => "U+FFFD".into(),
                // `CONVERT(varchar, float, 3)` rounds a tie in the 17th digit either way: compare the number
                59 | 62 if f[*i] != "\\N" => sci(f[*i].parse().unwrap()),
                _ => wanted(&f, *i, how),
            });
            line.collect::<Vec<_>>().join("\t")
        }).collect();
        assert_eq!(want.len(), t.rows, "{}: damaged truth file", t.file.display());
        t.got.sort_unstable();
        want.sort_unstable();
        if t.got != want {
            let i = t.got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(t.got.len().min(want.len()));
            let cut = |s: Option<&String>| s.map(|s| s.chars().take(300).collect::<String>());
            fails.push(format!(
                "{tag} {}: {} rows read, {} in truth; first difference:\n   got  {:?}\n   want {:?}",
                t.label,
                t.got.len(),
                want.len(),
                cut(t.got.get(i)),
                cut(want.get(i))
            ));
        }
        (t.got, want) = (Vec::new(), Vec::new());
        drop(want);
    }
    left_out
}

/// Set `set` of `bak`, or the reason it was refused.
fn read(bak: &Path, set: usize, allow_fuzzy: bool) -> Result<MdfReader, String> {
    let ms = MsBackup::open(bak).map_err(|e| e.to_string())?.unwrap_or_else(|| panic!("{}: not a Microsoft backup", bak.display()));
    ms.reader(set, allow_fuzzy).map(|r| r.0).map_err(|e| e.to_string())
}

/// Must be accepted and equal; returns the tables left out.
fn equal(bak: &Path, set: usize, dir: &Path, fails: &mut Vec<String>) -> Vec<String> {
    let tag = format!("{} FILE={set}", bak.display());
    match read(bak, set, false) {
        Ok(r) => compare(&tag, r, dir, fails),
        Err(e) => {
            fails.push(format!("{tag}: refused: {e}"));
            Vec::new()
        }
    }
}

/// Must be refused with a message that has one of `reasons`.
fn refused(bak: &Path, reasons: &[&str], fails: &mut Vec<String>) {
    match read(bak, 1, false) {
        Ok(_) => fails.push(format!("{}: accepted, expected a refusal mentioning {reasons:?}", bak.display())),
        Err(e) if !reasons.iter().any(|r| e.contains(r)) => fails.push(format!("{}: expected {reasons:?} in: {e}", bak.display())),
        Err(_) => {}
    }
}

#[track_caller]
fn finish(fails: Vec<String>) {
    assert!(fails.is_empty(), "{} difference(s):\n{}", fails.len(), fails.join("\n"));
}

/// `HEADERONLY`, `FILELISTONLY` and `LABELONLY` next to `bak`, field by field.
fn metadata(bak: &Path, dir: &Path, fails: &mut Vec<String>) {
    let tsv = |name: &str| {
        let file = std::fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("{}/{name}: {e}", dir.display()));
        let rows: Vec<Vec<String>> = file.split("\r\n").filter(|l| !l.is_empty()).map(|l| l.split('\t').map(String::from).collect()).collect();
        let head = rows[0].clone();
        rows[1..].iter().map(|r| head.iter().cloned().zip(r.iter().cloned()).collect::<std::collections::HashMap<_, _>>()).collect::<Vec<_>>()
    };
    let mut same = |what: &str, got: String, want: &str| {
        if !got.eq_ignore_ascii_case(want) {
            fails.push(format!("{} {what}: got {got}, the server says {want}", bak.display()));
        }
    };
    let bit = |b: bool| (b as u8).to_string();
    let heads = cassql_backup::restore_headeronly(bak).unwrap();
    let want = tsv("HEADERONLY.tsv");
    same("backup sets", heads.len().to_string(), &want.len().to_string());
    for (h, w) in heads.iter().zip(&want) {
        for (column, got) in [
            ("BackupType", h.backup_type.to_string()),
            ("Compressed", bit(h.is_compressed)),
            ("Position", h.position.to_string()),
            ("UserName", h.user_name.clone()),
            ("ServerName", h.server_name.clone()),
            ("DatabaseName", h.database_name.clone()),
            ("DatabaseVersion", h.database_version.to_string()),
            ("BackupSize", h.backup_size_bytes.to_string()),
            ("CompressedBackupSize", h.compressed_backup_size_bytes.to_string()),
            ("FirstLSN", h.first_lsn.to_string()),
            ("LastLSN", h.last_lsn.to_string()),
            ("CheckpointLSN", h.checkpoint_lsn.to_string()),
            ("DatabaseBackupLSN", h.database_backup_lsn.to_string()),
            ("CompatibilityLevel", h.compatibility_level.to_string()),
            ("SoftwareVersionMajor", h.software_version_major.to_string()),
            ("HasBackupChecksums", bit(h.has_checksum)),
            ("IsCopyOnly", bit(h.is_copy_only)),
            ("BackupSetGUID", h.backup_set_guid.clone()),
        ] {
            same(&format!("HEADERONLY {column}"), got, &w[column]);
        }
        let files = cassql_backup::restore_filelistonly(bak, h.position).unwrap();
        let name = if want.len() > 1 { format!("FILELISTONLY_set{}.tsv", h.position) } else { "FILELISTONLY.tsv".into() };
        let want = tsv(&name);
        same("files", files.len().to_string(), &want.len().to_string());
        for w in want {
            let Some(f) = files.iter().find(|f| f.file_id.to_string() == w["FileId"]) else {
                same("FILELISTONLY FileId", "missing".into(), &w["FileId"]);
                continue;
            };
            for (column, got) in [
                ("LogicalName", f.logical_name.clone()),
                ("PhysicalName", f.physical_name.clone()),
                ("Type", f.file_type.clone()),
                ("FileGroupName", f.file_group_name.clone().unwrap_or_else(|| "\\N".into())),
                ("Size", f.size_bytes.to_string()),
                ("FileGroupId", f.file_group_id.to_string()),
                ("IsReadOnly", bit(f.is_read_only)),
                ("IsPresent", bit(f.is_present)),
            ] {
                same(&format!("FILELISTONLY {} {column}", w["FileId"]), got, &w[column]);
            }
        }
    }
    let (l, w) = (cassql_backup::restore_labelonly(bak).unwrap(), &tsv("LABELONLY.tsv")[0]);
    for (column, got) in [
        ("MediaSetId", l.media_set_id),
        ("FamilyCount", l.family_count.to_string()),
        ("FamilySequenceNumber", l.family_sequence_number.to_string()),
        ("SoftwareName", l.software_name),
        ("SoftwareVendorId", l.software_vendor_id.to_string()),
        ("IsCompressed", bit(l.is_compressed)),
    ] {
        same(&format!("LABELONLY {column}"), got, &w[column]);
    }
}

/// The pair of `name` in every version: both backups must give the truth, which is common to them.
/// `left_out` receives (backup, table).
fn pairs(name: &str, fails: &mut Vec<String>) -> Vec<(String, String)> {
    let mut left_out = Vec::new();
    for v in VERSIONS {
        let d = root().join(v).join("completo").join(name);
        for mode in MODES {
            let bak = d.join(format!("{name}_{mode}.bak"));
            left_out.extend(equal(&bak, 1, &d.join("gabarito"), fails).into_iter().map(|t| (format!("{v}/{mode}"), t)));
            metadata(&bak, &d.join(mode), fails);
        }
    }
    left_out
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn esquema_reads_back_the_values_the_server_exported() {
    let mut fails = Vec::new();
    for (bak, table) in pairs("Esquema", &mut fails) {
        if table != "dbo.ColunarC" {
            fails.push(format!("{bak}: {table} left out"));
        }
    }
    finish(fails);
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn tipos_reads_back_the_values_the_server_exported() {
    let mut fails = Vec::new();
    let left_out = pairs("Tipos", &mut fails);
    if !left_out.is_empty() {
        fails.push(format!("left out: {left_out:?}"));
    }
    finish(fails);
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn modulos_reads_back_the_values_the_server_exported() {
    let mut fails = Vec::new();
    let left_out = pairs("Modulos", &mut fails);
    if !left_out.is_empty() {
        fails.push(format!("left out: {left_out:?}"));
    }
    finish(fails);
}

/// About 545 MB, 3.5 million rows.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn grande_reads_back_the_values_the_server_exported() {
    let mut fails = Vec::new();
    let left_out = pairs("Grande", &mut fails);
    if !left_out.is_empty() {
        fails.push(format!("left out: {left_out:?}"));
    }
    finish(fails);
}

/// Whatever is read of the database with ROW and PAGE tables is right, and what is not read is named.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn compactado_is_equal_or_names_the_tables_left_out() {
    let mut fails = Vec::new();
    pairs("Compactado", &mut fails);
    finish(fails);
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn compactado_row_and_page_tables_are_read() {
    let mut fails = Vec::new();
    let left_out = pairs("Compactado", &mut fails);
    if !left_out.is_empty() {
        fails.push(format!("left out: {left_out:?}"));
    }
    finish(fails);
}

/// Every backup taken while the database was being written, or the ones whose path has `CASSQL_BAK_CASE`.
fn in_use(mut f: impl FnMut(&str, &Path, &Path)) -> usize {
    let only = std::env::var("CASSQL_BAK_CASE").unwrap_or_default();
    let mut n = 0;
    for v in VERSIONS {
        let d = root().join(v).join("completo/EmUso");
        let mut cases: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap()).filter(|e| e.path().is_dir()).map(|e| e.file_name().into_string().unwrap()).collect();
        cases.sort();
        assert_eq!(cases.len(), 46, "{}", d.display());
        for case in cases {
            for mode in MODES {
                let tag = format!("{v}/{case}/{mode}");
                if tag.contains(&only) {
                    f(&tag, &d.join(&case).join(format!("EmUso_{case}_{mode}.bak")), &d.join(&case).join(mode));
                    n += 1;
                }
            }
        }
    }
    n
}

/// The state right for these backups is only known after the log inside them is applied: accepting one
/// and giving other rows than the server's own restore is the worst outcome.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn backup_taken_in_use_is_equal_or_refused_with_the_reason() {
    let (mut fails, mut accepted) = (Vec::new(), 0);
    let total = in_use(|tag, bak, truth| match read(bak, 1, false) {
        Ok(r) => {
            accepted += 1;
            compare(tag, r, truth, &mut fails);
        }
        Err(e) if !e.contains("log of the SQL Server backup cannot be recovered") || !(e.contains("LSN") || e.contains("0x")) => {
            fails.push(format!("{tag}: the refusal does not say what stopped it: {e}"));
        }
        Err(_) => {}
    });
    println!("{total} backups: {accepted} accepted, {} refused", total - accepted);
    finish(fails);
}

/// What makes the refusal above necessary: read without the log, the pages give other rows.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn without_the_log_a_backup_taken_in_use_has_other_rows() {
    for v in VERSIONS {
        for case in ["insert_confirmado", "truncate"] {
            for mode in MODES {
                let d = root().join(v).join("completo/EmUso").join(case);
                let mut fails = Vec::new();
                let r = read(&d.join(format!("EmUso_{case}_{mode}.bak")), 1, true).unwrap();
                // CONTINUE_AFTER_ERROR only skips the log while it cannot be applied
                compare("fuzzy", r, &d.join(mode), &mut fails);
                let refused = read(&d.join(format!("EmUso_{case}_{mode}.bak")), 1, false).is_err();
                assert_eq!(refused, !fails.is_empty(), "{v}/{case}/{mode}: refused {refused}, differences {fails:?}");
            }
        }
    }
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn the_log_of_a_backup_taken_in_use_is_applied() {
    let mut fails = Vec::new();
    in_use(|_, bak, truth| {
        equal(bak, 1, truth, &mut fails);
    });
    finish(fails);
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn backup_taken_in_use_with_row_and_page_tables_is_complete() {
    let mut fails = Vec::new();
    in_use(|tag, bak, truth| {
        let left_out = equal(bak, 1, truth, &mut fails);
        if !left_out.is_empty() {
            fails.push(format!("{tag}: left out {left_out:?}"));
        }
    });
    finish(fails);
}

fn variant(v: &str, name: &str) -> PathBuf {
    root().join(v).join("completo/Variantes").join(name)
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn block_and_transfer_sizes_missing_checksums_and_two_sets_are_read() {
    let mut fails = Vec::new();
    let f = &mut fails;
    for v in VERSIONS {
        for name in ["blocksize_4096", "blocksize_65536", "maxtransfer_65536", "maxtransfer_1048576", "maxtransfer_4194304", "sem_checksum_sem_compressao", "sem_checksum_comprimido"] {
            let d = variant(v, name);
            let bak = d.join(format!("{name}.bak"));
            equal(&bak, 1, &d.join("gabarito"), f);
            metadata(&bak, &d, f);
            let ms = MsBackup::open(&bak).unwrap().unwrap();
            ms.verify(1, false).unwrap_or_else(|e| panic!("{v}/{name}: {e}"));
            if ms.verify(1, true).is_ok() == name.starts_with("sem_checksum") {
                f.push(format!("{v}/{name}: VERIFYONLY WITH CHECKSUM must follow HasBackupChecksums"));
            }
        }
        for mode in MODES {
            let d = variant(v, &format!("dois_sets_{mode}"));
            let bak = d.join(format!("dois_sets_{mode}.bak"));
            equal(&bak, 1, &d.join("gabarito_set1"), f);
            equal(&bak, 2, &d.join("gabarito_set2"), f);
            metadata(&bak, &d, f);
            if !read(&bak, 3, false).err().is_some_and(|e| e.contains("only holds 2")) {
                f.push(format!("{}: FILE = 3 must be refused", bak.display()));
            }
        }
    }
    finish(fails);
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn encrypted_zstd_and_damaged_backups_are_refused_with_the_reason() {
    let mut fails = Vec::new();
    let f = &mut fails;
    for v in VERSIONS {
        for mode in MODES {
            for (name, reasons) in [
                ("criptografado", &["WITH ENCRYPTION"][..]),
                ("tde", &["TDE"]),
                ("truncado", &["truncated", "runs past the end of the file", "failed to fill"]),
            ] {
                let name = format!("{name}_{mode}");
                refused(&variant(v, &name).join(format!("{name}.bak")), reasons, f);
            }
            // without compression each page is checked when it is read, not when the file is opened
            let name = format!("corrompido_{mode}");
            let bak = variant(v, &name).join(format!("{name}.bak"));
            let e = read(&bak, 1, false).and_then(|mut r| r.scan_all(&mut |_, _| Ok(())).map(|_| ()).map_err(|e| e.to_string())).err();
            if !e.as_deref().is_some_and(|e| e.contains("checksum")) {
                f.push(format!("{}: expected a checksum error, got {e:?}", bak.display()));
            }
            let verified = MsBackup::open(&bak).and_then(|ms| ms.unwrap().verify(1, true));
            if verified.is_ok() {
                f.push(format!("{}: accepted by VERIFYONLY", bak.display()));
            }
        }
    }
    for level in ["LOW", "MEDIUM", "HIGH"] {
        let name = format!("zstd_{level}");
        refused(&variant("v25", &name).join(format!("{name}.bak")), &["ZSTD"], f);
    }
    finish(fails);
}

/// One file of a striped set, or a differential, is never taken for a whole database.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn part_of_a_backup_is_refused_with_the_reason() {
    let mut fails = Vec::new();
    for v in VERSIONS {
        for mode in MODES {
            for n in [2, 3] {
                for i in 1..=n {
                    let name = format!("conjunto{n}_{mode}");
                    refused(&variant(v, &name).join(format!("{name}.{i}.bak")), &[&format!("striped over {n} files")], &mut fails);
                }
            }
            let name = format!("diferencial_Esquema_{mode}");
            refused(&variant(v, &name).join(format!("{name}.dif.bak")), &["differential"], &mut fails);
            let base = variant(v, &name).join(format!("{name}.base.bak"));
            match read(&base, 1, false) {
                Ok(r) => drop(compare(&base.display().to_string(), r, &variant(v, &name).join("gabarito_base"), &mut fails)),
                Err(e) => fails.push(format!("{}: {e}", base.display())),
            }
        }
    }
    finish(fails);
}

/// The database was stopped, but its log happens to go from one virtual log file to the next.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn log_that_crosses_virtual_log_files_is_read() {
    let mut fails = Vec::new();
    let d = variant("v19", "diferencial_Esquema_sem_compressao");
    equal(&d.join("diferencial_Esquema_sem_compressao.base.bak"), 1, &d.join("gabarito_base"), &mut fails);
    finish(fails);
}

/// The primary data file of an uncompressed backup, its pages put in place; deleted on drop.
struct DataFile(PathBuf);

impl DataFile {
    fn from_backup(bak: &Path) -> Self {
        let bak = std::fs::read(bak).unwrap();
        let mut mdf = Vec::new();
        // `MQDA` stream: length at +8, data at +22, which is 2 zero bytes and then whole pages
        for at in (0..bak.len() - 24).filter(|&i| bak[i..].starts_with(b"MQDA")) {
            let len = u64::from_le_bytes(bak[at + 8..at + 16].try_into().unwrap()) as usize;
            let Some(data) = bak.get(at + 22..(at + 22).saturating_add(len)).filter(|d| d.len() > 2 && (d.len() - 2).is_multiple_of(8192) && d[..2] == [0, 0]) else { continue };
            for page in data[2..].as_chunks::<8192>().0 {
                let id = u32::from_le_bytes(page[32..36].try_into().unwrap()) as usize * 8192;
                if page[36..38] == [1, 0] {
                    mdf.resize(mdf.len().max(id + 8192), 0);
                    mdf[id..id + 8192].copy_from_slice(page);
                }
            }
        }
        let path = std::env::temp_dir().join(format!("cassql_ms_attach_{}.mdf", uuid::Uuid::new_v4()));
        std::fs::write(&path, &mdf).unwrap();
        Self(path)
    }
}

impl Drop for DataFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `FOR ATTACH` reads the same pages from the data file of a stopped database.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn data_file_given_to_attach_reads_the_same_values() {
    let mut fails = Vec::new();
    for v in VERSIONS {
        for name in ["Esquema", "Tipos"] {
            let d = root().join(v).join("completo").join(name);
            let mdf = DataFile::from_backup(&d.join(format!("{name}_sem_compressao.bak")));
            match MdfReader::open_path(&mdf.0) {
                Ok(r) => drop(compare(&format!("{v}/{name}.mdf"), r, &d.join("gabarito"), &mut fails)),
                Err(e) => fails.push(format!("{v}/{name}.mdf: {e}")),
            }
            let files: Vec<i16> = MdfReader::probe(&mdf.0).unwrap().files.iter().map(|f| f.file_id).collect();
            if files != [1, 2] {
                fails.push(format!("{v}/{name}.mdf: DBCC CHECKPRIMARYFILE files {files:?}"));
            }
        }
    }
    finish(fails);
}

#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn attach_refuses_the_same_file_twice_and_a_file_that_is_not_data() {
    let mdf = DataFile::from_backup(&root().join("v19/Esquema_sem_compressao.bak"));
    let path = mdf.0.display().to_string();
    let open = |files: &[String]| MdfReader::open(files).map(|r| r.db_name().to_string()).map_err(|e| e.to_string());
    // pages of a backup, never shut down: only the checks made before that one are of interest here
    let alone = open(std::slice::from_ref(&path));
    assert!(alone.as_ref().is_err_and(|e| e.contains("1813")), "{alone:?}");
    let twice = open(&[path.clone(), path]);
    assert!(twice.as_ref().is_err_and(|e| e.contains("more than once")), "{twice:?}");
    let other = open(&[root().join("LEIA.md").display().to_string()]);
    assert!(other.as_ref().is_err_and(|e| e.contains("not a SQL Server data file")), "{other:?}");
}

/// The sample databases Microsoft publishes. The truth came from the 2025 server.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn microsoft_sample_databases_are_equal_or_refused_with_the_reason() {
    let mut fails = Vec::new();
    for (name, stopped) in [
        ("AdventureWorks2016", true), ("AdventureWorks2019", true), ("AdventureWorks2022", true), ("AdventureWorks2025", true),
        ("AdventureWorks2016_EXT", false), ("WideWorldImporters-Full", false),
    ] {
        let bak = root().join(format!("ext/{name}.bak"));
        let truth = root().join(format!("v25/completo/ext/{name}/gabarito"));
        if stopped {
            equal(&bak, 1, &truth, &mut fails);
            continue;
        }
        match read(&bak, 1, false) {
            Ok(r) => drop(compare(name, r, &truth, &mut fails)),
            Err(e) if e.contains("log of the SQL Server backup cannot be recovered") => {}
            Err(e) => fails.push(format!("{name}: {e}")),
        }
    }
    finish(fails);
}

/// The only reason a table of `Compactado` is left out today is its compression.
#[test]
#[ignore = "precisa de CASSQL_BAK_FIXTURES"]
fn compressed_tables_are_named_in_the_notes() {
    let d = root().join("v25/completo/Compactado");
    let r = read(&d.join("Compactado_comprimido.bak"), 1, false).unwrap();
    for table in ["Tudo_ROW_Heap", "Tudo_PAGE_Clustered", "Dicionario", "Scsu"] {
        let read = r.tables().iter().any(|t| t.name == table);
        let named = r.notes().iter().any(|n| n == &format!("table dbo.{table} not imported {ROWCOMP}"));
        assert!(read != named, "{table}: read {read}, named {named}");
    }
}
