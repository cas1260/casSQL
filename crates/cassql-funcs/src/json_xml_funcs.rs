use cassql_core::{CasError, CasResult};
use cassql_types::{
    convert::is_basic_xml_well_formed, decimal::SqlDecimal, sql_eq, SqlBool, SqlValue,
};
use serde_json::{Map, Value as JsonValue};

use crate::{expect_args, expect_args_range, FuncContext};

/// Row returned by SQL Server `OPENJSON(json [, path])`.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenJsonRow {
    pub key: SqlValue,
    pub value: SqlValue,
    /// SQL Server OPENJSON type code:
    /// 0 = null, 1 = string, 2 = number, 3 = true/false, 4 = array, 5 = object
    pub json_type: i32,
}

/// Evaluates JSON, XML, conditional, and NULL-handling built-in functions.
pub fn eval_json_xml_func(
    name: &str,
    args: &[SqlValue],
    ctx: &FuncContext,
) -> Option<CasResult<SqlValue>> {
    match name {
        "ISJSON" => Some(fn_isjson(args)),
        "JSON_ARRAY" => Some(fn_json_array(args)),
        "JSON_OBJECT" => Some(fn_json_object(args)),
        "JSON_PATH_EXISTS" => Some(fn_json_path_exists(args)),
        "JSON_VALUE" => Some(fn_json_value(args)),
        "JSON_QUERY" => Some(fn_json_query(args)),
        "JSON_MODIFY" => Some(fn_json_modify(args)),
        "OPENJSON" => Some(fn_openjson_scalar(args)),
        "IIF" => Some(fn_iif(args)),
        "CHOOSE" => Some(fn_choose(args)),
        "ISNULL" => Some(fn_isnull(args)),
        "COALESCE" => Some(fn_coalesce(args)),
        "NULLIF" => Some(fn_nullif(args, ctx)),
        "ISNUMERIC" => Some(fn_isnumeric(args)),
        "XML_IS_WELL_FORMED" => Some(fn_xml_is_well_formed(args)),
        "XML_VALUE" => Some(fn_xml_value(args)),
        "XML_EXIST" => Some(fn_xml_exist(args)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathMode {
    Lax,
    Strict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PathSegment {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone)]
struct JsonPath {
    mode: PathMode,
    append: bool,
    segments: Vec<PathSegment>,
}

fn parse_json_path(raw: &str) -> CasResult<JsonPath> {
    let mut s = raw.trim();
    let mut append = false;
    let mut mode = PathMode::Lax;

    if let Some(rest) = strip_prefix_ci(s, "append ") {
        append = true;
        s = rest.trim_start();
    }
    if let Some(rest) = strip_prefix_ci(s, "lax ") {
        mode = PathMode::Lax;
        s = rest.trim_start();
    } else if let Some(rest) = strip_prefix_ci(s, "strict ") {
        mode = PathMode::Strict;
        s = rest.trim_start();
    }

    if !s.starts_with('$') {
        return Err(CasError::Sql {
            number: 13607,
            message: format!("JSON path is not properly formatted: '{}'", raw),
        });
    }
    let chars: Vec<char> = s[1..].chars().collect();
    let mut i = 0;
    let mut segments = Vec::new();
    while i < chars.len() {
        match chars[i] {
            '.' => {
                i += 1;
                if i >= chars.len() {
                    return Err(invalid_json_path(raw));
                }
                if chars[i] == '"' {
                    i += 1;
                    let mut key = String::new();
                    let mut closed = false;
                    while i < chars.len() {
                        if chars[i] == '\\' && i + 1 < chars.len() {
                            key.push(chars[i + 1]);
                            i += 2;
                        } else if chars[i] == '"' {
                            i += 1;
                            closed = true;
                            break;
                        } else {
                            key.push(chars[i]);
                            i += 1;
                        }
                    }
                    if !closed {
                        return Err(invalid_json_path(raw));
                    }
                    segments.push(PathSegment::Key(key));
                } else {
                    let start = i;
                    while i < chars.len() && chars[i] != '.' && chars[i] != '[' {
                        i += 1;
                    }
                    let key: String = chars[start..i].iter().collect();
                    if key.is_empty() {
                        return Err(invalid_json_path(raw));
                    }
                    segments.push(PathSegment::Key(key));
                }
            }
            '[' => {
                i += 1;
                let start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                if i >= chars.len() {
                    return Err(invalid_json_path(raw));
                }
                let idx_str: String = chars[start..i].iter().collect();
                i += 1; // skip ']'
                let idx: usize = idx_str
                    .trim()
                    .parse()
                    .map_err(|_| invalid_json_path(raw))?;
                segments.push(PathSegment::Index(idx));
            }
            _ => return Err(invalid_json_path(raw)),
        }
    }

    Ok(JsonPath {
        mode,
        append,
        segments,
    })
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let sb = s.as_bytes();
    let pb = prefix.as_bytes();
    if sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb) {
        s.get(pb.len()..)
    } else {
        None
    }
}

fn invalid_json_path(raw: &str) -> CasError {
    CasError::Sql {
        number: 13607,
        message: format!("JSON path is not properly formatted: '{}'", raw),
    }
}

fn invalid_json_text() -> CasError {
    CasError::Sql {
        number: 13609,
        message: "JSON text is not properly formatted.".to_string(),
    }
}

fn resolve_path<'a>(root: &'a JsonValue, segments: &[PathSegment]) -> Option<&'a JsonValue> {
    let mut cur = root;
    for seg in segments {
        match (cur, seg) {
            (JsonValue::Object(map), PathSegment::Key(k)) => {
                cur = map.get(k)?;
            }
            (JsonValue::Array(arr), PathSegment::Index(idx)) => {
                cur = arr.get(*idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn fn_isjson(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("ISJSON", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let text = args[0].to_string_repr();
    let parsed: Result<JsonValue, _> = serde_json::from_str(&text);
    let constraint = if args.len() == 2 && !args[1].is_null() {
        args[1].to_string_repr().trim().to_ascii_uppercase()
    } else {
        "OBJECT_OR_ARRAY".to_string()
    };
    let ok = match parsed {
        Ok(val) => match constraint.as_str() {
            "VALUE" => true,
            "ARRAY" => val.is_array(),
            "OBJECT" => val.is_object(),
            "SCALAR" => !val.is_array() && !val.is_object(),
            _ => val.is_object() || val.is_array(),
        },
        Err(_) => false,
    };
    Ok(SqlValue::I32(if ok { 1 } else { 0 }))
}

/// `JSON_ARRAY(v1, v2, ...)`; NULL arguments become JSON `null`. Strings that are themselves JSON stay strings.
fn fn_json_array(args: &[SqlValue]) -> CasResult<SqlValue> {
    let items: Vec<JsonValue> = args.iter().map(sql_value_to_json).collect();
    Ok(SqlValue::String(serde_json::to_string(&JsonValue::Array(items))?))
}

/// `JSON_OBJECT(k1: v1, k2: v2 [, NULL ON NULL | ABSENT ON NULL])`; the parser passes the pairs flattened
/// as `k1, v1, k2, v2` plus an optional trailing text `'ABSENT ON NULL'` / `'NULL ON NULL'`.
fn fn_json_object(args: &[SqlValue]) -> CasResult<SqlValue> {
    let (pairs, absent) = match args.len() % 2 {
        1 => (
            &args[..args.len() - 1],
            args[args.len() - 1].to_string_repr().to_ascii_uppercase().contains("ABSENT"),
        ),
        _ => (args, false),
    };
    // built by hand: serde_json::Map is sorted without `preserve_order`, SQL Server keeps argument order
    let mut parts: Vec<String> = Vec::new();
    for kv in pairs.chunks(2) {
        if kv[0].is_null() {
            return Err(CasError::Sql {
                number: 13611,
                message: "JSON_OBJECT key cannot be NULL.".into(),
            });
        }
        if absent && kv[1].is_null() {
            continue;
        }
        parts.push(format!(
            "{}:{}",
            serde_json::to_string(&kv[0].to_string_repr())?,
            serde_json::to_string(&sql_value_to_json(&kv[1]))?
        ));
    }
    Ok(SqlValue::String(format!("{{{}}}", parts.join(","))))
}

/// `JSON_PATH_EXISTS(json, path)`: 1 if the path resolves (even to null), else 0.
fn fn_json_path_exists(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("JSON_PATH_EXISTS", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let root: JsonValue =
        serde_json::from_str(&args[0].to_string_repr()).map_err(|_| invalid_json_text())?;
    let path = parse_json_path(&args[1].to_string_repr())?;
    Ok(SqlValue::I32(resolve_path(&root, &path.segments).is_some() as i32))
}

fn fn_json_value(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("JSON_VALUE", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let root: JsonValue =
        serde_json::from_str(&args[0].to_string_repr()).map_err(|_| invalid_json_text())?;
    let path = parse_json_path(&args[1].to_string_repr())?;
    match resolve_path(&root, &path.segments) {
        Some(JsonValue::Null) => Ok(SqlValue::Null),
        Some(JsonValue::String(s)) => Ok(SqlValue::String(s.clone())),
        Some(JsonValue::Number(n)) => Ok(SqlValue::String(n.to_string())),
        Some(JsonValue::Bool(b)) => Ok(SqlValue::String(if *b { "true" } else { "false" }.to_string())),
        Some(JsonValue::Array(_)) | Some(JsonValue::Object(_)) => {
            if path.mode == PathMode::Strict {
                Err(CasError::Sql {
                    number: 13608,
                    message: "Scalar value cannot be found in the specified JSON path.".to_string(),
                })
            } else {
                Ok(SqlValue::Null)
            }
        }
        None => {
            if path.mode == PathMode::Strict {
                Err(CasError::Sql {
                    number: 13608,
                    message: "Property cannot be found on the specified JSON path.".to_string(),
                })
            } else {
                Ok(SqlValue::Null)
            }
        }
    }
}

fn fn_json_query(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("JSON_QUERY", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let path_str = if args.len() == 2 {
        if args[1].is_null() {
            return Ok(SqlValue::Null);
        }
        args[1].to_string_repr()
    } else {
        "$".to_string()
    };
    let root: JsonValue =
        serde_json::from_str(&args[0].to_string_repr()).map_err(|_| invalid_json_text())?;
    let path = parse_json_path(&path_str)?;
    match resolve_path(&root, &path.segments) {
        Some(val @ (JsonValue::Object(_) | JsonValue::Array(_))) => {
            Ok(SqlValue::String(serde_json::to_string(val)?))
        }
        Some(_) => {
            if path.mode == PathMode::Strict {
                Err(CasError::Sql {
                    number: 13608,
                    message: "Object or array cannot be found in the specified JSON path."
                        .to_string(),
                })
            } else {
                Ok(SqlValue::Null)
            }
        }
        None => {
            if path.mode == PathMode::Strict {
                Err(CasError::Sql {
                    number: 13608,
                    message: "Property cannot be found on the specified JSON path.".to_string(),
                })
            } else {
                Ok(SqlValue::Null)
            }
        }
    }
}

fn sql_value_to_json(v: &SqlValue) -> JsonValue {
    match v {
        SqlValue::Null => JsonValue::Null,
        SqlValue::Bool(b) => JsonValue::Bool(*b),
        SqlValue::I8(n) => JsonValue::from(*n as u8),
        SqlValue::I16(n) => JsonValue::from(*n),
        SqlValue::I32(n) => JsonValue::from(*n),
        SqlValue::I64(n) => JsonValue::from(*n),
        SqlValue::F32(f) => serde_json::Number::from_f64(*f as f64)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        SqlValue::F64(f) => serde_json::Number::from_f64(*f)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        SqlValue::Decimal { value, scale } => {
            let s = cassql_types::format_decimal(*value, *scale);
            serde_json::from_str::<JsonValue>(&s).unwrap_or(JsonValue::String(s))
        }
        SqlValue::String(s) => JsonValue::String(s.clone()),
        other => JsonValue::String(other.to_string_repr()),
    }
}

fn fn_json_modify(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("JSON_MODIFY", args, 3)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    let mut root: JsonValue =
        serde_json::from_str(&args[0].to_string_repr()).map_err(|_| invalid_json_text())?;
    let path = parse_json_path(&args[1].to_string_repr())?;
    let new_val = sql_value_to_json(&args[2]);
    let is_null_arg = args[2].is_null();

    if path.segments.is_empty() {
        if path.append {
            if let JsonValue::Array(arr) = &mut root {
                arr.push(new_val);
                return Ok(SqlValue::String(serde_json::to_string(&root)?));
            }
            return Ok(SqlValue::String(serde_json::to_string(&root)?));
        }
        return Ok(SqlValue::String(serde_json::to_string(&new_val)?));
    }

    if path.append {
        // Navigate to target array and append
        let mut cur = &mut root;
        for seg in &path.segments {
            match (cur, seg) {
                (JsonValue::Object(map), PathSegment::Key(k)) => {
                    if let Some(next) = map.get_mut(k) {
                        cur = next;
                    } else if path.mode == PathMode::Strict {
                        return Err(CasError::Sql {
                            number: 13608,
                            message: format!("Property '{}' not found in strict mode.", k),
                        });
                    } else {
                        return Ok(SqlValue::String(serde_json::to_string(&root)?));
                    }
                }
                (JsonValue::Array(arr), PathSegment::Index(idx)) => {
                    if let Some(next) = arr.get_mut(*idx) {
                        cur = next;
                    } else if path.mode == PathMode::Strict {
                        return Err(CasError::Sql {
                            number: 13608,
                            message: "Array index out of bounds in strict mode.".to_string(),
                        });
                    } else {
                        return Ok(SqlValue::String(serde_json::to_string(&root)?));
                    }
                }
                _ => {
                    if path.mode == PathMode::Strict {
                        return Err(CasError::Sql {
                            number: 13608,
                            message: "Invalid path target for append in strict mode.".to_string(),
                        });
                    }
                    return Ok(SqlValue::String(serde_json::to_string(&root)?));
                }
            }
        }
        if let JsonValue::Array(arr) = cur {
            arr.push(new_val);
        } else if path.mode == PathMode::Strict {
            return Err(CasError::Sql {
                number: 13608,
                message: "Target of append is not an array.".to_string(),
            });
        }
        return Ok(SqlValue::String(serde_json::to_string(&root)?));
    }

    // Navigate to parent container
    let (parent_segs, last_seg) = path.segments.split_at(path.segments.len() - 1);
    let mut cur = &mut root;
    for seg in parent_segs {
        match (cur, seg) {
            (JsonValue::Object(map), PathSegment::Key(k)) => {
                if let Some(next) = map.get_mut(k) {
                    cur = next;
                } else if path.mode == PathMode::Strict {
                    return Err(CasError::Sql {
                        number: 13608,
                        message: format!("Property '{}' not found in strict mode.", k),
                    });
                } else {
                    return Ok(SqlValue::String(serde_json::to_string(&root)?));
                }
            }
            (JsonValue::Array(arr), PathSegment::Index(idx)) => {
                if let Some(next) = arr.get_mut(*idx) {
                    cur = next;
                } else if path.mode == PathMode::Strict {
                    return Err(CasError::Sql {
                        number: 13608,
                        message: "Array index out of bounds in strict mode.".to_string(),
                    });
                } else {
                    return Ok(SqlValue::String(serde_json::to_string(&root)?));
                }
            }
            _ => {
                if path.mode == PathMode::Strict {
                    return Err(CasError::Sql {
                        number: 13608,
                        message: "Path cannot be resolved in strict mode.".to_string(),
                    });
                }
                return Ok(SqlValue::String(serde_json::to_string(&root)?));
            }
        }
    }

    match (cur, &last_seg[0]) {
        (JsonValue::Object(map), PathSegment::Key(k)) => {
            if is_null_arg {
                if path.mode == PathMode::Lax {
                    // Lax mode with NULL deletes the property (SQL Server semantics!)
                    map.remove(k);
                } else if map.contains_key(k) {
                    map.insert(k.clone(), JsonValue::Null);
                } else {
                    return Err(CasError::Sql {
                        number: 13608,
                        message: format!("Property '{}' not found in strict mode.", k),
                    });
                }
            } else if path.mode == PathMode::Strict && !map.contains_key(k) {
                return Err(CasError::Sql {
                    number: 13608,
                    message: format!("Property '{}' not found in strict mode.", k),
                });
            } else {
                map.insert(k.clone(), new_val);
            }
        }
        (JsonValue::Array(arr), PathSegment::Index(idx)) => {
            if *idx < arr.len() {
                arr[*idx] = new_val;
            } else if path.mode == PathMode::Strict {
                return Err(CasError::Sql {
                    number: 13608,
                    message: "Array index out of bounds in strict mode.".to_string(),
                });
            }
        }
        _ => {
            if path.mode == PathMode::Strict {
                return Err(CasError::Sql {
                    number: 13608,
                    message: "Target does not match JSON path in strict mode.".to_string(),
                });
            }
        }
    }

    Ok(SqlValue::String(serde_json::to_string(&root)?))
}

/// SQL Server `OPENJSON(json [, path])` returning `(key, value, type)` rows.
pub fn openjson(json: &SqlValue, path: Option<&str>) -> CasResult<Vec<OpenJsonRow>> {
    if json.is_null() {
        return Ok(Vec::new());
    }
    let root: JsonValue =
        serde_json::from_str(&json.to_string_repr()).map_err(|_| invalid_json_text())?;
    let target = if let Some(p) = path {
        let parsed = parse_json_path(p)?;
        match resolve_path(&root, &parsed.segments) {
            Some(v) => v,
            None => {
                if parsed.mode == PathMode::Strict {
                    return Err(CasError::Sql {
                        number: 13608,
                        message: format!("Property cannot be found on path '{}'.", p),
                    });
                }
                return Ok(Vec::new());
            }
        }
    } else {
        &root
    };

    let mut rows = Vec::new();
    match target {
        JsonValue::Object(map) => {
            for (k, v) in map {
                rows.push(json_entry_to_row(k.clone(), v)?);
            }
        }
        JsonValue::Array(arr) => {
            for (idx, v) in arr.iter().enumerate() {
                rows.push(json_entry_to_row(idx.to_string(), v)?);
            }
        }
        _ => {}
    }
    Ok(rows)
}

fn json_entry_to_row(key: String, v: &JsonValue) -> CasResult<OpenJsonRow> {
    let (value, json_type) = match v {
        JsonValue::Null => (SqlValue::Null, 0),
        JsonValue::String(s) => (SqlValue::String(s.clone()), 1),
        JsonValue::Number(n) => (SqlValue::String(n.to_string()), 2),
        JsonValue::Bool(b) => (
            SqlValue::String(if *b { "true" } else { "false" }.to_string()),
            3,
        ),
        JsonValue::Array(_) => (SqlValue::String(serde_json::to_string(v)?), 4),
        JsonValue::Object(_) => (SqlValue::String(serde_json::to_string(v)?), 5),
    };
    Ok(OpenJsonRow {
        key: SqlValue::String(key),
        value,
        json_type,
    })
}

fn fn_openjson_scalar(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args_range("OPENJSON", args, 1, 2)?;
    let path_str = if args.len() == 2 && !args[1].is_null() {
        Some(args[1].to_string_repr())
    } else {
        None
    };
    let rows = openjson(&args[0], path_str.as_deref())?;
    let json_rows: Vec<JsonValue> = rows
        .into_iter()
        .map(|r| {
            let mut m = Map::new();
            m.insert("key".into(), sql_value_to_json(&r.key));
            m.insert("value".into(), sql_value_to_json(&r.value));
            m.insert("type".into(), JsonValue::from(r.json_type));
            JsonValue::Object(m)
        })
        .collect();
    Ok(SqlValue::String(serde_json::to_string(&json_rows)?))
}

fn fn_iif(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("IIF", args, 3)?;
    let cond = SqlBool::from_sql_value(&args[0])?;
    if cond.is_true() {
        Ok(args[1].clone())
    } else {
        Ok(args[2].clone())
    }
}

fn fn_choose(args: &[SqlValue]) -> CasResult<SqlValue> {
    if args.len() < 2 {
        return Err(CasError::Sql {
            number: 174,
            message: "The CHOOSE function requires at least 2 arguments.".to_string(),
        });
    }
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    let idx = args[0].to_i64()?;
    if idx < 1 || (idx as usize) >= args.len() {
        return Ok(SqlValue::Null);
    }
    Ok(args[idx as usize].clone())
}

fn fn_isnull(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ISNULL", args, 2)?;
    if args[0].is_null() {
        Ok(args[1].clone())
    } else {
        Ok(args[0].clone())
    }
}

fn fn_coalesce(args: &[SqlValue]) -> CasResult<SqlValue> {
    if args.is_empty() {
        return Err(CasError::Sql {
            number: 174,
            message: "The COALESCE function requires at least 1 argument.".to_string(),
        });
    }
    for arg in args {
        if !arg.is_null() {
            return Ok(arg.clone());
        }
    }
    Ok(SqlValue::Null)
}

fn fn_nullif(args: &[SqlValue], ctx: &FuncContext) -> CasResult<SqlValue> {
    expect_args("NULLIF", args, 2)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    if !args[1].is_null() && sql_eq(&args[0], &args[1], ctx.collation)?.is_true() {
        Ok(SqlValue::Null)
    } else {
        Ok(args[0].clone())
    }
}

fn fn_isnumeric(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("ISNUMERIC", args, 1)?;
    let ok = match &args[0] {
        SqlValue::Null => false,
        SqlValue::Bool(_)
        | SqlValue::I8(_)
        | SqlValue::I16(_)
        | SqlValue::I32(_)
        | SqlValue::I64(_)
        | SqlValue::F32(_)
        | SqlValue::F64(_)
        | SqlValue::Decimal { .. } => true,
        SqlValue::String(s) => {
            let trimmed = s.trim();
            !trimmed.is_empty()
                && (SqlDecimal::parse(trimmed).is_ok() || trimmed.parse::<f64>().is_ok())
        }
        _ => false,
    };
    Ok(SqlValue::I32(if ok { 1 } else { 0 }))
}

/// Checks whether an XML snippet has well-formed nested tags.
pub fn xml_is_well_formed(xml: &str) -> bool {
    let trimmed = xml.trim();
    !trimmed.is_empty() && trimmed.starts_with('<') && is_basic_xml_well_formed(trimmed)
}

/// Minimal XML node representation for basic XPath value extraction.
#[derive(Debug, Clone)]
struct XmlNode {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn text_content(&self) -> String {
        if self.children.is_empty() {
            return self.text.clone();
        }
        let mut out = self.text.clone();
        for c in &self.children {
            out.push_str(&c.text_content());
        }
        out
    }
}

fn parse_simple_xml(xml: &str) -> CasResult<XmlNode> {
    let trimmed = xml.trim();
    if !xml_is_well_formed(trimmed) {
        return Err(CasError::Sql {
            number: 9400,
            message: "XML parsing failed: malformed XML.".to_string(),
        });
    }
    let mut pos = 0;
    let bytes = trimmed.as_bytes();
    // Skip XML declaration / comments before root
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if trimmed[pos..].starts_with("<?") {
            if let Some(end) = trimmed[pos + 2..].find("?>") {
                pos += 2 + end + 2;
                continue;
            }
        }
        if trimmed[pos..].starts_with("<!--") {
            if let Some(end) = trimmed[pos + 4..].find("-->") {
                pos += 4 + end + 3;
                continue;
            }
        }
        break;
    }
    parse_xml_element(trimmed, &mut pos)
}

fn parse_xml_element(xml: &str, pos: &mut usize) -> CasResult<XmlNode> {
    let bytes = xml.as_bytes();
    if *pos >= bytes.len() || bytes[*pos] != b'<' {
        return Err(CasError::Sql {
            number: 9400,
            message: "Expected '<' in XML.".to_string(),
        });
    }
    let close_rel = xml[*pos + 1..].find('>').ok_or_else(|| CasError::Sql {
        number: 9400,
        message: "Unclosed XML tag.".to_string(),
    })?;
    let header = xml[*pos + 1..*pos + 1 + close_rel].trim();
    *pos += close_rel + 2;

    let self_closing = header.ends_with('/');
    let header_clean = if self_closing {
        header.trim_end_matches('/').trim()
    } else {
        header
    };

    let (name, attrs) = parse_tag_header(header_clean);
    let mut node = XmlNode {
        name,
        attrs,
        text: String::new(),
        children: Vec::new(),
    };
    if self_closing {
        return Ok(node);
    }

    while *pos < bytes.len() {
        if bytes[*pos] == b'<' {
            if xml[*pos..].starts_with("<!--") {
                if let Some(end) = xml[*pos + 4..].find("-->") {
                    *pos += 4 + end + 3;
                    continue;
                }
            }
            if xml[*pos..].starts_with("<![CDATA[") {
                if let Some(end) = xml[*pos + 9..].find("]]>") {
                    node.text.push_str(&xml[*pos + 9..*pos + 9 + end]);
                    *pos += 9 + end + 3;
                    continue;
                }
            }
            if xml[*pos..].starts_with("</") {
                let end_rel = xml[*pos + 2..].find('>').ok_or_else(|| CasError::Sql {
                    number: 9400,
                    message: "Unclosed XML end tag.".to_string(),
                })?;
                *pos += 2 + end_rel + 1;
                return Ok(node);
            }
            let child = parse_xml_element(xml, pos)?;
            node.children.push(child);
        } else {
            let next_lt = xml[*pos..].find('<').unwrap_or(xml.len() - *pos);
            node.text.push_str(&xml[*pos..*pos + next_lt]);
            *pos += next_lt;
        }
    }
    Ok(node)
}

fn parse_tag_header(header: &str) -> (String, Vec<(String, String)>) {
    let mut parts = header.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("").to_string();
    let rest = parts.next().unwrap_or("").trim();
    let mut attrs = Vec::new();
    let chars: Vec<char> = rest.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let k_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() {
            i += 1;
        }
        let key: String = chars[k_start..i].iter().collect();
        while i < chars.len() && (chars[i].is_whitespace() || chars[i] == '=') {
            i += 1;
        }
        if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
            let quote = chars[i];
            i += 1;
            let v_start = i;
            while i < chars.len() && chars[i] != quote {
                i += 1;
            }
            let val: String = chars[v_start..i].iter().collect();
            if i < chars.len() {
                i += 1;
            }
            if !key.is_empty() {
                attrs.push((key, val));
            }
        }
    }
    (name, attrs)
}

/// Extracts a scalar string value from XML using a basic XPath expression
/// (e.g., `/root/item`, `/root/item[2]`, `/root/item/@id`, `//item`).
pub fn xml_value(xml: &str, xpath: &str) -> CasResult<SqlValue> {
    let root = parse_simple_xml(xml)?;
    let path = xpath.trim();
    if path.is_empty() {
        return Ok(SqlValue::Null);
    }

    // Descendant search //tag
    if let Some(target) = path.strip_prefix("//") {
        let found = find_descendant(&root, target);
        return Ok(match found {
            Some(s) => SqlValue::String(s),
            None => SqlValue::Null,
        });
    }

    let trimmed = path.trim_start_matches('/');
    let steps: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    if steps.is_empty() {
        return Ok(SqlValue::String(root.text_content()));
    }

    let (first_tag, first_idx) = parse_xpath_step(steps[0]);
    if first_tag != root.name || first_idx != 1 {
        return Ok(SqlValue::Null);
    }
    let mut cur = &root;
    for &step in &steps[1..] {
        if let Some(attr_name) = step.strip_prefix('@') {
            return Ok(match cur.attrs.iter().find(|(k, _)| k == attr_name) {
                Some((_, v)) => SqlValue::String(v.clone()),
                None => SqlValue::Null,
            });
        }
        let (tag, idx1) = parse_xpath_step(step);
        let matching: Vec<&XmlNode> = cur.children.iter().filter(|c| c.name == tag).collect();
        match matching.get(idx1.saturating_sub(1)) {
            Some(next) => cur = next,
            None => return Ok(SqlValue::Null),
        }
    }
    Ok(SqlValue::String(cur.text_content()))
}

/// Checks whether a basic XPath expression matches at least one node/attribute in XML.
pub fn xml_exist(xml: &str, xpath: &str) -> CasResult<bool> {
    Ok(!xml_value(xml, xpath)?.is_null())
}

fn parse_xpath_step(step: &str) -> (&str, usize) {
    if let Some(open) = step.find('[') {
        if let Some(rel_close) = step[open + 1..].find(']') {
            let tag = &step[..open];
            let idx = step[open + 1..open + 1 + rel_close]
                .trim()
                .parse::<usize>()
                .unwrap_or(1);
            return (tag, idx.max(1));
        }
    }
    (step, 1)
}

fn find_descendant(node: &XmlNode, target: &str) -> Option<String> {
    if let Some((tag, attr)) = target.split_once("/@") {
        if node.name == tag {
            if let Some((_, v)) = node.attrs.iter().find(|(k, _)| k == attr) {
                return Some(v.clone());
            }
        }
    } else if node.name == target {
        return Some(node.text_content());
    }
    for c in &node.children {
        if let Some(found) = find_descendant(c, target) {
            return Some(found);
        }
    }
    None
}

fn fn_xml_is_well_formed(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("XML_IS_WELL_FORMED", args, 1)?;
    if args[0].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(if xml_is_well_formed(&args[0].to_string_repr()) {
        1
    } else {
        0
    }))
}

fn fn_xml_value(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("XML_VALUE", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    xml_value(&args[0].to_string_repr(), &args[1].to_string_repr())
}

fn fn_xml_exist(args: &[SqlValue]) -> CasResult<SqlValue> {
    expect_args("XML_EXIST", args, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::I32(
        if xml_exist(&args[0].to_string_repr(), &args[1].to_string_repr())? {
            1
        } else {
            0
        },
    ))
}
