//! Schema objects of a real SQL Server database, read from its on-disk catalog: indexes, keys,
//! checks, defaults, sequences, alias types and the text of every definition.
//!
//! Record layouts come from `sys.system_internals_partition_columns` of SQL Server 2019 and 2025
//! (identical in both) and the meaning of each status bit from the definition of the matching
//! `sys.*` view. Offsets below are into the fixed part, which starts after the 4-byte record header.

use crate::codepage;
use crate::mdf_reader::{decimal_or_int, u16le, u32le, utf16, MdfTableInfo, Pages, RawRecord};
use crate::mdf_types;
use cassql_types::SqlValue;
use std::collections::HashMap;

pub(crate) const OBJ_SYSSCALARTYPES: u32 = 50;
pub(crate) const OBJ_SYSIDXSTATS: u32 = 54;
pub(crate) const OBJ_SYSISCOLS: u32 = 55;
pub(crate) const OBJ_SYSOBJVALUES: u32 = 60;
pub(crate) const OBJ_SYSSINGLEOBJREFS: u32 = 74;

/// `sysobjvalues.valclass`: text of a module, CHECK or DEFAULT; of a computed column; of an index filter.
const DEF_OBJECT: u8 = 1;
const DEF_COMPUTED: u8 = 2;
const VAL_SYNONYM: u8 = 4;
const VAL_SEQUENCE: u8 = 63;
const DEF_FILTER: u8 = 66;
const VAL_TRIGGER_EVENT: u8 = 70;
const VAL_PERIOD: u8 = 113;
const VAL_MASK: u8 = 120;

/// One row of `sysschobjs`: any object of the database, system objects left out.
#[derive(Debug, Clone)]
pub struct MsObject {
    pub object_id: u32,
    pub schema: String,
    pub name: String,
    /// `sys.objects.type`, two characters (`"U "`, `"PK"`, `"V "`...).
    pub kind: String,
    /// Table of a constraint or trigger; 0 for a schema-level object.
    pub parent_id: u32,
    /// Column of a DEFAULT or of a column-level CHECK; 0 when it has none.
    pub column_id: u32,
    pub status: u32,
}

impl MsObject {
    pub fn is_system_named(&self) -> bool {
        self.status & 0x4 != 0
    }

    fn is_disabled(&self) -> bool {
        self.status & 0x100 != 0
    }

    fn not_for_replication(&self) -> bool {
        self.status & 0x200 != 0
    }

    fn is_not_trusted(&self) -> bool {
        self.status & 0x400 != 0
    }

