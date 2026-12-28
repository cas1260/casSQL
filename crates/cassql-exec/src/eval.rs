use crate::{procedural, query, CteMap, Engine, ResultSet, SessionState};
use cassql_catalog::CatalogManager;
use cassql_core::{CasError, CasResult};
use cassql_funcs::{eval_function, FuncContext};
use cassql_sql_lexer::{tokenize_spanned, Token};
use cassql_sql_parser::{
    AssignOp, BinOp, DataType, Expr, FunctionArg, Literal, MaxOrLen, ObjectName, Quantifier,
    UnaryOp,
};
use cassql_storage::encode_sql_value;
use cassql_types::{
    cast, convert, sql_cmp, sql_eq, sql_ge, sql_gt, sql_le, sql_lt, sql_ne, try_cast, try_convert,
    Collation, SqlBool, SqlType, SqlValue,
};
use std::cmp::Ordering;
use std::collections::HashMap;

// QRY: cache de subconsultas NAO correlacionadas dentro de uma mesma consulta de nivel 0
// (`x IN (SELECT ..)`, `(SELECT MAX(..))`, EXISTS sem referencia ao externo). Sem isso a subconsulta
// roda uma vez por linha externa (O(n^2)). ponytail: vale so durante a consulta mais externa (a
// guarda limpa no fim); mudar variaveis dentro da mesma consulta nao invalida o cache.
#[derive(Clone, Copy, PartialEq)]
enum SubqKind {
    Int,
    Str,
}

pub(crate) struct SubqResult {
    pub rs: ResultSet,
    index: Option<(SubqKind, std::collections::HashSet<Vec<u8>>)>,
    has_null: bool,
}

struct SubqEntry {
    query: cassql_sql_parser::Query,
    result: Option<std::rc::Rc<SubqResult>>,
}

#[derive(Default)]
struct SubqCache {
    depth: usize,
    map: HashMap<usize, SubqEntry>,
}

thread_local! {
    static SUBQ_CACHE: std::cell::RefCell<SubqCache> = std::cell::RefCell::new(SubqCache::default());
}

/// Guarda de escopo: o cache vive enquanto existir ao menos uma consulta em andamento nesta thread.
pub struct SubqScope;

impl SubqScope {
    pub fn enter() -> Self {
        SUBQ_CACHE.with(|c| c.borrow_mut().depth += 1);
        SubqScope
    }

    pub fn invalidate() {
        SUBQ_CACHE.with(|c| c.borrow_mut().map.clear());
    }
}

impl Drop for SubqScope {
    fn drop(&mut self) {
        SUBQ_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            c.depth = c.depth.saturating_sub(1);
            if c.depth == 0 {
                c.map.clear();
            }
        });
    }
}

fn build_subq_result(rs: ResultSet, collation: Collation) -> SubqResult {
    let has_null = rs.rows.iter().any(|r| r.first().is_none_or(|v| v.is_null()));
    let mut kind: Option<SubqKind> = None;
    let mut uniform = !rs.rows.is_empty();
    for r in &rs.rows {
        let k = match r.first() {
            Some(SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_)) => Some(SubqKind::Int),
            Some(SqlValue::String(_)) => Some(SubqKind::Str),
            Some(SqlValue::Null) => continue,
            _ => None,
        };
        match (kind, k) {
            (_, None) => {
                uniform = false;
                break;
            }
            (None, k) => kind = k,
            (Some(a), Some(b)) if a != b => {
                uniform = false;
                break;
            }
            _ => {}
        }
    }
    let index = match (uniform, kind) {
        (true, Some(k)) => {
            let set = rs
                .rows
                .iter()
                .filter_map(|r| r.first())
                .filter(|v| !v.is_null())
                .map(|v| sql_value_group_key(std::slice::from_ref(v), collation))
                .collect();
            Some((k, set))
        }
        _ => None,
    };
    SubqResult { rs, index, has_null }
}

/// Executa uma subconsulta de expressao reaproveitando o resultado quando ela nao depende da linha externa.
pub(crate) fn run_subquery(
    engine: &Engine,
    session: &mut SessionState,
    subquery: &cassql_sql_parser::Query,
    ctes: &CteMap,
    row: &RowContext<'_>,
) -> CasResult<std::rc::Rc<SubqResult>> {
    let collation = session.collation;
    let ptr = subquery as *const cassql_sql_parser::Query as usize;
    let (active, known) = SUBQ_CACHE.with(|c| {
        let c = c.borrow();
        let known = match c.map.get(&ptr) {
            Some(e) if e.query == *subquery => Some(e.result.clone()),
            _ => None,
        };
        (c.depth > 0, known)
    });
    match known {
        Some(Some(r)) => return Ok(r),
        Some(None) => {} // correlacionada: executa por linha
        None if active => {
            // tenta sem o contexto externo; falhar (207 etc.) indica correlacao -> marca e cai no caminho normal
            let attempt = match query::execute_query_with_outer(engine, session, subquery, ctes, None) {
                // Trava que não veio não é correlação: tentar de novo esperaria o prazo outra vez.
                Err(e) if crate::is_wait_error(&e) => return Err(e),
                attempt => attempt,
            };
            let result = attempt.ok().map(|rs| std::rc::Rc::new(build_subq_result(rs, collation)));
            SUBQ_CACHE.with(|c| {
                c.borrow_mut().map.insert(
                    ptr,
                    SubqEntry {
                        query: subquery.clone(),
                        result: result.clone(),
                    },
                );
            });
            if let Some(r) = result {
                return Ok(r);
            }
        }
        None => {}
    }
    let rs = query::execute_query_with_outer(engine, session, subquery, ctes, Some(row))?;
    Ok(std::rc::Rc::new(SubqResult {
        rs,
        index: None,
        has_null: false,
    }))
}

/// Column metadata binding inside an evaluated row.
#[derive(Debug, Clone)]
pub struct ColumnBinding {
    pub table_alias: Option<String>,
    pub column_name: String,
}

/// Row context passed to the expression evaluator, with optional outer scope for correlated subqueries / APPLY.
#[derive(Debug, Clone)]
pub struct RowContext<'a> {
    pub columns: Vec<ColumnBinding>,
    pub values: Vec<SqlValue>,
    pub outer: Option<&'a RowContext<'a>>,
}

impl<'a> RowContext<'a> {
    pub fn empty() -> Self {
        Self {
            columns: Vec::new(),
            values: Vec::new(),
            outer: None,
        }
    }

    pub fn with_outer(outer: &'a RowContext<'a>) -> Self {
        Self {
            columns: Vec::new(),
            values: Vec::new(),
            outer: Some(outer),
        }
    }

    /// QRY: coluna sem qualificador que existe em duas tabelas/aliases distintos deste nivel (erro 209).
    /// Um nome de projecao (sem alias de tabela) que vem primeiro resolve o ORDER BY e nao e ambiguo.
    pub fn is_ambiguous(&self, name: &str) -> bool {
        let mut first: Option<&str> = None;
        for c in &self.columns {
            if !c.column_name.eq_ignore_ascii_case(name) {
                continue;
            }
            match (&c.table_alias, first) {
                (None, None) => return false,
                (Some(a), None) => first = Some(a.as_str()),
                (Some(a), Some(f)) if !a.eq_ignore_ascii_case(f) => return true,
                _ => {}
            }
        }
        false
    }

    /// QRY: algum binding deste nivel (ou externo) usa `qual` como alias/tabela.
    pub fn has_qualifier(&self, qual: &str) -> bool {
        let here = self.columns.iter().any(|c| match &c.table_alias {
            Some(a) => {
                a.eq_ignore_ascii_case(qual)
                    || a.rsplit_once('.').is_some_and(|(_, s)| s.eq_ignore_ascii_case(qual))
            }
            None => false,
        });
        here || self.outer.is_some_and(|o| o.has_qualifier(qual))
    }

    pub fn resolve_unqualified(&self, name: &str) -> Option<SqlValue> {
        let mut found: Option<usize> = None;
        for (i, c) in self.columns.iter().enumerate() {
            if c.column_name.eq_ignore_ascii_case(name) {
                found = Some(i);
                break;
            }
        }
        if let Some(idx) = found {
            return self.values.get(idx).cloned();
        }
        if let Some(outer) = self.outer {
            return outer.resolve_unqualified(name);
        }
        None
    }

    pub fn resolve_qualified(&self, parts: &[String]) -> Option<SqlValue> {
        if parts.is_empty() {
            return None;
        }
        if parts.len() == 1 {
            return self.resolve_unqualified(&parts[0]);
        }
        let col_name = &parts[parts.len() - 1];
        let tbl_name = &parts[parts.len() - 2];
        for (i, c) in self.columns.iter().enumerate() {
            if c.column_name.eq_ignore_ascii_case(col_name) {
                if let Some(ref alias) = c.table_alias {
                    if alias.eq_ignore_ascii_case(tbl_name) {
                        return self.values.get(i).cloned();
                    }
                    // Also allow matching unqualified table name if alias is `schema.table`
                    if let Some((_, short)) = alias.rsplit_once('.') {
                        if short.eq_ignore_ascii_case(tbl_name) {
                            return self.values.get(i).cloned();
                        }
                    }
                }
            }
        }
        if let Some(outer) = self.outer {
            return outer.resolve_qualified(parts);
        }
        None
    }
}

/// Converts a parser AST `DataType` into a runtime `cassql_types::SqlType`.
pub fn data_type_to_sql_type(dt: &DataType) -> SqlType {
    match dt {
        DataType::Bit => SqlType::Bit,
        DataType::TinyInt => SqlType::TinyInt,
        DataType::SmallInt => SqlType::SmallInt,
        DataType::Int => SqlType::Int,
        DataType::BigInt => SqlType::BigInt,
        DataType::Decimal(p, s) => SqlType::Decimal {
            precision: p.unwrap_or(18),
            scale: s.unwrap_or(0),
        },
        DataType::Numeric(p, s) => SqlType::Numeric {
            precision: p.unwrap_or(18),
            scale: s.unwrap_or(0),
        },
        DataType::Money => SqlType::Money,
        DataType::SmallMoney => SqlType::SmallMoney,
        DataType::Float(n) => SqlType::Float { n: n.unwrap_or(53) },
        DataType::Real => SqlType::Real,
        DataType::Char(n) => SqlType::Char { len: n.unwrap_or(1) },
        DataType::Varchar(m) => SqlType::VarChar {
            max: match m {
                Some(MaxOrLen::Len(n)) => Some(*n),
                Some(MaxOrLen::Max) => None,
                None => Some(1),
            },
        },
        DataType::NChar(n) => SqlType::NChar { len: n.unwrap_or(1) },
        DataType::NVarchar(m) => SqlType::NVarChar {
            max: match m {
                Some(MaxOrLen::Len(n)) => Some(*n),
                Some(MaxOrLen::Max) => None,
                None => Some(1),
            },
        },
        DataType::Binary(n) => SqlType::Binary { len: n.unwrap_or(1) },
        DataType::VarBinary(m) => SqlType::VarBinary {
            max: match m {
                Some(MaxOrLen::Len(n)) => Some(*n),
                Some(MaxOrLen::Max) => None,
                None => Some(1),
            },
        },
        DataType::Text => SqlType::VarChar { max: None },
        DataType::NText => SqlType::NVarChar { max: None },
        DataType::Image => SqlType::VarBinary { max: None },
        DataType::Date => SqlType::Date,
        DataType::Time(s) => SqlType::Time {
            scale: s.unwrap_or(7),
        },
        DataType::DateTime => SqlType::DateTime,
        DataType::DateTime2(s) => SqlType::DateTime2 {
            scale: s.unwrap_or(7),
        },
        DataType::SmallDateTime => SqlType::SmallDateTime,
        DataType::DateTimeOffset(s) => SqlType::DateTimeOffset {
            scale: s.unwrap_or(7),
        },
        DataType::UniqueIdentifier => SqlType::UniqueIdentifier,
        DataType::Xml => SqlType::Xml,
        DataType::SqlVariant => SqlType::SqlVariant,
        DataType::RowVersion | DataType::Timestamp => SqlType::RowVersion,
        DataType::Custom(name) => parse_sql_type_str(name.name()), // P3: json / vector(n)
    }
}

/// Tipo de destino de um `CAST`/`CONVERT` ao serializar a expressão (`DEFAULT`, `CHECK`, coluna computada): sem tamanho
/// vale 30 no SQL Server (`varchar`/`nvarchar`/`char`/`nchar`/`binary`/`varbinary`). `data_type_to_string` escreve
/// `varchar(max)` para `varchar` sem tamanho (a regra da coluna), e a expressão guardada passava a avaliar com `max`.
fn cast_type_to_string(dt: &DataType) -> String {
    match dt {
        DataType::Varchar(None) => "varchar(30)".into(),
        DataType::NVarchar(None) => "nvarchar(30)".into(),
        DataType::Char(None) => "char(30)".into(),
        DataType::NChar(None) => "nchar(30)".into(),
        DataType::Binary(None) => "binary(30)".into(),
        DataType::VarBinary(None) => "varbinary(30)".into(),
        other => data_type_to_string(other),
    }
}

/// Formats an AST `DataType` into its SQL declaration string for catalog storage.
pub fn data_type_to_string(dt: &DataType) -> String {
    match dt {
        DataType::Bit => "bit".into(),
        DataType::TinyInt => "tinyint".into(),
        DataType::SmallInt => "smallint".into(),
        DataType::Int => "int".into(),
        DataType::BigInt => "bigint".into(),
        DataType::Decimal(p, s) => match (p, s) {
            (Some(p), Some(s)) => format!("decimal({},{})", p, s),
            (Some(p), None) => format!("decimal({},0)", p),
            _ => "decimal(18,0)".into(),
        },
        DataType::Numeric(p, s) => match (p, s) {
            (Some(p), Some(s)) => format!("numeric({},{})", p, s),
            (Some(p), None) => format!("numeric({},0)", p),
            _ => "numeric(18,0)".into(),
        },
        DataType::Money => "money".into(),
        DataType::SmallMoney => "smallmoney".into(),
        DataType::Float(Some(n)) => format!("float({})", n),
        DataType::Float(None) => "float".into(),
        DataType::Real => "real".into(),
        DataType::Char(Some(n)) => format!("char({})", n),
        DataType::Char(None) => "char(1)".into(),
        DataType::Varchar(Some(MaxOrLen::Len(n))) => format!("varchar({})", n),
        DataType::Varchar(Some(MaxOrLen::Max)) => "varchar(max)".into(),
        DataType::Varchar(None) => "varchar(max)".into(),
        DataType::NChar(Some(n)) => format!("nchar({})", n),
        DataType::NChar(None) => "nchar(1)".into(),
        DataType::NVarchar(Some(MaxOrLen::Len(n))) => format!("nvarchar({})", n),
        DataType::NVarchar(Some(MaxOrLen::Max)) => "nvarchar(max)".into(),
        DataType::NVarchar(None) => "nvarchar(max)".into(),
        DataType::Binary(Some(n)) => format!("binary({})", n),
        DataType::Binary(None) => "binary(1)".into(),
        DataType::VarBinary(Some(MaxOrLen::Len(n))) => format!("varbinary({})", n),
        DataType::VarBinary(Some(MaxOrLen::Max)) => "varbinary(max)".into(),
        DataType::VarBinary(None) => "varbinary(max)".into(),
        DataType::Text => "text".into(),
        DataType::NText => "ntext".into(),
        DataType::Image => "image".into(),
        DataType::Date => "date".into(),
        DataType::Time(Some(s)) => format!("time({})", s),
        DataType::Time(None) => "time(7)".into(),
        DataType::DateTime => "datetime".into(),
        DataType::DateTime2(Some(s)) => format!("datetime2({})", s),
        DataType::DateTime2(None) => "datetime2(7)".into(),
        DataType::SmallDateTime => "smalldatetime".into(),
        DataType::DateTimeOffset(Some(s)) => format!("datetimeoffset({})", s),
        DataType::DateTimeOffset(None) => "datetimeoffset(7)".into(),
        DataType::UniqueIdentifier => "uniqueidentifier".into(),
        DataType::Xml => "xml".into(),
        DataType::SqlVariant => "sql_variant".into(),
        DataType::RowVersion => "rowversion".into(),
        DataType::Timestamp => "timestamp".into(),
        DataType::Custom(obj) => obj.full_name(),
    }
}

/// Parses a catalog `type_name` string like `"decimal(10,2)"` or `"nvarchar(100)"` into `SqlType`.
pub fn parse_sql_type_str(type_name: &str) -> SqlType {
    let trimmed = type_name.trim().to_ascii_lowercase();
    let (base, params) = match trimmed.find('(') {
        Some(idx) => (
            trimmed[..idx].trim(),
            Some(trimmed[idx + 1..].trim_end_matches(')').trim()),
        ),
        None => (trimmed.as_str(), None),
    };
    match base {
        "bit" => SqlType::Bit,
        "tinyint" => SqlType::TinyInt,
        "smallint" => SqlType::SmallInt,
        "int" | "integer" => SqlType::Int,
        "bigint" => SqlType::BigInt,
        "decimal" | "dec" => {
            let (p, s) = parse_ps(params);
            SqlType::Decimal { precision: p, scale: s }
        }
        "numeric" => {
            let (p, s) = parse_ps(params);
            SqlType::Numeric { precision: p, scale: s }
        }
        "money" => SqlType::Money,
        "smallmoney" => SqlType::SmallMoney,
        "float" => SqlType::Float {
            n: params.and_then(|p| p.parse().ok()).unwrap_or(53),
        },
        "real" => SqlType::Real,
        "char" => SqlType::Char {
            len: params.and_then(|p| p.parse().ok()).unwrap_or(1),
        },
        "varchar" | "text" => SqlType::VarChar {
            max: match params {
                Some("max") | None => None,
                Some(n) => n.parse().ok(),
            },
        },
        "nchar" => SqlType::NChar {
            len: params.and_then(|p| p.parse().ok()).unwrap_or(1),
        },
        "nvarchar" | "ntext" => SqlType::NVarChar {
            max: match params {
                Some("max") | None => None,
                Some(n) => n.parse().ok(),
            },
        },
        "binary" => SqlType::Binary {
            len: params.and_then(|p| p.parse().ok()).unwrap_or(1),
        },
        "varbinary" | "image" => SqlType::VarBinary {
            max: match params {
                Some("max") | None => None,
                Some(n) => n.parse().ok(),
            },
        },
        "date" => SqlType::Date,
        "time" => SqlType::Time {
            scale: params.and_then(|p| p.parse().ok()).unwrap_or(7),
        },
        "datetime" => SqlType::DateTime,
        "datetime2" => SqlType::DateTime2 {
            scale: params.and_then(|p| p.parse().ok()).unwrap_or(7),
        },
        "smalldatetime" => SqlType::SmallDateTime,
        "datetimeoffset" => SqlType::DateTimeOffset {
            scale: params.and_then(|p| p.parse().ok()).unwrap_or(7),
        },
        "uniqueidentifier" => SqlType::UniqueIdentifier,
        "xml" => SqlType::Xml,
        "rowversion" | "timestamp" => SqlType::RowVersion,
        // SQL Server 2025: tipos nativos; a camada de rede troca por texto para quem nao negociou o recurso.
        "json" => SqlType::Json,
        "vector" => SqlType::Vector {
            dims: params.and_then(|p| p.split(',').next()).and_then(|p| p.trim().parse().ok()).unwrap_or(0),
        },
        _ => SqlType::from_name(base).unwrap_or(SqlType::NVarChar { max: None }),
    }
}

/// P3: valida/normaliza um valor destinado a `json` ou `vector(n)` (tipo pelo nome no catalogo/DECLARE/CAST).
/// json: objeto ou array JSON (erro 13609). vector(n): array JSON de n numeros (13670 / 42204), devolvido
/// no formato de texto do SQL Server (`[1.0000000e+000,...]`). Outros tipos passam intactos.
pub(crate) fn check_native_type(type_name: &str, v: SqlValue) -> CasResult<SqlValue> {
    let t = type_name.trim().to_ascii_lowercase();
    if v.is_null() || !(t == "json" || t.starts_with("vector(")) {
        return Ok(v);
    }
    if t == "json" {
        let s = v.to_string_repr();
        return match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(j) if j.is_object() || j.is_array() => Ok(SqlValue::String(s)),
            _ => Err(CasError::Sql { number: 13609, message: "JSON text is not properly formatted.".into() }),
        };
    }
    let n: usize = t[7..].trim_end_matches(')').split(',').next().unwrap_or("").trim().parse().unwrap_or(0);
    cassql_types::convert::convert_to_vector(&v, Some(n))
}

fn parse_vector_text(v: &SqlValue) -> CasResult<Vec<f32>> {
    match cassql_types::convert::convert_to_vector(v, None)? {
        SqlValue::Vector(vals) => Ok(vals),
        _ => Ok(Vec::new()),
    }
}

/// P3: `VECTOR_DISTANCE('cosine'|'euclidean'|'dot', a, b)` sobre a representacao JSON do vector.
fn vector_distance(args: &[SqlValue]) -> CasResult<SqlValue> {
    if args.len() != 3 {
        return Err(CasError::Sql { number: 174, message: "The vector_distance function requires 3 argument(s).".into() });
    }
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let a = parse_vector_text(&args[1])?;
    let b = parse_vector_text(&args[2])?;
    if a.len() != b.len() {
        return Err(CasError::Sql {
            number: 42204,
            message: format!("The vector dimensions {} and {} do not match.", a.len(), b.len()),
        });
    }
    let dot: f64 = a.iter().zip(&b).map(|(x, y)| *x as f64 * *y as f64).sum();
    let sq = |v: &[f32]| v.iter().map(|x| *x as f64 * *x as f64).sum::<f64>();
    let metric = args[0].to_string_repr().trim().to_ascii_lowercase();
    let d = match metric.as_str() {
        "cosine" => (1.0 - dot / (sq(&a) * sq(&b)).sqrt()).max(0.0),
        "euclidean" => a.iter().zip(&b).map(|(x, y)| (*x as f64 - *y as f64).powi(2)).sum::<f64>().sqrt(),
        "dot" => -dot,
        _ => {
            return Err(CasError::Sql {
                number: 42201,
                message: format!("The distance metric '{}' is not supported by vector_distance.", metric),
            })
        }
    };
    Ok(SqlValue::F64(d))
}

/// `VECTOR_NORM(v, norm)` / `VECTOR_NORMALIZE(v, norm)` / `VECTORPROPERTY(v, prop)` (SQL Server 2025).
fn vector_scalar(upper: &str, args: &[SqlValue]) -> CasResult<SqlValue> {
    if args.len() != 2 {
        return Err(CasError::Sql { number: 174, message: format!("The {} function requires 2 argument(s).", upper.to_ascii_lowercase()) });
    }
    if args.iter().any(|a| a.is_null()) {
        return Ok(SqlValue::Null);
    }
    let v = parse_vector_text(&args[0])?;
    let opt = args[1].to_string_repr();
    if upper == "VECTORPROPERTY" {
        // ponytail: propriedade desconhecida devolve NULL, como os demais *PROPERTY.
        return Ok(match opt.trim().to_ascii_lowercase().as_str() {
            "dimensions" => SqlValue::I32(v.len() as i32),
            "basetype" => SqlValue::String("float32".into()),
            _ => SqlValue::Null,
        });
    }
    let abs = v.iter().map(|x| (*x as f64).abs());
    let norm = match opt.trim().to_ascii_lowercase().as_str() {
        "norm1" => abs.sum(),
        "norm2" => abs.map(|x| x * x).sum::<f64>().sqrt(),
        "norminf" => abs.fold(0.0, f64::max),
        _ => {
            return Err(CasError::Sql {
                number: 42210,
                message: format!("The requested norm function '{}' is not supported by vector_norm/vector_normalize. Provide a valid norm function.", opt),
            })
        }
    };
    if upper == "VECTOR_NORM" {
        return Ok(SqlValue::F64(norm));
    }
    // ponytail: vetor nulo (norma 0) não tem direção; a documentação é omissa, devolvemos NULL.
    if norm == 0.0 {
        return Ok(SqlValue::Null);
    }
    Ok(SqlValue::Vector(v.iter().map(|x| (*x as f64 / norm) as f32).collect()))
}

fn parse_ps(params: Option<&str>) -> (u8, u8) {
    if let Some(pstr) = params {
        let mut it = pstr.split(',');
        let p = it.next().and_then(|s| s.trim().parse().ok()).unwrap_or(18);
        let s = it.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        (p, s)
    } else {
        (18, 0)
    }
}

/// Converts a `SqlType` to a catalog display string (used by `SELECT ... INTO`).
pub fn sql_type_to_string(st: &SqlType) -> String {
    match st {
        SqlType::Bit => "bit".into(),
        SqlType::TinyInt => "tinyint".into(),
        SqlType::SmallInt => "smallint".into(),
        SqlType::Int => "int".into(),
        SqlType::BigInt => "bigint".into(),
        SqlType::Decimal { precision, scale } => format!("decimal({},{})", precision, scale),
        SqlType::Numeric { precision, scale } => format!("numeric({},{})", precision, scale),
        SqlType::Money => "money".into(),
        SqlType::SmallMoney => "smallmoney".into(),
        SqlType::Float { n } => format!("float({})", n),
        SqlType::Real => "real".into(),
        SqlType::Char { len } => format!("char({})", len),
        SqlType::VarChar { max: Some(n) } => format!("varchar({})", n),
        SqlType::VarChar { max: None } => "varchar(max)".into(),
        SqlType::NChar { len } => format!("nchar({})", len),
        SqlType::NVarChar { max: Some(n) } => format!("nvarchar({})", n),
        SqlType::NVarChar { max: None } => "nvarchar(max)".into(),
        SqlType::Binary { len } => format!("binary({})", len),
        SqlType::VarBinary { max: Some(n) } => format!("varbinary({})", n),
        SqlType::VarBinary { max: None } => "varbinary(max)".into(),
        SqlType::Date => "date".into(),
        SqlType::Time { scale } => format!("time({})", scale),
        SqlType::DateTime => "datetime".into(),
        SqlType::DateTime2 { scale } => format!("datetime2({})", scale),
        SqlType::SmallDateTime => "smalldatetime".into(),
        SqlType::DateTimeOffset { scale } => format!("datetimeoffset({})", scale),
        SqlType::UniqueIdentifier => "uniqueidentifier".into(),
        SqlType::Xml => "xml".into(),
        SqlType::SqlVariant => "sql_variant".into(),
        SqlType::RowVersion => "rowversion".into(),
        SqlType::Json => "json".into(),
        SqlType::Vector { dims } => format!("vector({})", dims),
    }
}