    /// Module created `WITH ENCRYPTION`: its stored text is ciphertext.
    pub fn is_encrypted(&self) -> bool {
        self.status & 0x10000 != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsIndex {
    pub table_id: u32,
    pub index_id: u32,
    pub name: String,
    pub is_clustered: bool,
    pub is_unique: bool,
    pub is_primary_key: bool,
    pub is_unique_constraint: bool,
    pub is_disabled: bool,
    pub is_system_named: bool,
    /// Key columns in key order; `true` = DESC.
    pub keys: Vec<(String, bool)>,
    pub include: Vec<String>,
    pub filter: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsForeignKey {
    pub table_id: u32,
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    /// 0 = NO ACTION, 1 = CASCADE, 2 = SET NULL, 3 = SET DEFAULT.
    pub on_delete: u8,
    pub on_update: u8,
    pub is_disabled: bool,
    pub is_not_trusted: bool,
    pub is_system_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsCheck {
    pub table_id: u32,
    pub name: String,
    pub definition: String,
    pub is_disabled: bool,
    pub is_not_trusted: bool,
    pub is_system_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsDefault {
    pub table_id: u32,
    pub name: String,
    pub column: String,
    pub definition: String,
    pub is_system_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsSequence {
    pub schema: String,
    pub name: String,
    pub data_type: String,
    pub start: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    /// Last value handed out, or the next one when `used` is false.
    pub current: i64,
    pub used: bool,
    pub is_cycling: bool,
}

/// `CREATE TYPE name FROM base`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsAlias {
    pub schema: String,
    pub name: String,
    pub base_type: String,
    pub not_null: bool,
}

/// View, procedure, function, trigger or synonym.
#[derive(Debug, Clone)]
pub struct MsModule {
    /// Empty for a trigger of the database.
    pub schema: String,
    pub name: String,
    /// `sys.objects.type`, see [`MsObject::kind`].
    pub kind: String,
    /// Schema and name of the table or view of a trigger.
    pub parent: Option<(String, String)>,
    /// Whole `CREATE`, exactly as stored, or the target of a synonym; `Err` = why there is none to use.
    pub text: Result<String, &'static str>,
    pub ansi_nulls: bool,
    pub quoted_identifier: bool,
    /// Only for triggers, like the two below.
    pub is_disabled: bool,
    pub not_for_replication: bool,
    /// `sp_settriggerorder`: 0 = first, 1 = none, 2 = last.
    pub order: u8,
}

#[derive(Debug, Clone, Default)]
pub struct MsSchema {
    pub schemas: Vec<String>,
    pub objects: Vec<MsObject>,
    pub indexes: Vec<MsIndex>,
    pub foreign_keys: Vec<MsForeignKey>,
    pub checks: Vec<MsCheck>,
    pub defaults: Vec<MsDefault>,
    pub sequences: Vec<MsSequence>,
    pub aliases: Vec<MsAlias>,
    pub modules: Vec<MsModule>,
    values: ObjValues,
}

impl MsSchema {
    /// Text of a module, CHECK or DEFAULT as `OBJECT_DEFINITION` returns it; `None` when the
    /// object has no text or is encrypted (see [`MsObject::is_encrypted`]).
    pub fn definition(&self, object: &MsObject) -> Option<&str> {
        if object.is_encrypted() {
            return None;
        }
        // a procedure is stored under its number (`;1`), everything else under 0
        [0, 1].iter().find_map(|sub| self.values.text(DEF_OBJECT, object.object_id, *sub))
    }
}

/// The rows of `sysobjvalues` this reader needs.
#[derive(Debug, Clone, Default)]
pub(crate) struct ObjValues {
    texts: HashMap<(u8, u32, u32), String>,
    /// Sequence state, still encoded.
    sequences: HashMap<u32, Vec<u8>>,
    masked: Vec<(u32, u32)>,
    periods: Vec<u32>,
    synonyms: HashMap<u32, String>,
    /// Trigger -> 1 = first and 2 = last for some event.
    trigger_order: HashMap<u32, u8>,
}

impl ObjValues {
    pub(crate) fn read(pages: &mut Pages, records: Vec<RawRecord>, notes: &mut Vec<String>) -> Self {
        let mut me = Self::default();
        for r in records {
            if r.fixed.len() < 13 {
                continue;
            }
            let (class, id, sub) = (r.fixed[0], u32le(&r.fixed, 1), u32le(&r.fixed, 5));
            let value = r.var.first().map_or(&[][..], |v| &v.1);
            match class {
                DEF_OBJECT | DEF_COMPUTED | DEF_FILTER => {
                    let image = match r.var.get(1) {
                        Some((true, ptr)) => pages.lob_value(165, ptr),
                        Some((false, b)) => Some(b.clone()),
                        None => None,
                    };
                    match image.and_then(|b| definition_text(value, &b)) {
                        Some(text) => {
                            me.texts.insert((class, id, sub), text);
                        }
                        None => notes.push(format!("definition text of object id {id} (part {sub}) could not be read")),
                    }
                }
                // sql_variant varbinary: type, version, maximum length (u16), then the bytes
                VAL_SEQUENCE if value.len() > 4 => {
                    me.sequences.insert(id, value[4..].to_vec());
                }
                VAL_MASK => me.masked.push((id, sub)),
                VAL_PERIOD => me.periods.push(id),
                VAL_SYNONYM => {
                    if let Some(SqlValue::String(target)) = mdf_types::decode_variant(value) {
                        me.synonyms.insert(id, target);
                    }
                }
                VAL_TRIGGER_EVENT if value.starts_with(&[56, 1]) && value.len() >= 6 => {
                    *me.trigger_order.entry(id).or_default() |= value[2] & 3;
                }
                _ => {}
            }
        }
        me
    }

    fn text(&self, class: u8, id: u32, sub: u32) -> Option<&str> {
        self.texts.get(&(class, id, sub)).map(String::as_str)
    }

    pub(crate) fn computed(&self, table: u32, column: u32) -> Option<&str> {
        self.text(DEF_COMPUTED, table, column)
    }

    pub(crate) fn is_masked(&self, table: u32, column: u32) -> bool {
        self.masked.contains(&(table, column))
    }

    pub(crate) fn has_period(&self, table: u32) -> bool {
        self.periods.contains(&table)
    }
}

/// Text kept in `imageval`. `value` is a sql_variant int with the encoding: 0 = UTF-16, 2 = one byte
/// per character, used only while every character is at most U+00FF whatever the database collation.
fn definition_text(value: &[u8], image: &[u8]) -> Option<String> {
    match value.get(..6)? {
        [56, 1, 0, 0, 0, 0] => Some(utf16(image)),
        [56, 1, 2, 0, 0, 0] => Some(image.iter().map(|&b| b as char).collect()),
        _ => None,
    }
}

/// `CREATE TRIGGER ... ON DATABASE`: its parent (pclass 0) is the database.
fn database_trigger(r: &RawRecord) -> bool {
    matches!(&r.fixed[13..15], b"TR" | b"TA") && r.fixed[19] == 0
}

/// `sysschobjs` rows as objects; `schemas` maps schema ids to names.
pub(crate) fn objects(records: &[RawRecord], schemas: &HashMap<u32, String>) -> Vec<MsObject> {
    records
        .iter()
        // nsclass 0 = lives in a schema, pclass 1 = its parent is an object; schemas 3 and 4 are INFORMATION_SCHEMA and sys
        .filter(|r| r.fixed.len() >= 24 && !r.var.is_empty()
            && (r.fixed[8] == 0 && r.fixed[19] == 1 && !matches!(u32le(&r.fixed, 4), 3 | 4) || database_trigger(r)))
        .map(|r| MsObject {
            object_id: u32le(&r.fixed, 0),
            schema: if database_trigger(r) { String::new() } else { schemas.get(&u32le(&r.fixed, 4)).cloned().unwrap_or_else(|| "dbo".into()) },
            name: utf16(&r.var[0].1),
            kind: r.fixed[13..15].iter().map(|&b| b as char).collect(),
            parent_id: u32le(&r.fixed, 15),
            column_id: u32le(&r.fixed, 20),
            status: u32le(&r.fixed, 9),
        })
        .collect()
}

/// User types by `user_type_id`.
pub(crate) enum UserType {
    Alias(MsAlias),
    /// Table type or CLR type.
    Other,
}

/// `sysscalartypes` rows above the system ones: id, schid (+4), xtype (+8), length (+9),
/// precision (+11), scale (+12), collation id (+13), status (+17, 1 = NOT NULL), default (+37), rule (+41).
pub(crate) fn user_types(records: &[RawRecord], schemas: &HashMap<u32, String>, notes: &mut Vec<String>) -> HashMap<u32, UserType> {
    let mut out = HashMap::new();
    for r in records.iter().filter(|r| r.fixed.len() >= 45 && !r.var.is_empty() && u32le(&r.fixed, 0) > 256) {
        let schema = schemas.get(&u32le(&r.fixed, 4)).cloned().unwrap_or_else(|| "dbo".into());
        let (name, xtype, length) = (utf16(&r.var[0].1), r.fixed[8], u16le(&r.fixed, 9) as i16);
        let kind = match mdf_types::type_name(xtype, length, r.fixed[11], r.fixed[12]) {
            Some(base) => {
                if u32le(&r.fixed, 37) != 0 || u32le(&r.fixed, 41) != 0 {
                    notes.push(format!("type {schema}.{name} imported without the default or rule bound to it (sp_bindefault, sp_bindrule)"));
                }
                let code_page = if matches!(xtype, 35 | 167 | 175) { codepage::of_collation(u32le(&r.fixed, 13)) } else { 0 };
                let base_type = if matches!(code_page, 0 | 1252) { base } else { format!("n{base}") };
                UserType::Alias(MsAlias { schema, name, base_type, not_null: r.fixed[17] & 1 != 0 })
            }
            None => {
                let why = match xtype {
                    243 => "table type",
                    240 => "CLR type",
                    _ => "unsupported base type",
                };
                notes.push(format!("type {schema}.{name} not imported ({why})"));
                UserType::Other
            }
        };
        out.insert(u32le(&r.fixed, 0), kind);
    }
    out
}

/// Sequence state: start, increment, minimum, maximum and current value, each as wide as the type,
/// then a byte that is 1 while no value was handed out.
fn sequence(object: &MsObject, b: &[u8]) -> Option<MsSequence> {
    let (n, data_type) = match b.len() {
        6 => (1, "tinyint".to_string()),
        11 => (2, "smallint".into()),
        21 => (4, "int".into()),
        41 => (8, "bigint".into()),
        // decimal: storage length, precision, scale, sign, 16-byte magnitude
        101 => (20, format!("decimal({},0)", b[1])),
        _ => return None,
    };
    let num = |i: usize| decimal_or_int(&b[i * n..(i + 1) * n]);
    // the limits of a decimal(19,0) or wider sequence may not fit the engine's 64-bit counter
    let limit = |i: usize, beyond: i64| num(i).or((n == 20).then_some(beyond));
    Some(MsSequence {
        schema: object.schema.clone(),
        name: object.name.clone(),
        data_type,
        start: num(0)?,
        increment: num(1)?,
        min: limit(2, i64::MIN)?,
        max: limit(3, i64::MAX)?,
        current: num(4)?,
        used: b[b.len() - 1] == 0,
        is_cycling: object.status & 0x100 != 0,
    })
}

/// (depsubid, indepid, indepsubid)
type Ref = (u32, u32, u32);

/// `syssingleobjrefs`: class, depid (+1), depsubid (+5), indepid (+9), indepsubid (+13).
struct Refs(HashMap<(u8, u32), Vec<Ref>>);

/// (key ordinal, position, status, column) of an index column.
type IndexColumn = (u8, u32, u32, u32);

impl Refs {
    fn new(records: &[RawRecord]) -> Self {
        let mut map: HashMap<(u8, u32), Vec<Ref>> = HashMap::new();
        for r in records.iter().filter(|r| r.fixed.len() >= 21) {
            let f = &r.fixed;
            map.entry((f[0], u32le(f, 1))).or_default().push((u32le(f, 5), u32le(f, 9), u32le(f, 13)));
        }
        map.values_mut().for_each(|v| v.sort_unstable());
        Self(map)
    }

    fn of(&self, class: u8, dep: u32) -> &[Ref] {
        self.0.get(&(class, dep)).map_or(&[], Vec::as_slice)
    }
}

pub(crate) struct Source<'a> {
    pub objects: Vec<MsObject>,
    pub values: ObjValues,
    pub types: HashMap<u32, UserType>,
    /// Every column of every object, imported or not.
    pub columns: &'a HashMap<(u32, u32), String>,
    pub tables: &'a [MdfTableInfo],
    pub idxstats: Vec<RawRecord>,
    pub iscols: Vec<RawRecord>,
    pub refs: Vec<RawRecord>,
}

/// Constraints and indexes of the imported tables, plus sequences and alias types.
pub(crate) fn build(src: Source, notes: &mut Vec<String>) -> MsSchema {
    let Source { objects, values, types, columns, tables, idxstats, iscols, refs } = src;
    let refs = Refs::new(&refs);
    let table = |id: u32| tables.iter().find(|t| t.object_id == id);
    let column = |t: u32, c: u32| columns.get(&(t, c)).cloned().unwrap_or_else(|| format!("#{c}"));
    let mut out = MsSchema::default();

    // sysiscols: object, index (+4), position (+8), status (+12), column (+16), key ordinal (+20)
    let mut index_columns: HashMap<(u32, u32), Vec<IndexColumn>> = HashMap::new();
    for r in iscols.iter().filter(|r| r.fixed.len() >= 21 && u32le(&r.fixed, 12) & 2 != 0) {
        let f = &r.fixed;
        index_columns.entry((u32le(f, 0), u32le(f, 4))).or_default().push((f[20], u32le(f, 8), u32le(f, 12), u32le(f, 16)));
    }

    // sysidxstats: object, index (+4), status (+8), type (+17)
    for r in idxstats.iter().filter(|r| r.fixed.len() >= 18 && !r.var.is_empty() && u32le(&r.fixed, 8) & 1 != 0) {
        let (id, index_id, status, kind) = (u32le(&r.fixed, 0), u32le(&r.fixed, 4), u32le(&r.fixed, 8), r.fixed[17]);
        let name = utf16(&r.var[0].1);
        if index_id == 0 {
            continue;
        }
        let Some(t) = table(id) else {
            if let Some(v) = objects.iter().find(|o| o.object_id == id && o.kind == "V ") {
                notes.push(format!("index {}.{}.{name} not imported (index on a view)", v.schema, v.name));
            }
            continue;
        };
        let label = format!("{}.{}.{name}", t.schema, t.name);
        let unsupported = match kind {
            _ if status & 0x100 != 0 => Some("hypothetical index"),
            _ if status & 0x0400_0000 != 0 => Some("its online creation is paused"),
            1 | 2 => None,
            3 => Some("XML index"),
            4 => Some("spatial index"),
            5 | 6 => Some("columnstore index"),
            7 => Some("hash index"),
            _ => Some("unsupported index type"),
        };
        if let Some(why) = unsupported {
            notes.push(format!("index {label} not imported ({why})"));
            continue;
        }
        let mut cols = index_columns.remove(&(id, index_id)).unwrap_or_default();
        cols.sort_unstable();
        let included = |c: &&IndexColumn| c.2 & 0x10 != 0;
        let filter = values.text(DEF_FILTER, id, index_id).map(str::to_string);
        if status & 0x20000 != 0 && filter.is_none() {
            notes.push(format!("index {label} not imported (its filter could not be read)"));
            continue;
        }
        if status & 0x4 != 0 {
            notes.push(format!("index {label} imported without IGNORE_DUP_KEY (duplicate keys will raise an error)"));
        }
        if r.fixed[16] != 0 || status & 0x610 != 0 {
            notes.push(format!("index {label} imported without its FILLFACTOR, PAD_INDEX and lock options (the engine manages pages and locks differently)"));
        }
        out.indexes.push(MsIndex {
            table_id: id,
            index_id,
            is_clustered: kind == 1,
            is_unique: status & 0x8 != 0,
            is_primary_key: status & 0x20 != 0,
            is_unique_constraint: status & 0x40 != 0,
            is_disabled: status & 0x80 != 0,
            is_system_named: objects.iter().any(|o| o.parent_id == id && o.name == name && o.is_system_named()),
            keys: cols.iter().filter(|c| c.0 != 0 && !included(c)).map(|c| (column(id, c.3), c.2 & 0x4 != 0)).collect(),
            include: cols.iter().filter(included).map(|c| column(id, c.3)).collect(),
            filter,
            name,
        });
    }
    out.indexes.sort_by_key(|i| (i.table_id, i.index_id));

    for o in &objects {
        let label = || table(o.parent_id).map_or(o.name.clone(), |t| format!("{}.{}.{}", t.schema, t.name, o.name));
        let text = || values.text(DEF_OBJECT, o.object_id, 0).map(str::to_string);
        if matches!(o.kind.as_str(), "C " | "F ") && o.not_for_replication() && table(o.parent_id).is_some() {
            notes.push(format!("constraint {} imported without NOT FOR REPLICATION", label()));
        }
        match o.kind.as_str() {
            "SO" => match values.sequences.get(&o.object_id).and_then(|b| sequence(o, b)) {
                Some(s) => {
                    if o.status & 0x200 != 0 {
                        notes.push(format!("sequence {}.{} imported without CACHE (the engine does not cache sequence values)", o.schema, o.name));
                    }
                    out.sequences.push(s);
                }
                None => notes.push(format!("sequence {}.{} not imported (its state could not be read or does not fit 64 bits)", o.schema, o.name)),
            },
            "C " | "D " if table(o.parent_id).is_some() => {
                let Some(definition) = text() else {
                    notes.push(format!("constraint {} not imported (its definition could not be read)", label()));
                    continue;
                };
                if o.kind == "D " {
                    out.defaults.push(MsDefault {
                        table_id: o.parent_id,
                        name: o.name.clone(),
                        column: column(o.parent_id, o.column_id),
                        definition,
                        is_system_named: o.is_system_named(),
                    });
                } else {
                    if o.column_id != 0 {
                        notes.push(format!("constraint {} on column {} imported as a table CHECK (column-level CHECK metadata is not stored)", label(), column(o.parent_id, o.column_id)));
                    }
                    out.checks.push(MsCheck {
                        table_id: o.parent_id,
                        name: o.name.clone(),
                        definition,
                        is_disabled: o.is_disabled(),
                        is_not_trusted: o.is_not_trusted(),
                        is_system_named: o.is_system_named(),
                    });
                }
            }
            "F " if table(o.parent_id).is_some() => {
                // class 27 = referenced table, 28 = columns of the child, 29 = columns of the parent
                let parent = refs.of(27, o.object_id).first().and_then(|r| objects.iter().find(|p| p.object_id == r.1));
                let names = |class: u8| refs.of(class, o.object_id).iter().map(|r| column(r.1, r.2)).collect::<Vec<_>>();
                let (cols, ref_columns) = (names(28), names(29));
                let Some(parent) = parent.filter(|_| !cols.is_empty() && cols.len() == ref_columns.len()) else {
                    notes.push(format!("constraint {} not imported (its columns could not be read)", label()));
                    continue;
                };
                out.foreign_keys.push(MsForeignKey {
                    table_id: o.parent_id,
                    name: o.name.clone(),
                    columns: cols,
                    ref_schema: parent.schema.clone(),
                    ref_table: parent.name.clone(),
                    ref_columns,
                    on_delete: (o.status >> 14 & 3) as u8,
                    on_update: (o.status >> 12 & 3) as u8,
                    is_disabled: o.is_disabled(),
                    is_not_trusted: o.is_not_trusted(),
                    is_system_named: o.is_system_named(),
                });
            }
            "PK" | "UQ" if table(o.parent_id).is_none() => {
                if let Some(f) = objects.iter().find(|p| p.object_id == o.parent_id && p.kind == "TF") {
                    notes.push(format!("constraint {}.{}.{} not imported (keys of a function result are not catalogued)", f.schema, f.name, o.name));
                }
            }
            "V " | "FN" | "IF" | "TF" => {
                let kind = if o.kind == "V " { "view" } else { "function" };
                if o.status & 0x2_0000 != 0 {
                    notes.push(format!("{kind} {}.{}: SCHEMABINDING is not enforced by this engine", o.schema, o.name));
                }
                if o.status & 0x10_0000 != 0 {
                    notes.push(format!("{kind} {}.{}: the dependency on the database collation is not tracked", o.schema, o.name));
                }
                if o.kind == "FN" && o.status & 0x20_0000 != 0 {
                    notes.push(format!("function {}.{}: RETURNS NULL ON NULL INPUT is not preserved in the catalog", o.schema, o.name));
                }
            }
            // class 112 = history table of a system-versioned one
            "U " if refs.0.contains_key(&(112, o.object_id)) => {
                notes.push(format!("table {}.{} imported as a plain table (it was the history of a system-versioned table)", o.schema, o.name));
            }
            _ => {}
        }
    }
    out.aliases = types.into_values().filter_map(|t| if let UserType::Alias(a) = t { Some(a) } else { None }).collect();
    out.aliases.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    out.objects = objects;
    out.values = values;
    out.modules = out.objects.iter().filter_map(|o| module(&out, o).map(|m| (o.object_id, m))).collect::<std::collections::BTreeMap<_, _>>().into_values().collect();
    out
}

fn module(schema: &MsSchema, o: &MsObject) -> Option<MsModule> {
    let clr = "it is implemented in a CLR assembly";
    let numbered = || schema.values.texts.keys().any(|k| k.0 == DEF_OBJECT && k.1 == o.object_id && k.2 > 1);
    let text = match o.kind.as_str() {
        "SN" => schema.values.synonyms.get(&o.object_id).cloned().ok_or("its target could not be read"),
        "PC" | "FS" | "FT" | "TA" | "AF" => Err(clr),
        "X " => Err("it is an extended procedure, implemented in a DLL"),
        "P " | "V " | "FN" | "IF" | "TF" | "TR" | "RF" => match schema.definition(o) {
            _ if o.is_encrypted() => Err("it was created WITH ENCRYPTION"),
            _ if o.schema.is_empty() => Err("triggers of the database are not supported"),
            _ if o.kind == "P " && numbered() => Err("numbered procedures (;1, ;2) are not supported"),
            Some(text) => Ok(text.to_string()),
            None => Err("its text could not be read"),
        },
        _ => return None,
    };
    Some(MsModule {
        schema: o.schema.clone(),
        name: o.name.clone(),
        kind: o.kind.clone(),
        parent: schema.objects.iter().find(|p| p.object_id == o.parent_id).map(|p| (p.schema.clone(), p.name.clone())),
        text,
        ansi_nulls: o.status & 0x4_0000 != 0,
        quoted_identifier: o.status & 0x8_0000 != 0,
        is_disabled: o.is_disabled(),
        not_for_replication: o.not_for_replication(),
        order: match schema.values.trigger_order.get(&o.object_id) {
            Some(bits) if bits & 1 != 0 => 0,
            Some(bits) if bits & 2 != 0 => 2,
            _ => 1,
        },
    })
}

/// `(locale, versions, name)` of the Windows collations: `locale` is the low 7 bits of the id, `versions`
/// the ones that exist: 1 = none in the name, 2 = 90, 4 = 100, 8 = 140, 16 = 160.
const WINDOWS_COLLATIONS: &[(u8, u8, &str)] = &[
    (1, 5, "Arabic"), (2, 4, "Dari"), (3, 1, "Chinese_Taiwan_Stroke"), (4, 5, "Czech"), (5, 1, "Danish_Norwegian"),
    (6, 4, "Yakut"), (7, 5, "Greek"), (8, 5, "Latin1_General"), (9, 5, "Traditional_Spanish"), (10, 5, "Finnish_Swedish"),
    (11, 5, "French"), (12, 5, "Hebrew"), (13, 5, "Hungarian"), (14, 5, "Icelandic"), (15, 4, "Corsican"), (16, 1, "Japanese"),
    (17, 1, "Korean_Wansung"), (18, 4, "Maori"), (19, 5, "Polish"), (20, 5, "Romanian"), (21, 5, "Cyrillic_General"),
    (22, 5, "Croatian"), (23, 5, "Slovak"), (24, 5, "Albanian"), (25, 5, "Thai"), (26, 5, "Turkish"), (27, 5, "Ukrainian"),
    (28, 5, "Slovenian"), (29, 5, "Estonian"), (30, 5, "Latvian"), (31, 5, "Lithuanian"), (32, 5, "Vietnamese"),
    (36, 1, "Chinese_PRC"), (37, 4, "Uighur"), (38, 4, "Breton"), (40, 5, "Modern_Spanish"), (41, 5, "German_PhoneBook"),
    (42, 5, "Hungarian_Technical"), (43, 1, "Japanese_Unicode"), (45, 5, "Georgian_Modern_Sort"), (46, 1, "Chinese_PRC_Stroke"),
    (47, 1, "Chinese_Taiwan_Bopomofo"), (48, 2, "Japanese"), (49, 2, "Chinese_PRC"), (50, 2, "Chinese_PRC_Stroke"),
    (51, 2, "Chinese_Taiwan_Bopomofo"), (52, 2, "Chinese_Taiwan_Stroke"), (53, 6, "Indic_General"), (55, 6, "Kazakh"),
    (56, 6, "Uzbek_Latin"), (57, 6, "Tatar"), (58, 6, "Macedonian_FYROM"), (59, 6, "Syriac"), (60, 6, "Divehi"),
    (62, 2, "Chinese_Hong_Kong_Stroke"), (63, 4, "Mohawk"), (64, 6, "Korean"), (65, 4, "Chinese_Traditional_Stroke_Count"),
    (66, 4, "Chinese_Traditional_Bopomofo"), (67, 20, "Chinese_Simplified_Pinyin"), (68, 20, "Chinese_Simplified_Stroke_Order"),
    (69, 4, "Chinese_Traditional_Pinyin"), (70, 4, "Chinese_Traditional_Stroke_Order"), (71, 4, "Danish_Greenlandic"),
    (72, 12, "Japanese_XJIS"), (73, 12, "Japanese_Bushu_Kakusu"), (74, 4, "Norwegian"), (75, 4, "Romansh"),
    (76, 4, "Serbian_Latin"), (77, 4, "Serbian_Cyrillic"), (78, 4, "Bosnian_Latin"), (79, 4, "Bosnian_Cyrillic"), (80, 4, "Urdu"),
    (81, 4, "Persian"), (82, 4, "Mapudungan"), (83, 4, "Upper_Sorbian"), (84, 4, "Bashkir"), (85, 4, "Maltese"),
    (86, 4, "Sami_Norway"), (87, 4, "Sami_Sweden_Finland"), (88, 4, "Turkmen"), (89, 4, "Bengali"), (90, 4, "Assamese"),
    (91, 4, "Pashto"), (92, 4, "Tibetan"), (93, 4, "Welsh"), (94, 4, "Khmer"), (95, 4, "Lao"), (96, 4, "Frisian"),
    (97, 4, "Tamazight"), (98, 4, "Nepali"), (99, 4, "Azeri_Latin"), (100, 4, "Azeri_Cyrillic"),
];

/// Sort id (top byte of the id) of the `SQL_` collations.
const SQL_COLLATIONS: &[(u8, &str)] = &[
    (30, "Latin1_General_CP437_BIN"), (31, "Latin1_General_CP437_CS_AS"),
    (32, "Latin1_General_CP437_CI_AS"), (33, "Latin1_General_Pref_CP437_CI_AS"), (34, "Latin1_General_CP437_CI_AI"),
    (40, "Latin1_General_CP850_BIN"), (41, "Latin1_General_CP850_CS_AS"),
    (42, "Latin1_General_CP850_CI_AS"), (43, "Latin1_General_Pref_CP850_CI_AS"), (44, "Latin1_General_CP850_CI_AI"),
    (49, "1xCompat_CP850_CI_AS"), (51, "Latin1_General_CP1_CS_AS"), (52, "Latin1_General_CP1_CI_AS"),
    (53, "Latin1_General_Pref_CP1_CI_AS"), (54, "Latin1_General_CP1_CI_AI"), (55, "AltDiction_CP850_CS_AS"),
    (56, "AltDiction_Pref_CP850_CI_AS"), (57, "AltDiction_CP850_CI_AI"), (58, "Scandinavian_Pref_CP850_CI_AS"),
    (59, "Scandinavian_CP850_CS_AS"), (60, "Scandinavian_CP850_CI_AS"), (61, "AltDiction_CP850_CI_AS"),
    (81, "Latin1_General_CP1250_CS_AS"), (82, "Latin1_General_CP1250_CI_AS"), (83, "Czech_CP1250_CS_AS"),
    (84, "Czech_CP1250_CI_AS"), (85, "Hungarian_CP1250_CS_AS"), (86, "Hungarian_CP1250_CI_AS"), (87, "Polish_CP1250_CS_AS"),
    (88, "Polish_CP1250_CI_AS"), (89, "Romanian_CP1250_CS_AS"), (90, "Romanian_CP1250_CI_AS"), (91, "Croatian_CP1250_CS_AS"),
    (92, "Croatian_CP1250_CI_AS"), (93, "Slovak_CP1250_CS_AS"), (94, "Slovak_CP1250_CI_AS"), (95, "Slovenian_CP1250_CS_AS"),
    (96, "Slovenian_CP1250_CI_AS"), (105, "Latin1_General_CP1251_CS_AS"), (106, "Latin1_General_CP1251_CI_AS"),
    (107, "Ukrainian_CP1251_CS_AS"), (108, "Ukrainian_CP1251_CI_AS"), (113, "Latin1_General_CP1253_CS_AS"),
    (114, "Latin1_General_CP1253_CI_AS"), (120, "MixDiction_CP1253_CS_AS"), (122, "AltDiction2_CP1253_CS_AS"),
    (124, "Latin1_General_CP1253_CI_AI"), (129, "Latin1_General_CP1254_CS_AS"), (130, "Latin1_General_CP1254_CI_AS"),
    (137, "Latin1_General_CP1255_CS_AS"), (138, "Latin1_General_CP1255_CI_AS"), (145, "Latin1_General_CP1256_CS_AS"),
    (146, "Latin1_General_CP1256_CI_AS"), (153, "Latin1_General_CP1257_CS_AS"), (154, "Latin1_General_CP1257_CI_AS"),
    (155, "Estonian_CP1257_CS_AS"), (156, "Estonian_CP1257_CI_AS"), (157, "Latvian_CP1257_CS_AS"), (158, "Latvian_CP1257_CI_AS"),
    (159, "Lithuanian_CP1257_CS_AS"), (160, "Lithuanian_CP1257_CI_AS"), (183, "Danish_Pref_CP1_CI_AS"),
    (184, "SwedishPhone_Pref_CP1_CI_AS"), (185, "SwedishStd_Pref_CP1_CI_AS"), (186, "Icelandic_Pref_CP1_CI_AS"),
    (210, "EBCDIC037_CP1_CS_AS"), (211, "EBCDIC273_CP1_CS_AS"), (212, "EBCDIC277_CP1_CS_AS"), (213, "EBCDIC278_CP1_CS_AS"),
    (214, "EBCDIC280_CP1_CS_AS"), (215, "EBCDIC284_CP1_CS_AS"), (216, "EBCDIC285_CP1_CS_AS"), (217, "EBCDIC297_CP1_CS_AS"),
    (218, "EBCDIC277_2_CP1_CS_AS"), (219, "EBCDIC1141_CP1_CS_AS"),
];

/// Name of a collation id (`syscolpars.collationid`, `sys.databases`), or `None` when it is not known.
/// Rule and tables come from the 5540 collations of SQL Server 2025, whose ids are the ones of the 5508 of 2019.
/// Windows collations: 0x80 UTF-8, 0x100 supplementary characters, 0x200 `_140` without variation selectors,
/// 0x800 BIN2, 0x1000 CI, 0x2000 AI, 0x4000 kana-insensitive, 0x8000 width-insensitive, 0x10000 BIN,
/// 0x20000 and 0x40000..0xC0000 the version.
pub fn collation_name(id: u32) -> Option<String> {
    let sort_id = (id >> 24) as u8;
    if sort_id != 0 {
        let name = SQL_COLLATIONS.iter().find(|c| c.0 == sort_id)?.1;
        return Some(format!("SQL_{name}{}", if name.ends_with("_BIN") && id & 0x800 != 0 { "2" } else { "" }));
    }
    let (bit, version) = match id >> 17 {
        0 => (1, ""),
        1 => (2, "_90"),
        2 => (4, "_100"),
        3 => (8, "_140"),
        4 => (16, "_160"),
        _ => return None,
    };
    let base = WINDOWS_COLLATIONS.iter().find(|c| u32::from(c.0) == id & 0x7F && c.1 & bit != 0)?.2;
    let mut name = format!("{base}{version}");
    if id & 0x800 != 0 {
        name.push_str("_BIN2");
    } else if id & 0x1_0000 != 0 {
        name.push_str("_BIN");
    } else {
        name.push_str(if id & 0x1000 != 0 { "_CI" } else { "_CS" });
        name.push_str(if id & 0x2000 != 0 { "_AI" } else { "_AS" });
        name.push_str(if id & 0x4000 == 0 { "_KS" } else { "" });
        name.push_str(if id & 0x8000 == 0 { "_WS" } else { "" });
        name.push_str(match bit {
            8 if id & 0x200 == 0 => "_VSS",
            8 => "",
            _ if id & 0x100 != 0 => "_SC",
            _ => "",
        });
    }
    if id & 0x80 != 0 {
        name.push_str("_UTF8");
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    fn object(status: u32) -> MsObject {
        MsObject { object_id: 1, schema: "dbo".into(), name: "s".into(), kind: "SO".into(), parent_id: 0, column_id: 0, status }
    }

    /// Bytes captured from `sysobjvalues` of SQL Server 2019, next to `sys.sequences`.
    #[test]
    fn sequence_state_matches_sys_sequences() {
        let s = |status, b: &str| {
            let s = sequence(&object(status), &hex(b)).unwrap();
            (s.data_type, [s.start, s.increment, s.min, s.max, s.current], s.used, s.is_cycling)
        };
        assert_eq!(
            s(0x200, "640000000000000005000000000000000000000000000080ffffffffffffff7f820000000000000000"),
            ("bigint".into(), [100, 5, i64::MIN, i64::MAX, 130], true, false)
        );
        assert_eq!(s(0x100, "0300ffff01000300030000"), ("smallint".into(), [3, -1, 1, 3, 3], true, true));
        assert_eq!(
            s(0x200, "070000000100000000000080ffffff7f0700000001"),
            ("int".into(), [7, 1, i32::MIN as i64, i32::MAX as i64, 7], false, false)
        );
        assert!(sequence(&object(0), &[0; 7]).is_none());
    }

    /// Ids and names read from `sys.syscolumns` / `sys.fn_helpcollations` of SQL Server 2019 and 2025.
    #[test]
    fn collation_ids_give_their_names() {
        for (id, name) in [
            (0x3400_D008, "SQL_Latin1_General_CP1_CI_AS"),
            (0x3300_C008, "SQL_Latin1_General_CP1_CS_AS"),
            (0x1E00_0808, "SQL_Latin1_General_CP437_BIN2"),
            (0x1E01_0008, "SQL_Latin1_General_CP437_BIN"),
            (0xD008, "Latin1_General_CI_AS"),
            (0x808, "Latin1_General_BIN2"),
            (327_704, "Albanian_100_BIN"),
            (307_608, "Albanian_100_CI_AI_KS_SC_UTF8"),
            (0x4_4186, "Yakut_100_CS_AS_WS_SC_UTF8"),
            (0x6_41C8, "Japanese_XJIS_140_CS_AS_WS_VSS_UTF8"),
        ] {
            assert_eq!(collation_name(id).as_deref(), Some(name), "{id:#x}");
        }
        assert_eq!(collation_name(0x7F), None);
        assert_eq!(collation_name(0xFF00_0000), None);
        assert_eq!(collation_name(0), None);
    }

    /// Every collation of the servers: `CASSQL_COLLATIONS` = files with `name|id|...` lines (ignored by default).
    #[test]
    #[ignore]
    fn every_collation_of_the_server_is_named() {
        let mut n = 0;
        for file in std::env::var("CASSQL_COLLATIONS").unwrap().split(';') {
            for line in std::fs::read_to_string(file).unwrap().trim_start_matches('\u{feff}').lines().filter(|l| !l.is_empty()) {
                let mut f = line.split('|');
                let (name, id) = (f.next().unwrap(), f.next().unwrap().parse::<i32>().unwrap());
                assert_eq!(collation_name(id as u32).as_deref(), Some(name), "{id:#x}");
                n += 1;
            }
        }
        println!("{n} collations");
    }

    /// `€` forces UTF-16; `ç` and `ã` fit one byte.
    #[test]
    fn definition_text_reads_both_encodings() {
        assert_eq!(definition_text(&hex("380102000000"), &hex("285b625d3c3e27e7e32729")).unwrap(), "([b]<>'çã')");
        assert_eq!(definition_text(&hex("380100000000"), &hex("28002700ac2027002900")).unwrap(), "('€')");
        assert_eq!(definition_text(&hex("e70101"), b"x"), None);
    }
}