/// Serializes an AST `Expr` back to valid T-SQL text (for persisting CHECK/DEFAULT/computed expressions).
pub fn expr_to_sql(expr: &Expr) -> String {
    match expr {
        Expr::Literal(lit) => match lit {
            Literal::Null => "NULL".into(),
            Literal::Int(v) => v.to_string(),
            Literal::Float(v) => v.to_string(),
            Literal::Decimal(s) => s.clone(),
            Literal::String(s) => format!("'{}'", s.replace('\'', "''")),
            Literal::NString(s) => format!("N'{}'", s.replace('\'', "''")),
            Literal::Hex(b) => format!("0x{}", hex_encode(b)),
            Literal::Bool(b) => if *b { "1".into() } else { "0".into() },
        },
        Expr::Identifier(id) => format!("[{}]", id),
        Expr::CompoundIdentifier(parts) => parts
            .iter()
            .map(|p| format!("[{}]", p))
            .collect::<Vec<_>>()
            .join("."),
        Expr::Variable(v) => v.clone(),
        Expr::Star => "*".into(),
        Expr::QualifiedStar(parts) => format!("{}.*", parts.join(".")),
        Expr::Unary { op, expr } => {
            let op_s = match op {
                UnaryOp::Plus => "+",
                UnaryOp::Minus => "-",
                UnaryOp::Not => "NOT ",
                UnaryOp::BitNot => "~",
            };
            format!("({}{})", op_s, expr_to_sql(expr))
        }
        Expr::Binary { left, op, right } => {
            let op_s = match op {
                BinOp::Or => "OR",
                BinOp::And => "AND",
                BinOp::Eq => "=",
                BinOp::Ne => "<>",
                BinOp::Lt => "<",
                BinOp::Gt => ">",
                BinOp::Le => "<=",
                BinOp::Ge => ">=",
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                BinOp::Mod => "%",
                BinOp::BitAnd => "&",
                BinOp::BitOr => "|",
                BinOp::BitXor => "^",
                BinOp::Concat => "||",
            };
            format!("({} {} {})", expr_to_sql(left), op_s, expr_to_sql(right))
        }
        Expr::IsNull { expr, negated } => {
            if *negated {
                format!("({} IS NOT NULL)", expr_to_sql(expr))
            } else {
                format!("({} IS NULL)", expr_to_sql(expr))
            }
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let kw = if *negated {
                "IS NOT DISTINCT FROM"
            } else {
                "IS DISTINCT FROM"
            };
            format!("({} {} {})", expr_to_sql(left), kw, expr_to_sql(right))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let items = list.iter().map(expr_to_sql).collect::<Vec<_>>().join(", ");
            let not = if *negated { "NOT " } else { "" };
            format!("({} {}IN ({}))", expr_to_sql(expr), not, items)
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            format!(
                "({} {}BETWEEN {} AND {})",
                expr_to_sql(expr),
                not,
                expr_to_sql(low),
                expr_to_sql(high)
            )
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => {
            let not = if *negated { "NOT " } else { "" };
            let esc = escape
                .as_ref()
                .map(|e| format!(" ESCAPE {}", expr_to_sql(e)))
                .unwrap_or_default();
            format!(
                "({} {}LIKE {}{})",
                expr_to_sql(expr),
                not,
                expr_to_sql(pattern),
                esc
            )
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            let mut s = String::from("CASE");
            if let Some(op) = operand {
                s.push(' ');
                s.push_str(&expr_to_sql(op));
            }
            for (w, t) in when_clauses {
                s.push_str(&format!(" WHEN {} THEN {}", expr_to_sql(w), expr_to_sql(t)));
            }
            if let Some(el) = else_result {
                s.push_str(&format!(" ELSE {}", expr_to_sql(el)));
            }
            s.push_str(" END");
            s
        }
        Expr::Cast {
            expr,
            data_type,
            try_cast,
        } => {
            let kw = if *try_cast { "TRY_CAST" } else { "CAST" };
            format!(
                "{}({} AS {})",
                kw,
                expr_to_sql(expr),
                cast_type_to_string(data_type)
            )
        }
        Expr::Convert {
            data_type,
            expr,
            style,
            try_convert,
        } => {
            let kw = if *try_convert { "TRY_CONVERT" } else { "CONVERT" };
            if let Some(st) = style {
                format!(
                    "{}({}, {}, {})",
                    kw,
                    cast_type_to_string(data_type),
                    expr_to_sql(expr),
                    expr_to_sql(st)
                )
            } else {
                format!(
                    "{}({}, {})",
                    kw,
                    cast_type_to_string(data_type),
                    expr_to_sql(expr)
                )
            }
        }
        Expr::Function {
            name,
            distinct,
            args,
            ..
        } => {
            let d = if *distinct { "DISTINCT " } else { "" };
            let a = args
                .iter()
                .map(|arg| match arg {
                    FunctionArg::Star => "*".into(),
                    FunctionArg::Expr(e) => expr_to_sql(e),
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({}{})", name.full_name(), d, a)
        }
        Expr::Collate { expr, collation } => {
            format!("({} COLLATE {})", expr_to_sql(expr), collation)
        }
        Expr::Default => "DEFAULT".into(),
        _ => "NULL".into(),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02X}", b));
    }
    s
}

/// Preprocesses T-SQL text before parsing to translate `NEXT VALUE FOR [db.][schema.]seq`
/// into `NEXT_VALUE_FOR('...')` without touching string literals or comments.
pub fn preprocess_sql(sql: &str) -> String {
    let Ok(toks) = tokenize_spanned(sql) else {
        return sql.to_string();
    };
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0;
    while i + 3 < toks.len() {
        let is_next = matches!(&toks[i].token, Token::Next)
            || matches!(&toks[i].token, Token::Ident(s) if s.eq_ignore_ascii_case("NEXT"));
        let is_value =
            matches!(&toks[i + 1].token, Token::Ident(s) if s.eq_ignore_ascii_case("VALUE"));
        let is_for = matches!(&toks[i + 2].token, Token::For);
        if is_next && is_value && is_for {
            let start = toks[i].span.offset;
            let mut j = i + 3;
            let mut parts = Vec::new();
            let mut end = toks[i + 2].span.offset + toks[i + 2].span.len;
            while let Some(st) = toks.get(j) {
                match &st.token {
                    Token::Ident(s) | Token::QuotedIdent(s) => {
                        parts.push(s.clone());
                        end = st.span.offset + st.span.len;
                        j += 1;
                        if matches!(toks.get(j).map(|t| &t.token), Some(Token::Dot)) {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    t if t.keyword_str().is_some() => {
                        parts.push(t.keyword_str().unwrap().to_string());
                        end = st.span.offset + st.span.len;
                        j += 1;
                        if matches!(toks.get(j).map(|t| &t.token), Some(Token::Dot)) {
                            j += 1;
                        } else {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            if !parts.is_empty() {
                let seq_name = parts.join(".");
                replacements.push((
                    start,
                    end,
                    format!("NEXT_VALUE_FOR('{}')", seq_name.replace('\'', "''")),
                ));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    if replacements.is_empty() {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len() + 32);
    let mut cursor = 0;
    for (start, end, repl) in replacements {
        if start >= cursor && end <= sql.len() {
            out.push_str(&sql[cursor..start]);
            out.push_str(&repl);
            cursor = end;
        }
    }
    out.push_str(&sql[cursor..]);
    out
}

fn quote_bracket_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

fn token_ident_text(tok: &Token) -> Option<String> {
    match tok {
        Token::Ident(s) | Token::QuotedIdent(s) => Some(s.clone()),
        t => t.keyword_str().map(ToString::to_string),
    }
}

/// Scans earlier `CREATE TABLE <name> (...)` declarations in the same token stream
/// so single-batch `CREATE TABLE t(...); SELECT * FROM t PIVOT (...)` can resolve column names.
fn find_batch_table_columns(toks: &[cassql_sql_lexer::SpannedToken], before_idx: usize, parts: &[String]) -> Option<Vec<String>> {
    let target_tbl = parts.last()?;
    let target_schema = if parts.len() >= 2 { Some(parts[parts.len() - 2].as_str()) } else { None };
    let mut found: Option<Vec<String>> = None;
    let mut i = 0usize;
    while i + 3 < before_idx {
        if matches!(toks[i].token, Token::Create) && matches!(toks[i + 1].token, Token::Table) {
            let mut j = i + 2;
            let mut name_parts = Vec::new();
            while j < before_idx {
                if let Some(id) = token_ident_text(&toks[j].token) {
                    name_parts.push(id);
                    j += 1;
                    if j < before_idx && matches!(toks[j].token, Token::Dot) {
                        j += 1;
                        continue;
                    }
                }
                break;
            }
            let same_tbl = name_parts
                .last()
                .is_some_and(|n| n.eq_ignore_ascii_case(target_tbl));
            let same_sch = match target_schema {
                Some(ts) => {
                    let ns = if name_parts.len() >= 2 {
                        name_parts[name_parts.len() - 2].as_str()
                    } else {
                        "dbo"
                    };
                    ns.eq_ignore_ascii_case(ts)
                }
                None => true,
            };
            if same_tbl && same_sch && j < before_idx && matches!(toks[j].token, Token::LParen) {
                let mut cols = Vec::new();
                let mut depth = 1i32;
                let mut k = j + 1;
                let mut at_item_start = true;
                while k < before_idx && depth > 0 {
                    match &toks[k].token {
                        Token::LParen => {
                            depth += 1;
                            at_item_start = false;
                        }
                        Token::RParen => {
                            depth -= 1;
                            at_item_start = false;
                        }
                        Token::Comma if depth == 1 => {
                            at_item_start = true;
                        }
                        tok if depth == 1 && at_item_start => {
                            at_item_start = false;
                            let is_table_constraint = matches!(
                                tok,
                                Token::Constraint
                                    | Token::Primary
                                    | Token::Unique
                                    | Token::Foreign
                                    | Token::Check
                                    | Token::Index
                            );
                            if !is_table_constraint {
                                if let Some(col_name) = token_ident_text(tok) {
                                    cols.push(col_name);
                                }
                            }
                        }
                        _ => {
                            at_item_start = false;
                        }
                    }
                    k += 1;
                }
                if !cols.is_empty() {
                    found = Some(cols);
                }
                i = k;
                continue;
            }
        }
        i += 1;
    }
    found
}

fn resolve_pivot_source_columns(
    engine: &Engine,
    session: &SessionState,
    toks: &[cassql_sql_lexer::SpannedToken],
    before_idx: usize,
    parts: &[String],
) -> Option<Vec<String>> {
    if parts.is_empty() {
        return None;
    }
    if parts.len() == 1 {
        let lower = parts[0].to_ascii_lowercase();
        if let Some((meta, _)) = session.temp_tables.get(&lower) {
            let cols: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();
            if !cols.is_empty() {
                return Some(cols);
            }
        }
    }
    {
        let obj = ObjectName::from_parts(parts.to_vec());
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, tbl) = resolve_object_with_synonym(&cat, &session.current_db, &obj);
        if let Some(meta) = cat.get_table_in_db(&db, &schema, &tbl) {
            let cols: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();
            if !cols.is_empty() {
                return Some(cols);
            }
        }
        if let Some(view) = cat.get_view_in_db(&db, &schema, &tbl) {
            if let Ok(stmts) = cassql_sql_parser::parse_sql(&view.definition_sql) {
                if let Some(cassql_sql_parser::Statement::Query(q)) = stmts.into_iter().next() {
                    if let cassql_sql_parser::SetExpr::Select(s) = q.body {
                        let mut cols = Vec::new();
                        let mut ok = true;
                        for it in &s.projection {
                            match it {
                                cassql_sql_parser::SelectItem::Expr { alias: Some(a), .. } => {
                                    cols.push(a.clone());
                                }
                                cassql_sql_parser::SelectItem::Expr {
                                    expr: Expr::Identifier(n),
                                    ..
                                } => cols.push(n.clone()),
                                cassql_sql_parser::SelectItem::Expr {
                                    expr: Expr::CompoundIdentifier(p),
                                    ..
                                } => cols.push(p.last().cloned().unwrap_or_default()),
                                _ => ok = false,
                            }
                        }
                        if ok && !cols.is_empty() {
                            return Some(cols);
                        }
                    }
                }
            }
        }
    }
    find_batch_table_columns(toks, before_idx, parts)
}

/// Catalog-aware T-SQL preprocessor: runs `preprocess_sql` and additionally expands
/// `FROM [db.][schema.]table [AS alias] PIVOT|UNPIVOT (...)` (and `(SELECT * FROM table) PIVOT|UNPIVOT (...)`)
/// into an explicit-column derived table so the parser's PIVOT/UNPIVOT rewrite works on physical tables.
pub fn preprocess_sql_with_catalog(engine: &Engine, session: &SessionState, sql: &str) -> String {
    let base = preprocess_sql(sql);
    if !base.to_ascii_uppercase().contains("PIVOT") {
        return base;
    }
    let Ok(toks) = tokenize_spanned(&base) else {
        return base;
    };

    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i + 1 < toks.len() {
        let is_pivot_kw = matches!(
            &toks[i].token,
            Token::Ident(s) if s.eq_ignore_ascii_case("PIVOT") || s.eq_ignore_ascii_case("UNPIVOT")
        ) && matches!(toks[i + 1].token, Token::LParen);

        if is_pivot_kw && i > 0 {
            // Check if source immediately before PIVOT/UNPIVOT is a parenthesized derived table: `(...) [AS alias | alias]`
            let rp_idx = if matches!(toks[i - 1].token, Token::RParen) {
                Some(i - 1)
            } else if i >= 2
                && token_ident_text(&toks[i - 1].token).is_some()
                && matches!(toks[i - 2].token, Token::RParen)
            {
                Some(i - 2)
            } else if i >= 3
                && token_ident_text(&toks[i - 1].token).is_some()
                && matches!(toks[i - 2].token, Token::As)
                && matches!(toks[i - 3].token, Token::RParen)
            {
                Some(i - 3)
            } else {
                None
            };

            if let Some(rp) = rp_idx {
                // Case B: `(SELECT * FROM tbl ...)` -> expand `*` into explicit column list
                let mut depth = 1i32;
                let mut lp = rp;
                while lp > 0 && depth > 0 {
                    lp -= 1;
                    match toks[lp].token {
                        Token::RParen => depth += 1,
                        Token::LParen => depth -= 1,
                        _ => {}
                    }
                }
                if depth == 0
                    && lp + 4 < rp
                    && matches!(toks[lp + 1].token, Token::Select)
                    && matches!(toks[lp + 2].token, Token::Star)
                    && matches!(toks[lp + 3].token, Token::From)
                {
                    let mut parts = Vec::new();
                    let mut j = lp + 4;
                    while j < rp {
                        if let Some(id) = token_ident_text(&toks[j].token) {
                            parts.push(id);
                            j += 1;
                            if j < rp && matches!(toks[j].token, Token::Dot) {
                                j += 1;
                                if j < rp && matches!(toks[j].token, Token::Dot) {
                                    parts.push(String::new());
                                    j += 1;
                                }
                                continue;
                            }
                        }
                        break;
                    }
                    if let Some(cols) = resolve_pivot_source_columns(engine, session, &toks, lp, &parts) {
                        let col_list = cols
                            .iter()
                            .map(|c| quote_bracket_ident(c))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let star_span = toks[lp + 2].span;
                        replacements.push((
                            star_span.offset,
                            star_span.offset + star_span.len,
                            col_list,
                        ));
                    }
                }
                i += 2;
                continue;
            }

            // Case A: Physical / temp / schema-qualified table immediately before PIVOT/UNPIVOT
            let mut start_idx = i;
            while start_idx > 0 {
                let prev = &toks[start_idx - 1].token;
                if matches!(prev, Token::From | Token::Join | Token::Comma | Token::LParen) {
                    break;
                }
                start_idx -= 1;
            }
            if start_idx < i {
                // Parse object name forward: ident (. ident | .. ident)*
                let mut parts = Vec::new();
                let mut j = start_idx;
                let mut name_end_tok = start_idx;
                while j < i {
                    if let Some(id) = token_ident_text(&toks[j].token) {
                        parts.push(id);
                        name_end_tok = j;
                        j += 1;
                        if j < i && matches!(toks[j].token, Token::Dot) {
                            j += 1;
                            if j < i && matches!(toks[j].token, Token::Dot) {
                                parts.push(String::new());
                                j += 1;
                            }
                            continue;
                        }
                    }
                    break;
                }
                let rem = &toks[j..i];
                let alias_opt: Option<Option<String>> = match rem {
                    [] => Some(None),
                    [a] => token_ident_text(&a.token).map(Some),
                    [as_tok, a] if matches!(as_tok.token, Token::As) => {
                        token_ident_text(&a.token).map(Some)
                    }
                    _ => None,
                };
                if !parts.is_empty() {
                    if let Some(alias_name) = alias_opt {
                        if let Some(cols) =
                            resolve_pivot_source_columns(engine, session, &toks, start_idx, &parts)
                        {
                            let col_list = cols
                                .iter()
                                .map(|c| quote_bracket_ident(c))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let tbl_start = toks[start_idx].span.offset;
                            let tbl_end = toks[name_end_tok].span.offset + toks[name_end_tok].span.len;
                            let full_end = toks[i - 1].span.offset + toks[i - 1].span.len;
                            let orig_tbl = &base[tbl_start..tbl_end];
                            let alias_sql = match alias_name {
                                Some(a) => quote_bracket_ident(&a),
                                None => "__pivot_src".to_string(),
                            };
                            replacements.push((
                                tbl_start,
                                full_end,
                                format!("(SELECT {} FROM {}) AS {}", col_list, orig_tbl, alias_sql),
                            ));
                        }
                    }
                }
            }
        }
        i += 1;
    }

    if replacements.is_empty() {
        return base;
    }
    replacements.sort_by_key(|(s, _, _)| *s);
    let mut out = String::with_capacity(base.len() + 64);
    let mut cursor = 0usize;
    for (start, end, repl) in replacements {
        if start >= cursor && end <= base.len() {
            out.push_str(&base[cursor..start]);
            out.push_str(&repl);
            cursor = end;
        }
    }
    out.push_str(&base[cursor..]);
    out
}

/// Builds a `cassql_funcs::FuncContext` populated from the live `Engine` and `SessionState`.
/// O mapa `ident_current` (só o `IDENT_CURRENT` o lê) fica vazio: preenchê-lo clonava todas as tabelas do banco a cada
/// chamada de função embutida, por linha (301 tabelas, 20 mil linhas com `ABS(n)`: 10 s). Use
/// `build_func_context_for` com o nome da função.
pub fn build_func_context(engine: &Engine, session: &SessionState) -> FuncContext {
    build_func_context_for(engine, session, "")
}

/// Como `build_func_context`, e com o mapa `ident_current` preenchido quando `func` é `IDENT_CURRENT`.
pub fn build_func_context_for(engine: &Engine, session: &SessionState, func: &str) -> FuncContext {
    let mut db_id = 1i32;
    let mut compat_level = cassql_core::version::DEFAULT_COMPATIBILITY_LEVEL;
    let mut ident_current = HashMap::new();
    if let Ok(cat) = engine.catalog.lock() {
        if let Some(db) = cat.get_database(&session.current_db) {
            db_id = db.database_id;
            compat_level = db.compatibility_level;
        }
        if func.eq_ignore_ascii_case("IDENT_CURRENT") {
            for tbl in cat.list_tables_in_db(&session.current_db, None) {
                if let Some(col) = tbl.columns.iter().find(|c| c.is_identity) {
                    if col.identity_has_generated {
                        let full = format!("{}.{}", tbl.schema, tbl.name);
                        ident_current.insert(full, col.identity_current);
                        ident_current.insert(tbl.name.clone(), col.identity_current);
                    }
                }
            }
        }
    }

    FuncContext {
        current_db: session.current_db.clone(),
        db_id,
        spid: session.session_id as i16,
        rowcount: session.last_rowcount,
        error_num: session.last_error,
        trancount: session.trancount as i32,
        scope_identity: session.scope_identity.as_ref().and_then(|v| v.to_i64().ok()),
        last_identity: session.last_identity.as_ref().and_then(|v| v.to_i64().ok()),
        login_name: session.login_name.clone(),
        user_name: crate::sec::user_name(engine, session), // SEC
        host_name: session.host_name.clone(),
        app_name: session.app_name.clone(),
        server_name: "CASSQL".to_string(),
        version: cassql_core::version::banner(env!("CARGO_PKG_VERSION")),
        collation: session.collation,
        ident_current,
        date_first: session.date_first, // TYP:
        date_format: session.date_format.clone(), // TYP:
        data_dir: engine.data_dir.display().to_string(),
        compat_level,
    }
}

/// Evaluates an expression as a SQL 3-valued boolean (`SqlBool`).
pub fn eval_predicate(
    engine: &Engine,
    session: &mut SessionState,
    expr: &Expr,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlBool> {
    let val = eval_expr(engine, session, expr, row, ctes, overrides)?;
    Ok(sql_value_to_bool(&val))
}

/// Evaluates an expression as a Rust `bool` (`true` iff `SqlBool::True`, SQL WHERE/IF semantics).
pub fn eval_bool(
    engine: &Engine,
    session: &mut SessionState,
    expr: &Expr,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<bool> {
    Ok(eval_predicate(engine, session, expr, row, ctes, overrides)? == SqlBool::True)
}

pub fn sql_value_to_bool(val: &SqlValue) -> SqlBool {
    match val {
        SqlValue::Null => SqlBool::Unknown,
        SqlValue::Bool(b) => {
            if *b {
                SqlBool::True
            } else {
                SqlBool::False
            }
        }
        _ => match val.to_bool() {
            Ok(true) => SqlBool::True,
            Ok(false) | Err(_) => SqlBool::False,
        },
    }
}

pub fn sql_bool_to_value(b: SqlBool) -> SqlValue {
    match b {
        SqlBool::True => SqlValue::Bool(true),
        SqlBool::False => SqlValue::Bool(false),
        SqlBool::Unknown => SqlValue::Null,
    }
}

const MAX_EVAL_EXPR_DEPTH: usize = 256;

thread_local! {
    static EVAL_EXPR_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct EvalDepthGuard;

impl EvalDepthGuard {
    #[inline]
    fn enter() -> CasResult<Self> {
        let depth = EVAL_EXPR_DEPTH.with(|d| {
            let next = d.get() + 1;
            d.set(next);
            next
        });
        if depth > MAX_EVAL_EXPR_DEPTH {
            EVAL_EXPR_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            return Err(CasError::Sql {
                number: 8631,
                message: "Internal error: Server stack limit has been reached. Please look for potentially deep nesting in your query, and try to simplify it.".into(),
            });
        }
        Ok(Self)
    }
}

impl Drop for EvalDepthGuard {
    #[inline]
    fn drop(&mut self) {
        EVAL_EXPR_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Evaluates any T-SQL expression against `row`, `session`, `engine`, active `ctes`,
/// and optional pre-computed aggregate/window `overrides` keyed by canonical `expr_to_sql`.
pub fn eval_expr(
    engine: &Engine,
    session: &mut SessionState,
    expr: &Expr,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let _depth_guard = EvalDepthGuard::enter()?;
    crate::ensure_not_killed(engine, session)?;
    // QRY: mapa vazio (SELECT sem agregado) nao paga o `format!("{:?}")` por no da expressao.
    if let Some(map) = overrides.filter(|m| !m.is_empty()) {
        let key = expr_key(expr);
        if let Some(v) = map.get(&key) {
            return Ok(v.clone());
        }
    }

    match expr {
        Expr::Literal(lit) => Ok(literal_value(lit)),
        Expr::Default => Ok(SqlValue::Null),
        Expr::Star | Expr::QualifiedStar(_) => Err(CasError::Sql {
            number: 102,
            message: "Unexpected wildcard '*' in scalar expression.".into(),
        }),
        Expr::Identifier(name) => eval_identifier_expr(engine, session, name, row),
        Expr::CompoundIdentifier(parts) => eval_compound_identifier_expr(parts, row),
        Expr::Variable(name) => eval_variable(engine, session, name),
        Expr::Collate { expr: inner, .. } => {
            eval_expr(engine, session, inner, row, ctes, overrides)
        }
        Expr::Unary { op, expr: inner } => {
            eval_unary_expr(engine, session, *op, inner, row, ctes, overrides)
        }
        Expr::Binary { left, op, right } => {
            eval_binary_expr(engine, session, left, *op, right, row, ctes, overrides)
        }
        Expr::IsNull { expr: inner, negated } => {
            let v = eval_expr(engine, session, inner, row, ctes, overrides)?;
            let is_null = v.is_null();
            Ok(SqlValue::Bool(if *negated { !is_null } else { is_null }))
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => eval_is_distinct_from_expr(engine, session, left, right, *negated, row, ctes, overrides),
        Expr::InList {
            expr: target,
            list,
            negated,
        } => eval_in_list_expr(engine, session, target, list, *negated, row, ctes, overrides),
        Expr::InSubquery {
            expr: target,
            subquery,
            negated,
        } => eval_in_subquery_expr(engine, session, target, subquery, *negated, row, ctes, overrides),
        Expr::Between {
            expr: target,
            low,
            high,
            negated,
        } => eval_between_expr(engine, session, target, low, high, *negated, row, ctes, overrides),
        Expr::Like {
            expr: target,
            pattern,
            escape,
            negated,
        } => eval_like_expr(engine, session, target, pattern, escape.as_deref(), *negated, row, ctes, overrides),
        Expr::Exists { subquery, negated } => {
            let exists = !run_subquery(engine, session, subquery, ctes, row)?.rs.rows.is_empty();
            Ok(SqlValue::Bool(if *negated { !exists } else { exists }))
        }
        Expr::QuantifiedCompare {
            left,
            op,
            quantifier,
            subquery,
        } => {
            let collation = session.collation;
            let lv = eval_expr(engine, session, left, row, ctes, overrides)?;
            let sub = run_subquery(engine, session, subquery, ctes, row)?;
            eval_quantified_compare(&lv, *op, *quantifier, &sub.rs, collation)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => eval_case_expr(
            engine,
            session,
            operand.as_deref(),
            when_clauses,
            else_result.as_deref(),
            row,
            ctes,
            overrides,
        ),
        Expr::Cast {
            expr: inner,
            data_type,
            try_cast: is_try,
        } => eval_cast_expr(engine, session, inner, data_type, *is_try, row, ctes, overrides),
        Expr::Convert {
            data_type,
            expr: inner,
            style,
            try_convert: is_try,
        } => eval_convert_expr(engine, session, data_type, inner, style.as_deref(), *is_try, row, ctes, overrides),
        Expr::Subquery(subq) => eval_scalar_subquery_expr(engine, session, subq, ctes, row),
        Expr::Function {
            name,
            args,
            ..
        } => eval_function_expr(engine, session, name, args, row, ctes, overrides),
    }
}

#[inline(never)]
fn eval_identifier_expr(
    engine: &Engine,
    session: &SessionState,
    name: &str,
    row: &RowContext<'_>,
) -> CasResult<SqlValue> {
    if let Some(val) = row.resolve_unqualified(name) {
        if row.is_ambiguous(name) {
            return Err(CasError::Sql {
                number: 209,
                message: format!("Ambiguous column name '{}'.", name),
            });
        }
        return Ok(val);
    }
    // Niladic SQL Server functions / keywords usable without parentheses
    match name.to_ascii_uppercase().as_str() {
        "CURRENT_TIMESTAMP" => {
            let fctx = build_func_context(engine, session);
            eval_function("CURRENT_TIMESTAMP", &[], &fctx)
        }
        "CURRENT_DATE" => {
            let fctx = build_func_context(engine, session);
            eval_function("CURRENT_DATE", &[], &fctx)
        }
        "CURRENT_USER" | "SESSION_USER" | "USER" => {
            Ok(SqlValue::String(crate::sec::user_name(engine, session))) // SEC
        }
        "SYSTEM_USER" => {
            let fctx = build_func_context(engine, session);
            eval_function("SYSTEM_USER", &[], &fctx)
        }
        "TRUE" => Ok(SqlValue::Bool(true)),
        "FALSE" => Ok(SqlValue::Bool(false)),
        _ => Err(CasError::Sql {
            number: 207,
            message: format!("Invalid column name '{}'.", name),
        }),
    }
}

#[inline(never)]
fn eval_compound_identifier_expr(parts: &[String], row: &RowContext<'_>) -> CasResult<SqlValue> {
    if let Some(val) = row.resolve_qualified(parts) {
        return Ok(val);
    }
    // QRY: qualificador inexistente = 4104; qualificador valido com coluna inexistente = 207.
    if parts.len() >= 2 && !row.has_qualifier(&parts[parts.len() - 2]) {
        return Err(CasError::Sql {
            number: 4104,
            message: format!("The multi-part identifier \"{}\" could not be bound.", parts.join(".")),
        });
    }
    Err(CasError::Sql {
        number: 207,
        message: format!("Invalid column name '{}'.", parts.last().map(|s| s.as_str()).unwrap_or("")),
    })
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_unary_expr(
    engine: &Engine,
    session: &mut SessionState,
    op: UnaryOp,
    inner: &Expr,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let v = eval_expr(engine, session, inner, row, ctes, overrides)?;
    match op {
        UnaryOp::Plus => Ok(v),
        UnaryOp::Minus => v.negate(),
        UnaryOp::Not => Ok(sql_bool_to_value(sql_value_to_bool(&v).not())),
        UnaryOp::BitNot => {
            if v.is_null() {
                Ok(SqlValue::Null)
            } else if let SqlValue::Bool(b) = v {
                // `~bit` stays bit (SMO reads `~is_not_trusted` as bit).
                Ok(SqlValue::Bool(!b))
            } else {
                Ok(SqlValue::I64(!v.to_i64()?))
            }
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_binary_expr(
    engine: &Engine,
    session: &mut SessionState,
    left: &Expr,
    op: BinOp,
    right: &Expr,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    // 3-valued boolean short-circuiting for AND / OR
    match op {
        BinOp::And => {
            let lb = eval_predicate(engine, session, left, row, ctes, overrides)?;
            if lb == SqlBool::False {
                return Ok(SqlValue::Bool(false));
            }
            let rb = eval_predicate(engine, session, right, row, ctes, overrides)?;
            return Ok(sql_bool_to_value(lb.and(rb)));
        }
        BinOp::Or => {
            let lb = eval_predicate(engine, session, left, row, ctes, overrides)?;
            if lb == SqlBool::True {
                return Ok(SqlValue::Bool(true));
            }
            let rb = eval_predicate(engine, session, right, row, ctes, overrides)?;
            return Ok(sql_bool_to_value(lb.or(rb)));
        }
        _ => {}
    }

    let collation = session.collation;
    let effective_collation = extract_collation(left)
        .or_else(|| extract_collation(right))
        .unwrap_or(collation);

    let lv = eval_expr(engine, session, left, row, ctes, overrides)?;
    let rv = eval_expr(engine, session, right, row, ctes, overrides)?;

    match op {
        BinOp::Eq => Ok(sql_bool_to_value(sql_eq(&lv, &rv, effective_collation)?)),
        BinOp::Ne => Ok(sql_bool_to_value(sql_ne(&lv, &rv, effective_collation)?)),
        BinOp::Lt => Ok(sql_bool_to_value(sql_lt(&lv, &rv, effective_collation)?)),
        BinOp::Gt => Ok(sql_bool_to_value(sql_gt(&lv, &rv, effective_collation)?)),
        BinOp::Le => Ok(sql_bool_to_value(sql_le(&lv, &rv, effective_collation)?)),
        BinOp::Ge => Ok(sql_bool_to_value(sql_ge(&lv, &rv, effective_collation)?)),
        BinOp::Add => lv.add(&rv),
        BinOp::Sub => lv.sub(&rv),
        BinOp::Mul => lv.mul(&rv),
        BinOp::Div => lv.div(&rv),
        BinOp::Mod => lv.rem(&rv),
        BinOp::BitAnd => {
            if lv.is_null() || rv.is_null() {
                Ok(SqlValue::Null)
            } else {
                let res = lv.to_i64()? & rv.to_i64()?;
                if is_wide_int(&lv) || is_wide_int(&rv) {
                    Ok(SqlValue::I64(res))
                } else {
                    Ok(SqlValue::I32(res as i32))
                }
            }
        }
        BinOp::BitOr => {
            if lv.is_null() || rv.is_null() {
                Ok(SqlValue::Null)
            } else {
                let res = lv.to_i64()? | rv.to_i64()?;
                if is_wide_int(&lv) || is_wide_int(&rv) {
                    Ok(SqlValue::I64(res))
                } else {
                    Ok(SqlValue::I32(res as i32))
                }
            }
        }
        BinOp::BitXor => {
            if lv.is_null() || rv.is_null() {
                Ok(SqlValue::Null)
            } else {
                let res = lv.to_i64()? ^ rv.to_i64()?;
                if is_wide_int(&lv) || is_wide_int(&rv) {
                    Ok(SqlValue::I64(res))
                } else {
                    Ok(SqlValue::I32(res as i32))
                }
            }
        }
        BinOp::Concat => eval_concat_pipes(&lv, &rv),
        BinOp::And | BinOp::Or => unreachable!(),
    }
}

/// `a || b` (SQL Server 2025): NULL se qualquer lado for NULL, ignorando SET CONCAT_NULL_YIELDS_NULL.
/// Binário só com binário; ao menos um lado precisa ser texto ou binário (senão erro 402).
/// ponytail: sem o corte em 8000 bytes de tipos não-max (o valor não carrega o tipo declarado).
fn eval_concat_pipes(lv: &SqlValue, rv: &SqlValue) -> CasResult<SqlValue> {
    if lv.is_null() || rv.is_null() {
        return Ok(SqlValue::Null);
    }
    let is_bin = |v: &SqlValue| matches!(v, SqlValue::Bytes(_));
    let is_str = |v: &SqlValue| matches!(v, SqlValue::String(_));
    match (lv, rv) {
        (SqlValue::Bytes(a), SqlValue::Bytes(b)) => Ok(SqlValue::Bytes([a.as_slice(), b.as_slice()].concat())),
        _ if !is_bin(lv) && !is_bin(rv) && (is_str(lv) || is_str(rv)) => {
            // o lado que não é texto vira texto pela conversão implícita do SQL Server (a mesma do `CAST` sem estilo):
            // `datetime || 'a'` = `Jul 29 2025  8:33PMa` e `1e20 || 'a'` = `1e+20a`, não o formato interno
            let texto = |v: &SqlValue| -> CasResult<String> {
                match v {
                    SqlValue::String(s) => Ok(s.clone()),
                    other => Ok(cassql_types::cast(other, &SqlType::NVarChar { max: None })?.to_string_repr()),
                }
            };
            Ok(SqlValue::String(texto(lv)? + &texto(rv)?))
        }
        _ => {
            // ponytail: o valor texto não distingue varchar de nvarchar; a mensagem diz varchar (literal comum).
            let base = |v: &SqlValue| match v {
                SqlValue::String(_) => "varchar".to_string(),
                _ => sql_type_to_string(&v.sql_type()).split('(').next().unwrap_or_default().to_string(),
            };
            Err(CasError::Sql {
                number: 402,
                message: format!(
                    "The data types {} and {} are incompatible in the concat operator.",
                    base(lv),
                    base(rv)
                ),
            })
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_is_distinct_from_expr(
    engine: &Engine,
    session: &mut SessionState,
    left: &Expr,
    right: &Expr,
    negated: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let collation = session.collation;
    let effective_collation = extract_collation(left)
        .or_else(|| extract_collation(right))
        .unwrap_or(collation);
    let lv = eval_expr(engine, session, left, row, ctes, overrides)?;
    let rv = eval_expr(engine, session, right, row, ctes, overrides)?;
    let equal = match (lv.is_null(), rv.is_null()) {
        (true, true) => true,
        (true, false) | (false, true) => false,
        (false, false) => sql_eq(&lv, &rv, effective_collation)? == SqlBool::True,
    };
    let distinct = !equal;
    Ok(SqlValue::Bool(if negated { !distinct } else { distinct }))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_in_list_expr(
    engine: &Engine,
    session: &mut SessionState,
    target: &Expr,
    list: &[Expr],
    negated: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let collation = session.collation;
    let tv = eval_expr(engine, session, target, row, ctes, overrides)?;
    if tv.is_null() {
        return Ok(SqlValue::Null);
    }
    let in_coll = extract_collation(target).unwrap_or(collation);
    let mut has_unknown = false;
    for item in list {
        let iv = eval_expr(engine, session, item, row, ctes, overrides)?;
        match sql_eq(&tv, &iv, extract_collation(item).unwrap_or(in_coll))? {
            SqlBool::True => return Ok(SqlValue::Bool(!negated)),
            SqlBool::Unknown => has_unknown = true,
            SqlBool::False => {}
        }
    }
    if has_unknown {
        Ok(SqlValue::Null)
    } else {
        Ok(SqlValue::Bool(negated))
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_in_subquery_expr(
    engine: &Engine,
    session: &mut SessionState,
    target: &Expr,
    subquery: &cassql_sql_parser::Query,
    negated: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let collation = session.collation;
    let tv = eval_expr(engine, session, target, row, ctes, overrides)?;
    let sub = run_subquery(engine, session, subquery, ctes, row)?;
    let rs = &sub.rs;
    if rs.rows.is_empty() {
        return Ok(SqlValue::Bool(negated));
    }
    if tv.is_null() {
        return Ok(SqlValue::Null);
    }
    // QRY: indice hash do resultado (cache de subconsulta nao correlacionada), mesma familia de tipo.
    if let Some((kind, set)) = &sub.index {
        let same = matches!(
            (kind, &tv),
            (SubqKind::Int, SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_))
                | (SubqKind::Str, SqlValue::String(_))
        );
        if same {
            let hit = set.contains(&sql_value_group_key(std::slice::from_ref(&tv), collation));
            return Ok(if hit {
                SqlValue::Bool(!negated)
            } else if sub.has_null {
                SqlValue::Null
            } else {
                SqlValue::Bool(negated)
            });
        }
    }
    let mut has_unknown = false;
    for r in &rs.rows {
        let iv = r.first().cloned().unwrap_or(SqlValue::Null);
        match sql_eq(&tv, &iv, collation)? {
            SqlBool::True => return Ok(SqlValue::Bool(!negated)),
            SqlBool::Unknown => has_unknown = true,
            SqlBool::False => {}
        }
    }
    if has_unknown {
        Ok(SqlValue::Null)
    } else {
        Ok(SqlValue::Bool(negated))
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_between_expr(
    engine: &Engine,
    session: &mut SessionState,
    target: &Expr,
    low: &Expr,
    high: &Expr,
    negated: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let collation = session.collation;
    let tv = eval_expr(engine, session, target, row, ctes, overrides)?;
    let lv = eval_expr(engine, session, low, row, ctes, overrides)?;
    let hv = eval_expr(engine, session, high, row, ctes, overrides)?;
    let bcoll = extract_collation(target)
        .or_else(|| extract_collation(low))
        .or_else(|| extract_collation(high))
        .unwrap_or(collation);
    let ge = sql_ge(&tv, &lv, bcoll)?;
    let le = sql_le(&tv, &hv, bcoll)?;
    let res = ge.and(le);
    let final_b = if negated { res.not() } else { res };
    Ok(sql_bool_to_value(final_b))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_like_expr(
    engine: &Engine,
    session: &mut SessionState,
    target: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    negated: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let collation = session.collation;
    let effective_collation = extract_collation(target)
        .or_else(|| extract_collation(pattern))
        .unwrap_or(collation);
    let tv = eval_expr(engine, session, target, row, ctes, overrides)?;
    let pv = eval_expr(engine, session, pattern, row, ctes, overrides)?;
    if tv.is_null() || pv.is_null() {
        return Ok(SqlValue::Null);
    }
    let esc = match escape {
        Some(e) => {
            let ev = eval_expr(engine, session, e, row, ctes, overrides)?;
            if ev.is_null() {
                return Ok(SqlValue::Null);
            }
            ev.to_string_repr().chars().next()
        }
        None => None,
    };
    let matched = effective_collation.like(&tv.to_string_repr(), &pv.to_string_repr(), esc);
    Ok(SqlValue::Bool(if negated { !matched } else { matched }))
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_case_expr(
    engine: &Engine,
    session: &mut SessionState,
    operand: Option<&Expr>,
    when_clauses: &[(Expr, Expr)],
    else_result: Option<&Expr>,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let collation = session.collation;
    let branches: Vec<&Expr> = when_clauses
        .iter()
        .map(|(_, t)| t)
        .chain(else_result)
        .collect();
    let mut picked: Option<SqlValue> = None;
    if let Some(op_expr) = operand {
        let op_val = eval_expr(engine, session, op_expr, row, ctes, overrides)?;
        if !op_val.is_null() {
            for (when_expr, then_expr) in when_clauses {
                let wv = eval_expr(engine, session, when_expr, row, ctes, overrides)?;
                if sql_eq(&op_val, &wv, collation)? == SqlBool::True {
                    picked = Some(eval_expr(engine, session, then_expr, row, ctes, overrides)?);
                    break;
                }
            }
        }
    } else {
        for (when_expr, then_expr) in when_clauses {
            if eval_predicate(engine, session, when_expr, row, ctes, overrides)?
                == SqlBool::True
            {
                picked = Some(eval_expr(engine, session, then_expr, row, ctes, overrides)?);
                break;
            }
        }
    }
    let v = match picked {
        Some(v) => v,
        None => match else_result {
            Some(el) => eval_expr(engine, session, el, row, ctes, overrides)?,
            None => SqlValue::Null,
        },
    };
    promote_branches(&branches, v)
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_cast_expr(
    engine: &Engine,
    session: &mut SessionState,
    inner: &Expr,
    data_type: &DataType,
    is_try: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let v = eval_expr(engine, session, inner, row, ctes, overrides)?;
    let target = cast_target_type(data_type);
    // P3: CAST(x AS json|vector(n)) valida o valor.
    let v = match data_type {
        DataType::Custom(o) => match check_native_type(o.name(), v) {
            Ok(v) => v,
            Err(_) if is_try => return Ok(SqlValue::Null),
            Err(e) => return Err(e),
        },
        _ => v,
    };
    if is_try {
        Ok(try_cast(&v, &target))
    } else {
        cast(&v, &target)
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn eval_convert_expr(
    engine: &Engine,
    session: &mut SessionState,
    data_type: &DataType,
    inner: &Expr,
    style: Option<&Expr>,
    is_try: bool,
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let v = eval_expr(engine, session, inner, row, ctes, overrides)?;
    let target = cast_target_type(data_type);
    let style_num = match style {
        Some(se) => {
            let sv = eval_expr(engine, session, se, row, ctes, overrides)?;
            if sv.is_null() {
                None
            } else {
                Some(sv.to_i64()? as i32)
            }
        }
        None => None,
    };
    if is_try {
        Ok(try_convert(&v, &target, style_num))
    } else {
        convert(&v, &target, style_num)
    }
}

#[inline(never)]
fn eval_scalar_subquery_expr(
    engine: &Engine,
    session: &mut SessionState,
    subq: &cassql_sql_parser::Query,
    ctes: &CteMap,
    row: &RowContext<'_>,
) -> CasResult<SqlValue> {
    let rs = &run_subquery(engine, session, subq, ctes, row)?.rs;
    if rs.rows.is_empty() {
        Ok(SqlValue::Null)
    } else if rs.rows.len() == 1 {
        Ok(rs.rows[0].first().cloned().unwrap_or(SqlValue::Null))
    } else {
        Err(CasError::Sql {
            number: 512,
            message: "Subquery returned more than 1 value. This is not permitted when the subquery follows =, !=, <, <= , >, >= or when the subquery is used as an expression.".into(),
        })
    }
}

fn eval_variable(engine: &Engine, session: &SessionState, name: &str) -> CasResult<SqlValue> {
    if name.starts_with("@@") {
        let upper = name.to_ascii_uppercase();
        // ADM: @@CONNECTIONS reflete conexoes acumuladas/ativas do servidor (nunca menor que 1).
        if upper == "@@CONNECTIONS" {
            return Ok(SqlValue::I32(engine.connection_count().max(1) as i32));
        }
        let fctx = build_func_context(engine, session);
        match eval_function(&upper, &[], &fctx) {
            Ok(v) => return Ok(v),
            Err(_) => {
                // Additional common SQL Server system variables queried by drivers / SSMS
                return match upper.as_str() {
                    // W3: gravado por procedural.rs (FETCH / OPEN de cursor) em session.variables.
                    "@@FETCH_STATUS" | "@@CURSOR_ROWS" => Ok(session
                        .variables
                        .get(&upper.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or(SqlValue::I32(if upper == "@@FETCH_STATUS" { -1 } else { 0 }))),
                    "@@NESTLEVEL" => Ok(SqlValue::I32(session.proc_stack.len() as i32)),
                    "@@MAX_CONNECTIONS" => Ok(SqlValue::I32(32767)),
                    "@@LOCK_TIMEOUT" => Ok(SqlValue::I32(session.lock_timeout as i32)),
                    "@@OPTIONS" => Ok(SqlValue::I32(5496)),
                    "@@LANGUAGE" => Ok(SqlValue::String("us_english".into())),
                    "@@DATEFIRST" => Ok(SqlValue::I8(session.date_first as i8)),
                    "@@DBTS" => Ok(SqlValue::Bytes(vec![0, 0, 0, 0, 0, 0, 0, 1])),
                    "@@PROCID" => Ok(SqlValue::I32(
                        session.proc_stack.last().map(|p| p.0).unwrap_or(0),
                    )),
                    "@@SERVICENAME" => Ok(SqlValue::String("MSSQLSERVER".into())),
                    "@@TEXTSIZE" => Ok(SqlValue::I32(session.textsize)),
                    _ => Err(CasError::Sql {
                        number: 137,
                        message: format!("Must declare the scalar variable \"{}\".", name),
                    }),
                };
            }
        }
    }
    let key = name.to_ascii_lowercase();
    match session.variables.get(&key) {
        Some(v) => Ok(v.clone()),
        // RT: variavel nunca declarada => erro 137 (antes devolvia NULL em silencio).
        None if !session.temp_tables.contains_key(&key) => Err(CasError::Sql {
            number: 137,
            message: format!("Must declare the scalar variable \"{}\".", name),
        }),
        None => Ok(SqlValue::Null),
    }
}

fn eval_quantified_compare(
    lv: &SqlValue,
    op: BinOp,
    quantifier: Quantifier,
    rs: &ResultSet,
    collation: Collation,
) -> CasResult<SqlValue> {
    let is_all = matches!(quantifier, Quantifier::All);
    if rs.rows.is_empty() {
        return Ok(SqlValue::Bool(is_all));
    }
    let mut has_unknown = false;
    for r in &rs.rows {
        let rv = r.first().cloned().unwrap_or(SqlValue::Null);
        let cmp_res = match op {
            BinOp::Eq => sql_eq(lv, &rv, collation)?,
            BinOp::Ne => sql_ne(lv, &rv, collation)?,
            BinOp::Lt => sql_lt(lv, &rv, collation)?,
            BinOp::Gt => sql_gt(lv, &rv, collation)?,
            BinOp::Le => sql_le(lv, &rv, collation)?,
            BinOp::Ge => sql_ge(lv, &rv, collation)?,
            _ => {
                return Err(CasError::Sql {
                    number: 102,
                    message: format!("Invalid operator {:?} for ANY/ALL.", op),
                })
            }
        };
        if is_all {
            match cmp_res {
                SqlBool::False => return Ok(SqlValue::Bool(false)),
                SqlBool::Unknown => has_unknown = true,
                SqlBool::True => {}
            }
        } else {
            match cmp_res {
                SqlBool::True => return Ok(SqlValue::Bool(true)),
                SqlBool::Unknown => has_unknown = true,
                SqlBool::False => {}
            }
        }
    }
    if has_unknown {
        Ok(SqlValue::Null)
    } else {
        Ok(SqlValue::Bool(is_all))
    }
}

/// Target type of CAST/CONVERT: a char/varchar/nchar/nvarchar/binary/varbinary without length means 30 here
/// (in a DECLARE or column definition it means 1). Também é o tipo ANUNCIADO da coluna (`SELECT INTO` cria com ele).
pub(crate) fn cast_target_type(dt: &DataType) -> SqlType {
    match dt {
        DataType::Varchar(None) => SqlType::VarChar { max: Some(30) },
        DataType::NVarchar(None) => SqlType::NVarChar { max: Some(30) },
        DataType::Char(None) => SqlType::Char { len: 30 },
        DataType::NChar(None) => SqlType::NChar { len: 30 },
        DataType::Binary(None) => SqlType::Binary { len: 30 },
        DataType::VarBinary(None) => SqlType::VarBinary { max: Some(30) },
        other => data_type_to_sql_type(other),
    }
}

/// Literal -> value; integer-looking decimals beyond bigint (up to 38 digits) stay exact (numeric(p,0)).
fn literal_value(lit: &Literal) -> SqlValue {
    if let Literal::Decimal(s) = lit {
        if !s.contains(['.', 'e', 'E']) {
            if let Ok(v) = s.parse::<i128>() {
                if s.trim_start_matches('-').len() <= 38 {
                    return SqlValue::Decimal { value: v, scale: 0 };
                }
            }
        }
    }
    lit.to_sql_value()
}

/// Static numeric type of a literal / CAST branch (None = unknown or non-numeric).
fn branch_numeric_type(e: &Expr) -> Option<SqlType> {
    match e {
        Expr::Literal(Literal::Int(v)) => Some(if i32::try_from(*v).is_ok() { SqlType::Int } else { SqlType::BigInt }),
        Expr::Literal(Literal::Decimal(s)) => {
            let scale = s.split_once('.').map_or(0, |(_, f)| f.len()) as u8;
            Some(SqlType::Decimal { precision: 38, scale })
        }
        Expr::Literal(Literal::Float(_)) => Some(SqlType::Float { n: 53 }),
        Expr::Cast { data_type, .. } => {
            let t = data_type_to_sql_type(data_type);
            matches!(t, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Float { .. } | SqlType::Real).then_some(t)
        }
        Expr::Unary { expr, .. } => branch_numeric_type(expr),
        _ => None,
    }
}

/// ponytail: promocao de tipo de CASE/COALESCE/IIF so quando TODOS os ramos sao literais/CAST numericos
/// (ex.: `CASE WHEN .. THEN 1 ELSE 2.5 END` -> decimal). Ramos com colunas/variaveis mantem o valor como esta.
fn promote_branches(branches: &[&Expr], v: SqlValue) -> CasResult<SqlValue> {
    if v.is_null() || branches.len() < 2 {
        return Ok(v);
    }
    let mut best: Option<SqlType> = None;
    for b in branches {
        if matches!(b, Expr::Literal(Literal::Null)) {
            continue;
        }
        let Some(t) = branch_numeric_type(b) else { return Ok(v) };
        best = Some(match best {
            None => t,
            Some(cur) => {
                let hp = cassql_types::higher_precedence(&cur, &t);
                match (&cur, &t, &hp) {
                    (SqlType::Decimal { scale: a, .. }, SqlType::Decimal { scale: b, .. }, _) => SqlType::Decimal { precision: 38, scale: *a.max(b) },
                    (_, _, SqlType::Decimal { .. }) => {
                        let s = match (&cur, &t) {
                            (SqlType::Decimal { scale, .. }, _) | (_, SqlType::Decimal { scale, .. }) => *scale,
                            _ => 0,
                        };
                        SqlType::Decimal { precision: 38, scale: s }
                    }
                    _ => hp,
                }
            }
        });
    }
    match best {
        Some(t) if v.sql_type() != t => cast(&v, &t),
        _ => Ok(v),
    }
}

fn extract_collation(expr: &Expr) -> Option<Collation> {
    if let Expr::Collate { collation, .. } = expr {
        Collation::from_name(collation)
    } else {
        None
    }
}

fn eval_function_expr(
    engine: &Engine,
    session: &mut SessionState,
    name: &ObjectName,
    args: &[FunctionArg],
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<SqlValue> {
    let fname = name.name();
    let upper = fname.to_ascii_uppercase();

    // CAT2: `WHERE CURRENT OF c` (parser => CURRENT_OF('c')): verdadeiro só na linha da tabela alvo que casa com a linha
    // corrente do cursor. ponytail: identidade por valores das colunas em comum (sem chave física); com linhas duplicadas
    // idênticas todas casam. Erro 16929/16930 se o cursor está fechado / sem linha corrente.
    if name.parts.len() == 1 && upper == "CURRENT_OF" {
        let cname = match args.first() {
            Some(FunctionArg::Expr(e)) => {
                let v = eval_expr(engine, session, e, row, ctes, overrides)?;
                v.to_string_repr()
            }
            _ => String::new(),
        };
        let (cols, vals) = crate::procedural::cursor_current_row(session, &cname)?;
        let mut matched = 0usize;
        for (c, v) in cols.iter().zip(vals.iter()) {
            if let Some(i) = row.columns.iter().position(|b| b.column_name.eq_ignore_ascii_case(c)) {
                matched += 1;
                let rv = row.values.get(i).cloned().unwrap_or(SqlValue::Null);
                if !(rv.is_null() && v.is_null()) && !sql_value_eq_for_grouping(&rv, v, session.collation) {
                    return Ok(SqlValue::Bool(false));
                }
            }
        }
        return Ok(SqlValue::Bool(matched > 0));
    }

    // 1. Short-circuiting conditional built-ins
    if name.parts.len() == 1 && upper == "IIF" {
        if args.len() != 3 {
            return Err(CasError::Sql {
                number: 174,
                message: "The IIF function requires 3 arguments.".into(),
            });
        }
        let cond_expr = match &args[0] {
            FunctionArg::Expr(e) => e,
            _ => return Err(CasError::Invalid("IIF does not accept '*'".into())),
        };
        let cond = eval_predicate(engine, session, cond_expr, row, ctes, overrides)?;
        let branch = if cond == SqlBool::True { &args[1] } else { &args[2] };
        let both: Vec<&Expr> = args[1..]
            .iter()
            .filter_map(|a| if let FunctionArg::Expr(e) = a { Some(e) } else { None })
            .collect();
        return match branch {
            FunctionArg::Expr(e) => {
                let v = eval_expr(engine, session, e, row, ctes, overrides)?;
                promote_branches(&both, v)
            }
            _ => Err(CasError::Invalid("IIF does not accept '*'".into())),
        };
    }

    if name.parts.len() == 1 && upper == "COALESCE" {
        let all: Vec<&Expr> = args
            .iter()
            .filter_map(|a| if let FunctionArg::Expr(e) = a { Some(e) } else { None })
            .collect();
        for a in args {
            if let FunctionArg::Expr(e) = a {
                let v = eval_expr(engine, session, e, row, ctes, overrides)?;
                if !v.is_null() {
                    return promote_branches(&all, v);
                }
            }
        }
        return Ok(SqlValue::Null);
    }

    // 2. Engine-aware system/error/catalog/sequence functions
    if name.parts.len() == 1 {
        match upper.as_str() {
            // RT: `IF UPDATE(col)` / COLUMNS_UPDATED() dentro de trigger (trigger_cols = colunas do SET; None = todas).
            "UPDATE" => {
                let col = match args.first() {
                    Some(FunctionArg::Expr(Expr::Identifier(s))) => s.clone(),
                    Some(FunctionArg::Expr(Expr::CompoundIdentifier(p))) => {
                        p.last().cloned().unwrap_or_default()
                    }
                    _ => String::new(),
                };
                let on = match &session.trigger_cols {
                    None => true,
                    Some(set) => set.contains(&col.to_ascii_lowercase()),
                };
                return Ok(SqlValue::Bool(on));
            }
            "COLUMNS_UPDATED" => {
                // ponytail: so os 8 primeiros bits (1 byte); varbinary maior fica para depois.
                let mut mask: u8 = 0;
                if let Some((meta, _)) = session.temp_tables.get("inserted") {
                    for (i, c) in meta.columns.iter().take(8).enumerate() {
                        let on = match &session.trigger_cols {
                            None => true,
                            Some(set) => set.contains(&c.name.to_ascii_lowercase()),
                        };
                        if on {
                            mask |= 1 << i;
                        }
                    }
                }
                return Ok(SqlValue::Bytes(vec![mask]));
            }
            "ERROR_NUMBER" => {
                return Ok(session
                    .catch_error
                    .as_ref()
                    .map(|e| SqlValue::I32(e.number))
                    .unwrap_or(SqlValue::Null));
            }
            "ERROR_MESSAGE" => {
                return Ok(session
                    .catch_error
                    .as_ref()
                    .map(|e| SqlValue::String(e.message.clone()))
                    .unwrap_or(SqlValue::Null));
            }
            "ERROR_SEVERITY" => {
                return Ok(session
                    .catch_error
                    .as_ref()
                    .map(|e| SqlValue::I32(e.severity as i32))
                    .unwrap_or(SqlValue::Null));
            }
            "ERROR_STATE" => {
                return Ok(session
                    .catch_error
                    .as_ref()
                    .map(|e| SqlValue::I32(e.state as i32))
                    .unwrap_or(SqlValue::Null));
            }
            "ERROR_PROCEDURE" => {
                return Ok(session
                    .catch_error
                    .as_ref()
                    .and_then(|e| e.procedure.clone())
                    .map(SqlValue::String)
                    .unwrap_or(SqlValue::Null));
            }
            "ERROR_LINE" => {
                return Ok(session
                    .catch_error
                    .as_ref()
                    .map(|e| SqlValue::I32(e.line))
                    .unwrap_or(SqlValue::Null));
            }
            "XACT_STATE" => {
                let state = match session.current_txn {
                    Some(tid) => engine.txn.lock().unwrap().xact_state(tid).as_i8() as i16,
                    None => 0i16,
                };
                return Ok(SqlValue::I16(state));
            }
            "NEXT_VALUE_FOR" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let seq_str = eval_args
                    .first()
                    .map(|v| v.to_string_repr())
                    .unwrap_or_default();
                let names_db = session.names_db.as_ref();
                let (db, schema, seq_name) = resolve_three_part_str(names_db.unwrap_or(&session.current_db), &seq_str);
                // a sequência do DEFAULT não exige permissão de quem insere; a função, sim
                if names_db != Some(&db) {
                    crate::sec::check_foreign_object(engine, session, (&db, &schema, &seq_name), cassql_auth::Permission::Update)?;
                }
                crate::check_writable(engine, session, &db)?;
                let mut cat = engine.catalog.lock().unwrap();
                crate::settle_aborts(engine, &mut cat)?;
                let next_val = cat.next_sequence_value_in_db(&db, &schema, &seq_name)?;
                session.effects += 1;
                return Ok(SqlValue::I64(next_val));
            }
            "OBJECT_ID" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let Some(val) = eval_args.first() else {
                    return Ok(SqlValue::Null);
                };
                if val.is_null() {
                    return Ok(SqlValue::Null);
                }
                let raw = val.to_string_repr();
                let cleaned = raw.trim().replace(['[', ']'], "");
                // Support temp table lookup: OBJECT_ID('tempdb..#t') or OBJECT_ID('#t')
                if let Some(hash_pos) = cleaned.find('#') {
                    let tname = cleaned[hash_pos..].to_ascii_lowercase();
                    if session.temp_tables.contains_key(&tname) {
                        return Ok(SqlValue::I32(-1000));
                    }
                    return Ok(SqlValue::Null);
                }
                let (db, schema, obj) = resolve_three_part_str(&session.current_db, &cleaned);
                crate::sec::check_foreign_db(engine, session, &db)?;
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .get_object_id(&db, &schema, &obj)
                    .map(SqlValue::I32)
                    .unwrap_or(SqlValue::Null));
            }
            // Hook for the designer/SMO: real answers from the catalog (cassql-funcs only has constants).
            "OBJECTPROPERTY" | "OBJECTPROPERTYEX" | "COLUMNPROPERTY" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let is_col = upper == "COLUMNPROPERTY";
                let need = if is_col { 3 } else { 2 };
                if eval_args.len() < need || eval_args.iter().take(need).any(|v| v.is_null()) {
                    return Ok(SqlValue::Null);
                }
                let oid = eval_args[0].to_i64()? as i32;
                let prop = eval_args[need - 1].to_string_repr().trim().to_ascii_lowercase();
                let cat = engine.catalog.lock().unwrap();
                let Some((sch, nm)) = cat.get_object_name(&session.current_db, oid) else {
                    return Ok(SqlValue::Null);
                };
                let tbl = cat.get_table_in_db(&session.current_db, &sch, &nm);
                let b = |x: bool| SqlValue::I32(x as i32);
                if is_col {
                    let Some(t) = tbl else { return Ok(SqlValue::Null) };
                    let cname = eval_args[1].to_string_repr();
                    let Some(c) = t.columns.iter().find(|c| c.name.eq_ignore_ascii_case(&cname)) else {
                        return Ok(SqlValue::Null);
                    };
                    return Ok(match prop.as_str() {
                        "isidentity" => b(c.is_identity),
                        "allowsnull" => b(c.nullable),
                        "iscomputed" => b(c.computed_expr.is_some()),
                        "isdeterministic" | "isprecise" => b(true),
                        "columnid" => SqlValue::I32(t.columns.iter().position(|x| std::ptr::eq(x, c)).map(|p| p as i32 + 1).unwrap_or(0)),
                        _ => SqlValue::I32(0),
                    });
                }
                let kind_is = |k: &str| -> bool {
                    cat.get_view_in_db(&session.current_db, &sch, &nm).is_some() && k == "view"
                        || cat.get_procedure_in_db(&session.current_db, &sch, &nm).is_some() && k == "proc"
                        || cat.get_trigger_in_db(&session.current_db, &sch, &nm).is_some() && k == "trigger"
                        || cat.get_function_in_db(&session.current_db, &sch, &nm).is_some() && k == "func"
                };
                let cons = |f: fn(&cassql_catalog::ConstraintKind) -> bool| -> bool {
                    cat.list_tables_in_db(&session.current_db, None)
                        .iter()
                        .any(|t| t.constraints.iter().any(|c| c.object_id == oid && f(&c.kind)))
                };
                return Ok(match prop.as_str() {
                    // CAT: BaseType devolve o tipo (U/V/P/FN/...) do objeto; para sinônimo, o do alvo (Synonym.Script() do SMO).
                    "basetype" => {
                        let code_of = |d: &str, sc: &str, n: &str| -> Option<String> {
                            if cat.get_table_in_db(d, sc, n).is_some() { return Some("U".into()); }
                            if cat.get_view_in_db(d, sc, n).is_some() { return Some("V".into()); }
                            if cat.get_procedure_in_db(d, sc, n).is_some() { return Some("P".into()); }
                            if let Some(f) = cat.get_function_in_db(d, sc, n) { return Some(f.kind.sql_type_code().into()); }
                            None
                        };
                        let mut code = code_of(&session.current_db, &sch, &nm);
                        if code.is_none() {
                            if let Some(syn) = cat.get_synonym_in_db(&session.current_db, &sch, &nm) {
                                let (d, s2, n2) = resolve_three_part_str(&session.current_db, &syn.target_name.replace(['[', ']'], ""));
                                code = code_of(&d, &s2, &n2);
                            }
                        }
                        code.map(SqlValue::String).unwrap_or(SqlValue::Null)
                    }
                    "isusertable" | "istable" => b(tbl.is_some()),
                    "isview" => b(kind_is("view")),
                    "isprocedure" => b(kind_is("proc")),
                    "istrigger" => b(kind_is("trigger")),
                    "isscalarfunction" | "istablefunction" | "isinlinefunction" => b(kind_is("func")),
                    "isprimarykey" => b(cons(|k| matches!(k, cassql_catalog::ConstraintKind::PrimaryKey { .. }))),
                    "isuniquecnst" => b(cons(|k| matches!(k, cassql_catalog::ConstraintKind::Unique { .. }))),
                    "isforeignkey" => b(cons(|k| matches!(k, cassql_catalog::ConstraintKind::ForeignKey { .. }))),
                    "ischeckcnst" => b(cons(|k| matches!(k, cassql_catalog::ConstraintKind::Check { .. }))),
                    "isdefaultcnst" => b(cons(|k| matches!(k, cassql_catalog::ConstraintKind::Default { .. }))),
                    "tablehasprimarykey" => b(tbl.is_some_and(|t| t.constraints.iter().any(|c| matches!(c.kind, cassql_catalog::ConstraintKind::PrimaryKey { .. })))),
                    "tablehasclustindex" => b(tbl.is_some_and(|t| t.indexes.iter().any(|i| i.is_clustered))),
                    "tablehasidentity" => b(tbl.is_some_and(|t| t.columns.iter().any(|c| c.is_identity))),
                    "tablehasindex" => b(tbl.is_some_and(|t| !t.indexes.is_empty())),
                    "tablehasuniquecnst" => b(tbl.is_some_and(|t| t.constraints.iter().any(|c| matches!(c.kind, cassql_catalog::ConstraintKind::Unique { .. })))),
                    "tablehasforeignkey" => b(tbl.is_some_and(|t| t.constraints.iter().any(|c| matches!(c.kind, cassql_catalog::ConstraintKind::ForeignKey { .. })))),
                    "tablehasforeignref" => b(cat.list_tables_in_db(&session.current_db, None).iter().any(|t| {
                        t.constraints.iter().any(|c| matches!(&c.kind, cassql_catalog::ConstraintKind::ForeignKey { ref_table, .. } if ref_table.eq_ignore_ascii_case(&nm)))
                    })),
                    "ownerid" => SqlValue::I32(1),
                    "execisansinullson" | "execisquotedidenton" | "isschemabound" | "ismsshipped" | "issystemtable" => SqlValue::I32(
                        matches!(prop.as_str(), "execisansinullson" | "execisquotedidenton") as i32,
                    ),
                    _ => SqlValue::I32(0),
                });
            }
            "OBJECT_NAME" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let Some(val) = eval_args.first() else {
                    return Ok(SqlValue::Null);
                };
                if val.is_null() {
                    return Ok(SqlValue::Null);
                }
                let oid = val.to_i64()? as i32;
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .get_object_name(&session.current_db, oid)
                    .map(|(_, n)| SqlValue::String(n))
                    .unwrap_or(SqlValue::Null));
            }
            "SCHEMA_NAME" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.is_empty() {
                    return Ok(SqlValue::String("dbo".into()));
                }
                if eval_args[0].is_null() {
                    return Ok(SqlValue::Null);
                }
                let sid = eval_args[0].to_i64()? as i32;
                let cat = engine.catalog.lock().unwrap();
                let found = cat
                    .list_schemas_in_db(&session.current_db)
                    .into_iter()
                    .find(|s| s.schema_id == sid)
                    .map(|s| SqlValue::String(s.name))
                    .unwrap_or(SqlValue::Null);
                return Ok(found);
            }
            "SCHEMA_ID" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let target = if eval_args.is_empty() {
                    "dbo".to_string()
                } else if eval_args[0].is_null() {
                    return Ok(SqlValue::Null);
                } else {
                    eval_args[0].to_string_repr()
                };
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .get_schema(&session.current_db, &target)
                    .map(|s| SqlValue::I32(s.schema_id))
                    .unwrap_or(SqlValue::Null));
            }
            "COL_NAME" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.len() != 2 || eval_args.iter().any(|a| a.is_null()) {
                    return Ok(SqlValue::Null);
                }
                let oid = eval_args[0].to_i64()? as i32;
                let colid = eval_args[1].to_i64()?;
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .get_object_name(&session.current_db, oid)
                    .and_then(|(s, n)| cat.get_table_in_db(&session.current_db, &s, &n).cloned())
                    .and_then(|t| {
                        (colid >= 1).then(|| t.columns.get(colid as usize - 1).map(|c| SqlValue::String(c.name.clone()))).flatten()
                    })
                    .unwrap_or(SqlValue::Null));
            }
            "COL_LENGTH" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.len() != 2 || eval_args.iter().any(|a| a.is_null()) {
                    return Ok(SqlValue::Null);
                }
                let raw = eval_args[0].to_string_repr().trim().replace(['[', ']'], "");
                let colname = eval_args[1].to_string_repr();
                let (db, schema, obj) = resolve_three_part_str(&session.current_db, &raw);
                crate::sec::check_foreign_db(engine, session, &db)?;
                let meta = if raw.starts_with('#') {
                    session.temp_tables.get(&raw.to_ascii_lowercase()).map(|(m, _)| m.clone())
                } else {
                    engine.catalog.lock().unwrap().get_table_in_db(&db, &schema, &obj).cloned()
                };
                return Ok(meta
                    .and_then(|t| t.columns.iter().find(|c| c.name.eq_ignore_ascii_case(&colname)).cloned())
                    .map(|c| {
                        let len: i32 = match parse_sql_type_str(&c.type_name) {
                            SqlType::Bit | SqlType::TinyInt => 1,
                            SqlType::SmallInt => 2,
                            SqlType::Int | SqlType::Real | SqlType::SmallMoney | SqlType::SmallDateTime => 4,
                            SqlType::BigInt | SqlType::Float { .. } | SqlType::Money | SqlType::DateTime => 8,
                            SqlType::Decimal { precision, .. } | SqlType::Numeric { precision, .. } => match precision {
                                0..=9 => 5,
                                10..=19 => 9,
                                20..=28 => 13,
                                _ => 17,
                            },
                            SqlType::Char { len } => len as i32,
                            SqlType::VarChar { max } => max.map_or(-1, |n| n as i32),
                            SqlType::NChar { len } => len as i32 * 2,
                            SqlType::NVarChar { max } => max.map_or(-1, |n| n as i32 * 2),
                            SqlType::Binary { len } => len as i32,
                            SqlType::VarBinary { max } => max.map_or(-1, |n| n as i32),
                            SqlType::Date => 3,
                            SqlType::Time { .. } => 5,
                            SqlType::DateTime2 { .. } => 8,
                            SqlType::DateTimeOffset { .. } => 10,
                            SqlType::UniqueIdentifier => 16,
                            SqlType::RowVersion => 8,
                            SqlType::Vector { dims } => (cassql_types::vector::HEADER_LEN + 4 * dims as usize) as i32,
                            _ => -1,
                        };
                        SqlValue::I16(len as i16)
                    })
                    .unwrap_or(SqlValue::Null));
            }
            // TYP: funcoes que leem catalogo/sessao (cassql-funcs so tem o que e puro).
            "IDENT_SEED" | "IDENT_INCR" | "IDENT_CURRENT" | "INDEX_COL" | "OBJECT_DEFINITION" | "SESSION_CONTEXT" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.is_empty() || eval_args.iter().any(|a| a.is_null()) {
                    return Ok(SqlValue::Null);
                }
                if upper == "SESSION_CONTEXT" {
                    let key = eval_args[0].to_string_repr().to_ascii_lowercase();
                    return Ok(session.session_context.get(&key).cloned().unwrap_or(SqlValue::Null));
                }
                let raw = eval_args[0].to_string_repr().trim().replace(['[', ']'], "");
                let (db, schema, obj) = resolve_three_part_str(&session.current_db, &raw);
                crate::sec::check_foreign_db(engine, session, &db)?;
                let cat = engine.catalog.lock().unwrap();
                if upper == "OBJECT_DEFINITION" {
                    let oid = eval_args[0].to_i64()? as i32;
                    let Some((sch, nm)) = cat.get_object_name(&session.current_db, oid) else {
                        return Ok(SqlValue::Null);
                    };
                    let db = &session.current_db;
                    // sem permissão no objeto: NULL, como no SQL Server
                    if !crate::sec::metadata_visible(engine, session, db, &sch, &nm) {
                        return Ok(SqlValue::Null);
                    }
                    let def = if let Some(v) = cat.get_view_in_db(db, &sch, &nm) {
                        Some(if v.definition_sql.trim_start().to_ascii_lowercase().starts_with("create") {
                            v.definition_sql.clone()
                        } else {
                            format!("CREATE VIEW [{}].[{}] AS\r\n{}", v.schema, v.name, v.definition_sql)
                        })
                    } else if let Some(p) = cat.get_procedure_in_db(db, &sch, &nm) {
                        Some(if p.definition_sql.is_empty() { p.body_sql.clone() } else { p.definition_sql.clone() })
                    } else if let Some(f) = cat.get_function_in_db(db, &sch, &nm) {
                        Some(if f.definition_sql.is_empty() { f.body_sql.clone() } else { f.definition_sql.clone() })
                    } else {
                        cat.get_trigger_in_db(db, &sch, &nm)
                            .map(|t| if t.definition_sql.is_empty() { t.body_sql.clone() } else { t.definition_sql.clone() })
                    };
                    return Ok(def.map(SqlValue::String).unwrap_or(SqlValue::Null));
                }
                // IDENT_SEED/IDENT_INCR('[schema.]table'), INDEX_COL('table', index_id, key_id)
                let Some(t) = cat.get_table_in_db(&db, &schema, &obj) else {
                    return Ok(SqlValue::Null);
                };
                if upper == "INDEX_COL" {
                    if eval_args.len() < 3 {
                        return Ok(SqlValue::Null);
                    }
                    let (iid, kid) = (eval_args[1].to_i64()?, eval_args[2].to_i64()?);
                    let ix = t.indexes.iter().enumerate().find(|(p, i)| {
                        if i.index_id > 0 { i.index_id as i64 == iid } else { *p as i64 + 1 == iid }
                    });
                    return Ok(ix
                        .and_then(|(_, i)| (kid >= 1).then(|| i.columns.get(kid as usize - 1)).flatten())
                        .map(|c| SqlValue::String(c.name.clone()))
                        .unwrap_or(SqlValue::Null));
                }
                let Some(c) = t.columns.iter().find(|c| c.is_identity) else {
                    return Ok(SqlValue::Null);
                };
                let v = match upper.as_str() {
                    "IDENT_SEED" => c.identity_seed,
                    "IDENT_CURRENT" if c.identity_has_generated => c.identity_current,
                    "IDENT_CURRENT" => c.identity_seed,
                    _ => c.identity_increment,
                };
                return Ok(SqlValue::Decimal { value: v as i128, scale: 0 });
            }
            // ADM: CURSOR_STATUS('local'|'global'|'variable', nome) => 1 aberto com linhas, 0 aberto vazio, -1 fechado, -3 inexistente.
            "CURSOR_STATUS" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let mut nm = eval_args.get(1).map(|v| v.to_string_repr()).unwrap_or_default();
                // CAT2: CURSOR_STATUS('variable','@c') resolve pelo valor da variável
                if eval_args.first().is_some_and(|v| v.to_string_repr().eq_ignore_ascii_case("variable")) {
                    nm = crate::procedural::resolve_cursor_key(session, &nm);
                }
                return Ok(SqlValue::I32(crate::procedural::cursor_status(session.session_id, &nm)));
            }
            // ADM: DATABASEPROPERTYEX lê o estado persistido (Status/Updateability/UserAccess/Recovery/Collation).
            "DATABASEPROPERTYEX" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.len() == 2 && !eval_args[0].is_null() && !eval_args[1].is_null() {
                    let prop = eval_args[1].to_string_repr().trim().to_ascii_lowercase();
                    let dbn = eval_args[0].to_string_repr();
                    let found = {
                        let cat = engine.catalog.lock().unwrap();
                        cat.get_database(&dbn).map(|d| {
                            (
                                d.state.desc().to_string(),
                                d.is_read_only,
                                d.user_access.clone(),
                                d.recovery_model.desc().to_string(),
                                d.collation_name.clone(),
                                d.compatibility_level,
                            )
                        })
                    };
                    let Some((st, ro, ua, rec, coll, compat)) = found else {
                        return Ok(SqlValue::Null);
                    };
                    let v = match prop.as_str() {
                        "status" => Some(SqlValue::String(st)),
                        "updateability" => Some(SqlValue::String(if ro { "READ_ONLY" } else { "READ_WRITE" }.into())),
                        "useraccess" => Some(SqlValue::String(ua)),
                        "recovery" => Some(SqlValue::String(rec)),
                        "collation" => Some(SqlValue::String(coll)),
                        "version" => Some(SqlValue::I32(cassql_core::version::DATABASE_INTERNAL_VERSION as i32)),
                        "compatibilitylevel" => Some(SqlValue::I32(compat as i32)),
                        "isreadonly" => Some(SqlValue::I32(ro as i32)),
                        _ => None,
                    };
                    if let Some(v) = v {
                        return Ok(v);
                    }
                }
                let fctx = build_func_context(engine, session);
                return eval_function("DATABASEPROPERTYEX", &eval_args, &fctx);
            }
            "LOGINPROPERTY" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.len() != 2 {
                    let fctx = build_func_context(engine, session);
                    return eval_function("LOGINPROPERTY", &eval_args, &fctx);
                }
                if eval_args[0].is_null() || eval_args[1].is_null() {
                    return Ok(SqlValue::Null);
                }
                let login_name = eval_args[0].to_string_repr();
                let prop = eval_args[1].to_string_repr().trim().to_ascii_lowercase();
                let Some(info) = engine.auth.get_login(&login_name) else {
                    return Ok(SqlValue::Null);
                };
                let now = cassql_core::det::now_utc();
                let is_locked = info.locked_until.is_some_and(|until| until > now);
                let val = match prop.as_str() {
                    "islocked" => SqlValue::I32(i32::from(is_locked)),
                    "badpasswordcount" => SqlValue::I32(info.failed_attempts as i32),
                    "ismustchange" => SqlValue::I32(i32::from(info.must_change)),
                    "isexpired" => SqlValue::I32(0),
                    "defaultdatabase" => SqlValue::String(info.default_database),
                    "defaultlanguage" => SqlValue::String("us_english".into()),
                    "lockouttime" => match info.locked_until {
                        Some(until) if until > now => SqlValue::datetime_micros(until.timestamp_micros()),
                        _ => SqlValue::Null,
                    },
                    _ => SqlValue::I32(0),
                };
                return Ok(val);
            }
            "DB_ID" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let target = if eval_args.is_empty() {
                    session.current_db.clone()
                } else if eval_args[0].is_null() {
                    return Ok(SqlValue::Null);
                } else {
                    eval_args[0].to_string_repr()
                };
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .get_database(&target)
                    .map(|d| SqlValue::I32(d.database_id))
                    .unwrap_or(SqlValue::Null));
            }
            "DB_NAME" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if eval_args.is_empty() {
                    return Ok(SqlValue::String(session.current_db.clone()));
                }
                if eval_args[0].is_null() {
                    return Ok(SqlValue::Null);
                }
                let id = eval_args[0].to_i64()? as i32;
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .list_databases()
                    .into_iter()
                    .find(|d| d.database_id == id)
                    .map(|d| SqlValue::String(d.name))
                    .unwrap_or(SqlValue::Null));
            }
            // SEC: funcoes de seguranca (IS_MEMBER/HAS_PERMS_BY_NAME/USER_NAME/SUSER_*...) refletem roles e permissoes reais
            "IS_SRVROLEMEMBER" | "IS_MEMBER" | "IS_ROLEMEMBER" | "HAS_PERMS_BY_NAME" | "USER_NAME" | "USER_ID"
            | "DATABASE_PRINCIPAL_ID" | "SUSER_ID" | "SUSER_NAME" | "SUSER_SNAME" | "SUSER_SID" | "ORIGINAL_LOGIN"
                if name.parts.len() == 1 =>
            {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if let Some(r) = crate::sec::function(engine, session, &upper, &eval_args) {
                    return r;
                }
            }
            "CONNECTIONPROPERTY" if name.parts.len() == 1 => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if let [value] = eval_args.as_slice() {
                    if cassql_core::det::current().is_some() {
                        return Ok(SqlValue::Null);
                    }
                    let property = value.to_string_repr().trim().to_ascii_lowercase();
                    let conn = engine.diag.connection(i32::from(session.session_id));
                    let val = match (property.as_str(), conn) {
                        ("auth_scheme", Some(c)) => SqlValue::String(c.auth_scheme),
                        ("net_transport", Some(_)) => SqlValue::String("TCP".into()),
                        ("protocol_type", Some(_)) => SqlValue::String("TSQL".into()),
                        ("client_net_address", Some(c)) if !c.client_net_address.is_empty() => SqlValue::String(c.client_net_address),
                        ("client_tcp_port", Some(c)) => c.client_tcp_port.map_or(SqlValue::Null, |p| SqlValue::I32(p.into())),
                        ("local_net_address", Some(c)) => c.local_net_address.map_or(SqlValue::Null, SqlValue::String),
                        ("local_tcp_port", Some(c)) if c.local_tcp_port != 0 => SqlValue::I32(c.local_tcp_port.into()),
                        _ => SqlValue::Null,
                    };
                    return Ok(val);
                }
            }
            // SEC: criptografia (chave simetrica aberta na sessao / frase-senha)
            "ENCRYPTBYKEY" | "DECRYPTBYKEY" | "ENCRYPTBYPASSPHRASE" | "DECRYPTBYPASSPHRASE" | "KEY_ID" | "KEY_GUID"
                if name.parts.len() == 1 =>
            {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if let Some(r) = crate::sec::crypto_function(engine, session, &upper, &eval_args) {
                    return r;
                }
            }
            "IS_SRVROLEMEMBER" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let Some(role_val) = eval_args.first() else {
                    return Ok(SqlValue::Null);
                };
                if role_val.is_null() {
                    return Ok(SqlValue::Null);
                }
                let role = role_val.to_string_repr();
                let login = eval_args
                    .get(1)
                    .filter(|v| !v.is_null())
                    .map(|v| v.to_string_repr())
                    .unwrap_or_else(|| session.login_name.clone());
                let is_member = if let Some(info) = engine.auth.get_login(&login) {
                    info.server_roles
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(&role) || r.eq_ignore_ascii_case("sysadmin"))
                        || role.eq_ignore_ascii_case("public")
                } else {
                    login.eq_ignore_ascii_case("sa")
                };
                return Ok(SqlValue::I32(if is_member { 1 } else { 0 }));
            }
            "IS_MEMBER" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let Some(role_val) = eval_args.first() else {
                    return Ok(SqlValue::Null);
                };
                if role_val.is_null() {
                    return Ok(SqlValue::Null);
                }
                let role = role_val.to_string_repr();
                let is_sysadmin = engine
                    .auth
                    .get_login(&session.login_name)
                    .map(|info| {
                        info.server_roles
                            .iter()
                            .any(|r| r.eq_ignore_ascii_case("sysadmin"))
                    })
                    .unwrap_or_else(|| session.login_name.eq_ignore_ascii_case("sa"));
                let is_member = is_sysadmin
                    || role.eq_ignore_ascii_case("public")
                    || role.eq_ignore_ascii_case("db_owner");
                return Ok(SqlValue::I32(if is_member { 1 } else { 0 }));
            }
            "HAS_PERMS_BY_NAME" => {
                let _eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let is_sysadmin = engine
                    .auth
                    .get_login(&session.login_name)
                    .map(|info| {
                        info.server_roles
                            .iter()
                            .any(|r| r.eq_ignore_ascii_case("sysadmin"))
                    })
                    .unwrap_or_else(|| session.login_name.eq_ignore_ascii_case("sa"));
                return Ok(SqlValue::I32(if is_sysadmin { 1 } else { 0 }));
            }
            "HAS_DBACCESS" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let Some(db_val) = eval_args.first() else {
                    return Ok(SqlValue::Null);
                };
                if db_val.is_null() {
                    return Ok(SqlValue::Null);
                }
                let db_name = db_val.to_string_repr();
                let exists = engine.catalog.lock().unwrap().database_exists(&db_name);
                let access = exists && crate::sec::check_foreign_db(engine, session, &db_name).is_ok();
                return Ok(SqlValue::I32(if access { 1 } else { 0 }));
            }
            // ponytail: o valor nao carrega o tipo SQL; so literais N'..' e REPLICATE de literal sao
            // tratados aqui (DATALENGTH em bytes UTF-16; REPLICATE limitado a 8000/4000 sem tipo max).
            "DATALENGTH" if args.len() == 1 && matches!(&args[0], FunctionArg::Expr(Expr::Literal(Literal::NString(_)))) => {
                if let FunctionArg::Expr(Expr::Literal(Literal::NString(s))) = &args[0] {
                    return Ok(SqlValue::I32((s.encode_utf16().count() * 2) as i32));
                }
            }
            "REPLICATE" if args.len() == 2 && matches!(&args[0], FunctionArg::Expr(Expr::Literal(Literal::String(_) | Literal::NString(_)))) => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let fctx = build_func_context(engine, session);
                let v = eval_function("REPLICATE", &eval_args, &fctx)?;
                let cap = if matches!(&args[0], FunctionArg::Expr(Expr::Literal(Literal::NString(_)))) { 4000 } else { 8000 };
                return Ok(match v {
                    SqlValue::String(s) if s.chars().count() > cap => SqlValue::String(s.chars().take(cap).collect()),
                    other => other,
                });
            }
            "DATEADD" | "DATEDIFF" | "DATEDIFF_BIG" | "DATEPART" | "DATENAME" | "DATETRUNC" | "DATE_BUCKET" => {
                // First argument in SQL Server is an unquoted datepart identifier (e.g. day, month, year)
                let mut eval_args = Vec::with_capacity(args.len());
                for (idx, a) in args.iter().enumerate() {
                    match a {
                        FunctionArg::Expr(Expr::Identifier(part)) if idx == 0 => {
                            eval_args.push(SqlValue::String(part.clone()));
                        }
                        FunctionArg::Expr(e) => {
                            eval_args.push(eval_expr(engine, session, e, row, ctes, overrides)?);
                        }
                        FunctionArg::Star => {
                            return Err(CasError::Invalid(format!("{} does not accept '*'", upper)));
                        }
                    }
                }
                let fctx = build_func_context(engine, session);
                return eval_function(&upper, &eval_args, &fctx);
            }
            _ => {}
        }
    }

    // 3. Evaluate arguments
    let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;

    // 4. User-defined scalar function lookup in catalog (check if schema-qualified OR exists in dbo)
    {
        let db = name.database().unwrap_or(session.names_db.as_ref().unwrap_or(&session.current_db)).to_string();
        let schema = name.schema().unwrap_or("dbo").to_string();
        let udf_opt = {
            let cat = engine.catalog.lock().unwrap();
            cat.get_function_in_db(&db, &schema, fname).cloned()
        };
        if let Some(udf) = udf_opt {
            // RT2: argumento DEFAULT em funcao escalar de usuario => default declarado do parametro.
            let mut eval_args = eval_args;
            for (i, a) in args.iter().enumerate() {
                if matches!(a, FunctionArg::Expr(Expr::Default)) && i < eval_args.len() {
                    eval_args[i] = SqlValue::String(procedural::DEFAULT_ARG_MARK.to_string());
                }
            }
            crate::sec::check_foreign_object(engine, session, (&udf.database, &udf.schema, &udf.name), cassql_auth::Permission::Execute)?;
            return crate::sec::in_module(engine, session, &udf.database, &udf.definition_sql, |s| {
                procedural::exec_scalar_udf(engine, s, &udf, &eval_args)
            });
        }
    }

    // P3: VECTOR_DISTANCE (SQL Server 2025).
    if upper == "VECTOR_DISTANCE" {
        return vector_distance(&eval_args);
    }
    if matches!(upper.as_str(), "VECTOR_NORM" | "VECTOR_NORMALIZE" | "VECTORPROPERTY") {
        return vector_scalar(&upper, &eval_args);
    }

    // 5. Dispatch to cassql-funcs built-in library
    let mut fctx = build_func_context_for(engine, session, &upper);
    // fuzzy do SQL Server 2025: `COLLATE` num argumento escolhe a collation da comparação (a página indica esse caminho);
    // antes valia sempre a da sessão e `EDIT_DISTANCE('ABC' COLLATE Latin1_General_BIN2, 'abc')` dava 0
    if upper.starts_with("EDIT_DISTANCE") || upper.starts_with("JARO_WINKLER_") {
        let explicitas: Vec<(Collation, &str)> = args
            .iter()
            .filter_map(|a| match a {
                FunctionArg::Expr(Expr::Collate { collation, .. }) => Collation::from_name(collation).map(|c| (c, collation.as_str())),
                _ => None,
            })
            .collect();
        if let Some(&(c, nome)) = explicitas.first() {
            // dois `COLLATE` explícitos diferentes: conflito, como no SQL Server (Neo r14).
            // ponytail: o texto do 468 cita a operação; aqui vai o nome da função.
            // por NOME: `SQL_Latin1_General_CP1_CI_AS` e `Latin1_General_CI_AS` caem na mesma regra aqui, mas são collations
            // diferentes para o SQL Server (Neo r15)
            if let Some(&(_, outro)) = explicitas.iter().find(|(_, n)| !n.eq_ignore_ascii_case(nome)) {
                return Err(CasError::Sql {
                    number: 468,
                    message: format!("Cannot resolve the collation conflict between \"{outro}\" and \"{nome}\" in the {upper} operation."),
                });
            }
            fctx.collation = c;
        }
    }
    eval_function(&upper, &eval_args, &fctx)
}

fn eval_func_args(
    engine: &Engine,
    session: &mut SessionState,
    args: &[FunctionArg],
    row: &RowContext<'_>,
    ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>,
) -> CasResult<Vec<SqlValue>> {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        match a {
            FunctionArg::Expr(e) => {
                out.push(eval_expr(engine, session, e, row, ctes, overrides)?);
            }
            FunctionArg::Star => {
                out.push(SqlValue::I32(1));
            }
        }
    }
    Ok(out)
}

/// Applies compound assignment operator (`=`, `+=`, `-=`, `*=`, `/=`, `%=`, `&=`, `|=`, `^=`).
pub fn apply_assign_op(cur: &SqlValue, op: AssignOp, rhs: &SqlValue) -> CasResult<SqlValue> {
    match op {
        AssignOp::Eq => Ok(rhs.clone()),
        AssignOp::PlusEq => cur.add(rhs),
        AssignOp::MinusEq => cur.sub(rhs),
        AssignOp::StarEq => cur.mul(rhs),
        AssignOp::SlashEq => cur.div(rhs),
        AssignOp::ModEq => cur.rem(rhs),
        AssignOp::BitAndEq => {
            if cur.is_null() || rhs.is_null() {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::I64(cur.to_i64()? & rhs.to_i64()?))
            }
        }
        AssignOp::BitOrEq => {
            if cur.is_null() || rhs.is_null() {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::I64(cur.to_i64()? | rhs.to_i64()?))
            }
        }
        AssignOp::BitXorEq => {
            if cur.is_null() || rhs.is_null() {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::I64(cur.to_i64()? ^ rhs.to_i64()?))
            }
        }
        // SQL Server 2025 `||=`: mesma regra do `||` (NULL de qualquer lado = NULL, ignora CONCAT_NULL_YIELDS_NULL)
        AssignOp::ConcatEq => eval_concat_pipes(cur, rhs),
    }
}

fn is_wide_int(v: &SqlValue) -> bool {
    match v {
        SqlValue::I64(_) => true,
        SqlValue::Bytes(b) => b.len() > 4,
        _ => false,
    }
}

/// Canonical string key for an AST expression (used for aggregate/window override lookup).
pub fn expr_key(expr: &Expr) -> String {
    format!("{:?}", expr)
}

/// Total ordering of `SqlValue` matching SQL Server `ORDER BY` semantics:
/// `NULL` sorts FIRST in ascending order (`NULL < any non-null value`).
pub fn sql_value_cmp(a: &SqlValue, b: &SqlValue, collation: Collation) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => match sql_cmp(a, b, collation) {
            Ok(Some(ord)) => ord,
            _ => a.to_string_repr().cmp(&b.to_string_repr()),
        },
    }
}

/// Equality used for `GROUP BY`, `DISTINCT`, `UNION`, `INTERSECT`, `EXCEPT` (NULL == NULL).
pub fn sql_value_eq_for_grouping(a: &SqlValue, b: &SqlValue, collation: Collation) -> bool {
    match (a.is_null(), b.is_null()) {
        (true, true) => true,
        (true, false) | (false, true) => false,
        (false, false) => matches!(sql_eq(a, b, collation), Ok(SqlBool::True)),
    }
}

fn fold_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ę' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ī' => 'i',
        'ñ' | 'ń' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' => 'u',
        'ý' | 'ÿ' => 'y',
        'š' | 'ś' => 's',
        'ž' | 'ź' | 'ż' => 'z',
        other => other,
    }
}

/// Collation de uma expressao de agrupamento: `expr COLLATE x` usa x, senao a da sessao.
pub fn expr_group_collation(e: &Expr, default: Collation) -> Collation {
    extract_collation(e).unwrap_or(default)
}

/// Chave de grupo com uma collation por coluna (GROUP BY / DISTINCT com `COLLATE`).
pub fn sql_value_group_key_multi(vals: &[SqlValue], colls: &[Collation], default: Collation) -> Vec<u8> {
    let mut buf = Vec::with_capacity(vals.len() * 12);
    for (i, v) in vals.iter().enumerate() {
        buf.extend(sql_value_group_key(std::slice::from_ref(v), colls.get(i).copied().unwrap_or(default)));
    }
    buf
}

/// Produces a deterministic hashable byte key for a tuple of `SqlValue`s under `collation`.
/// Used by Hash Join, GROUP BY, DISTINCT, and set operations.
pub fn sql_value_group_key(vals: &[SqlValue], collation: Collation) -> Vec<u8> {
    let mut buf = Vec::with_capacity(vals.len() * 12);
    for v in vals {
        match v {
            // QRY: CI_AI dobra tambem os acentos na chave (Álvaro == alvaro).
            SqlValue::String(s) if collation == Collation::SqlLatin1GeneralCp1CiAi => {
                let norm: String = s.trim_end_matches(' ').to_lowercase().chars().map(fold_accent).collect();
                encode_sql_value(&SqlValue::String(norm), &mut buf);
            }
            SqlValue::String(s) if !collation.is_case_sensitive() => {
                let norm = s.trim_end_matches(' ').to_lowercase();
                encode_sql_value(&SqlValue::String(norm), &mut buf);
            }
            SqlValue::String(s) if !collation.is_binary() => {
                let norm = s.trim_end_matches(' ').to_string();
                encode_sql_value(&SqlValue::String(norm), &mut buf);
            }
            SqlValue::Bool(b) => {
                encode_sql_value(&SqlValue::I64(if *b { 1 } else { 0 }), &mut buf);
            }
            other => {
                encode_sql_value(other, &mut buf);
            }
        }
    }
    buf
}

/// Resolves a dotted string like `"dbo.MySeq"` or `"mydb.sales.MySeq"` into `(db, schema, name)`.
pub fn resolve_three_part_str(current_db: &str, raw: &str) -> (String, String, String) {
    let parts: Vec<String> = raw
        .split('.')
        .map(|p| p.trim().trim_start_matches('[').trim_end_matches(']').to_string())
        .collect();
    match parts.as_slice() {
        [name] => (current_db.to_string(), "dbo".to_string(), name.clone()),
        [schema, name] => (
            current_db.to_string(),
            if schema.is_empty() { "dbo".to_string() } else { schema.clone() },
            name.clone(),
        ),
        [db, schema, name] => (
            if db.is_empty() { current_db.to_string() } else { db.clone() },
            if schema.is_empty() { "dbo".to_string() } else { schema.clone() },
            name.clone(),
        ),
        _ => {
            let n = parts.len();
            (
                parts[n - 3].clone(),
                if parts[n - 2].is_empty() {
                    "dbo".to_string()
                } else {
                    parts[n - 2].clone()
                },
                parts[n - 1].clone(),
            )
        }
    }
}

/// Resolves an `ObjectName` with optional synonym indirection in the catalog.
pub fn resolve_object_with_synonym(
    cat: &CatalogManager,
    current_db: &str,
    obj: &ObjectName,
) -> (String, String, String) {
    let mut db = obj.database().unwrap_or(current_db).to_string();
    let mut schema = obj
        .schema()
        .filter(|s| !s.is_empty())
        .unwrap_or("dbo")
        .to_string();
    let mut name = obj.name().to_string();

    // Follow up to 4 levels of synonym indirection
    for _ in 0..4 {
        if let Some(syn) = cat.get_synonym_in_db(&db, &schema, &name) {
            let (nd, ns, nn) = resolve_three_part_str(&db, &syn.target_name);
            db = nd;
            schema = ns;
            name = nn;
        } else {
            break;
        }
    }
    (db, schema, name)
}
