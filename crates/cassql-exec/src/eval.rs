use crate::{procedural, query, CteMap, Engine, ResultSet, SessionState};
use cassql_catalog::CatalogManager;
use cassql_core::{CasError, CasResult};
use cassql_funcs::{eval_function, FuncContext};
use cassql_plan::{
    function_literals, infer_binary_type, infer_literal_type, integer_literal_type, merge_branch_types, BindContext, Binder,
    BoundColumn, BoundTableRef,
};
use cassql_sql_lexer::{tokenize_spanned, Token};
use cassql_sql_parser::{
    AssignOp, BinOp, DataType, Expr, FunctionArg, Literal, MaxOrLen, ObjectName, Quantifier, Query,
    UnaryOp,
};
use cassql_storage::encode_sql_value;
use cassql_types::{
    cast, sql_cmp, sql_eq, sql_ge, sql_gt, sql_le, sql_lt, sql_ne,
    Collation, SqlBool, SqlType, SqlValue,
};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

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
    ha: Option<Arc<cassql_catalog::system_views::HaStatus>>,
}

thread_local! {
    static SUBQ_CACHE: std::cell::RefCell<SubqCache> = std::cell::RefCell::new(SubqCache::default());
    static BINARY_TEXT_TYPES: std::cell::RefCell<Option<BinaryTextTypes>> = const { std::cell::RefCell::new(None) };
}

#[derive(Default)]
struct BinaryTextTypes {
    // A referência mantém a identidade do AST válida até o fim da instrução.
    subqueries: HashMap<usize, (Arc<Query>, SqlType)>,
    functions: HashMap<String, HashMap<Vec<String>, UnicodeText>>,
    // Separado de `subqueries`: a inferência CLR liga sem as CTEs.
    udt_subqueries: HashMap<usize, (Arc<Query>, Option<cassql_types::ClrUdtType>)>,
}

pub(crate) struct BinaryTextScope(Option<BinaryTextTypes>);

impl BinaryTextScope {
    pub(crate) fn enter() -> Self {
        Self(BINARY_TEXT_TYPES.with(|cache| cache.replace(Some(BinaryTextTypes::default()))))
    }
}

impl Drop for BinaryTextScope {
    fn drop(&mut self) {
        BINARY_TEXT_TYPES.with(|cache| cache.replace(self.0.take()));
    }
}

fn bound_text_column(name: &str, data_type: SqlType) -> BoundColumn {
    BoundColumn {
        name: name.to_string(), table_alias: None, data_type, nullable: true,
        is_pk: false, is_identity: false, is_computed: false, has_default: false, ordinal: 0,
    }
}

fn bind_text_row(row: &RowContext<'_>) -> Vec<BoundTableRef> {
    let mut tables: Vec<BoundTableRef> = Vec::new();
    for col in &row.columns {
        let alias = col.table_alias.as_deref().unwrap_or("");
        let (schema, name) = alias.rsplit_once('.').unwrap_or(("", alias));
        let index = tables.iter().position(|t| t.name.eq_ignore_ascii_case(name) && t.schema.eq_ignore_ascii_case(schema));
        let index = index.unwrap_or_else(|| {
            tables.push(BoundTableRef {
                schema: schema.to_string(), name: name.to_string(), alias: None,
                columns: Vec::new(), is_system_view: false,
            });
            tables.len() - 1
        });
        let columns = &mut tables[index].columns;
        if !columns.iter().any(|c| c.name.eq_ignore_ascii_case(&col.column_name)) {
            let ty = if let Some(ty) = &col.clr_type { SqlType::ClrUdt(Box::new((**ty).clone())) }
                else { match col.unicode {
                    UnicodeText::None => col.exact.clone().filter(|_| !cassql_core::det::is_active()).unwrap_or(SqlType::SqlVariant),
                    UnicodeText::Bounded => SqlType::NVarChar { max: Some(4000) },
                    UnicodeText::Max => SqlType::NVarChar { max: None },
                } };
            columns.push(bound_text_column(&col.column_name, ty));
        }
    }
    tables
}

fn scalar_subquery_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, ctes: &CteMap, query: &Arc<Query>) -> SqlType {
    let key = Arc::as_ptr(query) as usize;
    if let Some(ty) = BINARY_TEXT_TYPES.with(|cache| {
        let cache = cache.borrow();
        cache.as_ref()?.subqueries.get(&key).map(|(_, ty)| ty.clone())
    }) {
        return ty;
    }

    let ty = bind_subquery_type(engine, session, row, ctes, query).unwrap_or(SqlType::SqlVariant);
    BINARY_TEXT_TYPES.with(|cache| {
        if let Some(cache) = cache.borrow_mut().as_mut() { cache.subqueries.insert(key, (query.clone(), ty.clone())); }
    });
    ty
}

fn bind_subquery_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, ctes: &CteMap, query: &Query) -> CasResult<SqlType> {
    let mut context = BindContext::new();
    for (name, (table, _)) in &session.temp_tables {
        context.add_cte(name, table.columns.iter().enumerate().map(|(i, c)| BoundColumn::from_catalog_meta(c, None, i)).collect());
    }
    for (name, rs) in ctes {
        context.add_cte(name, rs.columns.iter().map(|c| bound_text_column(&c.name, c.sql_type.clone())).collect());
    }
    for (name, value) in &session.variables {
        if let (Some(name), SqlValue::String(ty)) = (name.strip_prefix("decl:").or_else(|| name.strip_prefix("param:")), value) {
            context.declare_variable(name, parse_sql_type_str(ty));
        } else if let Some(name) = name.strip_prefix("udt:") {
            if let Some(ty) = procedural::clr_var_type(&session.variables, name) { context.declare_variable(name, SqlType::ClrUdt(Box::new(ty))); }
        }
    }
    // RowContext informa a classe Unicode e o tipo numérico exato das colunas externas, sem os demais tipos declarados.
    let mut scopes = vec![row];
    while let Some(outer) = scopes.last().and_then(|row| row.outer) {
        scopes.push(outer);
    }
    for row in scopes.into_iter().rev() {
        context.push_outer_scope(bind_text_row(row));
    }
    let catalog = engine.catalog.lock().unwrap();
    let query = Binder::new(&catalog, session.names_db.as_ref().unwrap_or(&session.current_db)).for_division().bind_query_with_context(query, &context)?;
    Ok(match query.output_columns.as_slice() { [column] => column.data_type.clone(), _ => SqlType::SqlVariant })
}

fn scalar_subquery_udt(engine: &Engine, session: &SessionState, row: &RowContext<'_>, query: &Arc<Query>) -> Option<cassql_types::ClrUdtType> {
    let key = Arc::as_ptr(query) as usize;
    if let Some(ty) = BINARY_TEXT_TYPES.with(|cache| cache.borrow().as_ref()?.udt_subqueries.get(&key).map(|(_, ty)| ty.clone())) {
        return ty;
    }
    let ty = match bind_subquery_type(engine, session, row, &CteMap::new(), query) {
        Ok(SqlType::ClrUdt(ty)) => Some(*ty),
        _ => None,
    };
    BINARY_TEXT_TYPES.with(|cache| {
        if let Some(cache) = cache.borrow_mut().as_mut() { cache.udt_subqueries.insert(key, (query.clone(), ty.clone())); }
    });
    ty
}

fn scalar_function_unicode(engine: &Engine, session: &SessionState, name: &ObjectName) -> UnicodeText {
    let db = name.database().unwrap_or(session.names_db.as_ref().unwrap_or(&session.current_db));
    if let Some(unicode) = BINARY_TEXT_TYPES.with(|cache| {
        let cache = cache.borrow();
        cache.as_ref()?.functions.get(db)?.get(name.parts.as_slice()).copied()
    }) {
        return unicode;
    }
    let schema = name.schema().unwrap_or("dbo");
    let unicode = engine.catalog.lock().unwrap().get_function_in_db(db, schema, name.name())
        .filter(|f| f.kind == cassql_catalog::FunctionKind::Scalar).map_or(UnicodeText::None, |f| unicode_type(&f.return_type));
    BINARY_TEXT_TYPES.with(|cache| {
        if let Some(cache) = cache.borrow_mut().as_mut() {
            cache.functions.entry(db.to_string()).or_default().insert(name.parts.clone(), unicode);
        }
    });
    unicode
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
                c.ha = None;
            }
        });
    }
}

/// As views consultadas pela mesma instrução partilham uma amostra, inclusive em junções.
pub(crate) fn ha_sample(source: &crate::HaStatusSource) -> Option<Arc<cassql_catalog::system_views::HaStatus>> {
    SUBQ_CACHE.with_borrow_mut(|cache| {
        if cache.depth == 0 { return source().map(Arc::new); }
        if cache.ha.is_none() { cache.ha = source().map(Arc::new); }
        cache.ha.clone()
    })
}

/// Cache à parte durante a chamada de uma função: o resultado de uma subconsulta do corpo depende
/// dos argumentos daquela chamada. Devolve o cache de quem chamou quando sai de escopo.
pub(crate) struct SubqIsolated(SubqCache);

impl SubqIsolated {
    pub(crate) fn enter() -> Self {
        Self(SUBQ_CACHE.with(|c| std::mem::take(&mut *c.borrow_mut())))
    }
}

impl Drop for SubqIsolated {
    fn drop(&mut self) {
        SUBQ_CACHE.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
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

/// `NEWID` ou `CRYPT_GEN_RANDOM` em qualquer nível da árvore da subconsulta.
// ponytail: procura no texto de depuração, por não haver visitante da AST; não vê o que está dentro de uma visão.
fn calls_random(query: &cassql_sql_parser::Query) -> bool {
    let tree = format!("{query:?}").to_ascii_lowercase();
    ["newid", "crypt_gen_random"].iter().any(|name| tree.contains(&format!("function {{ name: objectname {{ parts: [\"{name}\"]")))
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
        // Valor novo a cada linha: entra no cache como a correlacionada, e a árvore é examinada uma vez só.
        None if active && calls_random(subquery) => {
            SUBQ_CACHE.with(|c| c.borrow_mut().map.insert(ptr, SubqEntry { query: subquery.clone(), result: None }));
        }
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
    pub unicode: UnicodeText,
    /// Tipo da coluna inteira, `decimal` ou `money`.
    pub exact: Option<SqlType>,
    pub clr_type: Option<Arc<cassql_types::ClrUdtType>>,
}

#[cfg(test)]
#[test]
fn clone_do_vinculo_compartilha_metadados_clr() {
    let ty = Arc::new(cassql_types::ClrUdtType { database: "ClrDemo".into(), schema: "dbo".into(),
        name: "Ponto".into(), assembly_qualified_name: "Ponto, Exemplo".into(), maximum: 9, byte_ordered: true });
    let binding = ColumnBinding { table_alias: None, column_name: "p".into(), unicode: UnicodeText::None, exact: None, clr_type: Some(ty.clone()) };
    assert!(Arc::ptr_eq(binding.clone().clr_type.as_ref().unwrap(), &ty));
}

/// Distingue texto ANSI, Unicode de tamanho limitado e Unicode sem esse limite.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnicodeText {
    #[default]
    None,
    Bounded,
    Max,
}

pub(crate) fn unicode_sql_type(t: &SqlType) -> UnicodeText {
    match t {
        SqlType::NVarChar { max: Some(_) } | SqlType::NChar { .. } => UnicodeText::Bounded,
        SqlType::NVarChar { max: None } | SqlType::Xml => UnicodeText::Max,
        _ => UnicodeText::None,
    }
}

pub(crate) fn exact_sql_type(t: &SqlType) -> Option<SqlType> {
    matches!(t, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Decimal { .. }
        | SqlType::Numeric { .. } | SqlType::Money | SqlType::SmallMoney).then(|| t.clone())
}

pub(crate) fn exact_type(type_name: &str) -> Option<SqlType> {
    exact_sql_type(&parse_sql_type_str(type_name))
}

/// O mesmo que `unicode_sql_type`, pelo nome do tipo no catálogo.
pub(crate) fn unicode_type(type_name: &str) -> UnicodeText {
    let (base, size) = type_name.split_once('(').unwrap_or((type_name, ""));
    match base.trim().trim_matches(['[', ']']).to_ascii_lowercase().as_str() {
        "nvarchar" if size.trim_end().trim_end_matches(')').trim().eq_ignore_ascii_case("max") => UnicodeText::Max,
        "nvarchar" | "nchar" | "sysname" => UnicodeText::Bounded,
        "ntext" | "xml" => UnicodeText::Max,
        _ => UnicodeText::None,
    }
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

    /// Se a coluna é nvarchar/nchar/xml; acha-a na mesma ordem de `resolve_unqualified`/`resolve_qualified`.
    fn unicode(&self, parts: &[String]) -> UnicodeText {
        self.binding(parts).map_or(UnicodeText::None, |c| c.unicode)
    }

    fn binding(&self, parts: &[String]) -> Option<&ColumnBinding> {
        let col_name = parts.last()?;
        let tbl_name = parts.len().checked_sub(2).map(|i| &parts[i]);
        let found = self.columns.iter().find(|c| {
            c.column_name.eq_ignore_ascii_case(col_name)
                && tbl_name.is_none_or(|t| {
                    c.table_alias.as_ref().is_some_and(|a| {
                            a.eq_ignore_ascii_case(t) || a.rsplit_once('.').is_some_and(|(_, s)| s.eq_ignore_ascii_case(t))
                        })
                })
        });
        found.or_else(|| self.outer.and_then(|o| o.binding(parts)))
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

    fn resolves_qualified(&self, parts: &[String]) -> bool {
        let [.., table, name] = parts else { return false };
        self.columns.iter().any(|col| col.column_name.eq_ignore_ascii_case(name) && col.table_alias.as_deref().is_some_and(|alias|
            alias.eq_ignore_ascii_case(table) || alias.rsplit_once('.').is_some_and(|(_, short)| short.eq_ignore_ascii_case(table))))
            || self.outer.is_some_and(|outer| outer.resolves_qualified(parts))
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
        SqlType::ClrUdt(ty) => format!("[{}].[{}]", ty.schema.replace(']', "]]"), ty.name.replace(']', "]]")),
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
            if let Some((target, op, member, arguments)) = encoded_udt_member(name, args) {
                let args = arguments.iter().filter_map(|arg| match arg {
                    FunctionArg::Expr(expr) => Some(expr_to_sql(expr)),
                    FunctionArg::Star => None,
                }).collect::<Vec<_>>().join(", ");
                let target = expr_to_sql(&target);
                let member = member.replace(']', "]]");
                return match op {
                    ClrUdtOp::Get => format!("({target}).[{member}]"),
                    ClrUdtOp::Static => format!("{target}::[{member}]({args})"),
                    _ => format!("({target}).[{member}]({args})"),
                };
            }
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
        // O script de diagramas do SSMS omite a vírgula antes da restrição de tabela: `definition varbinary(max) CONSTRAINT UK UNIQUE (a, b)`.
        if i > 0 && matches!(toks[i].token, Token::Constraint) && !matches!(toks[i - 1].token, Token::Comma | Token::LParen | Token::Add)
            && matches!(toks[i + 2].token, Token::Unique) && matches!(toks[i + 3].token, Token::LParen)
        {
            let start = toks[i].span.offset;
            replacements.push((start, start, ", ".into()));
        }
        // Dicas de tabela sem vírgula, como o designer do SSMS copia os dados ao recriar a tabela: `WITH (HOLDLOCK TABLOCKX)`.
        if matches!(toks[i].token, Token::With) && matches!(toks[i + 1].token, Token::LParen) {
            let hint = |j: usize| toks.get(j).and_then(|t| token_ident_text(&t.token)).is_some_and(|word| {
                ["HOLDLOCK", "NOLOCK", "PAGLOCK", "READPAST", "ROWLOCK", "SERIALIZABLE", "TABLOCK", "TABLOCKX", "UPDLOCK", "XLOCK"]
                    .iter().any(|known| word.eq_ignore_ascii_case(known))
            });
            let mut j = i + 2;
            while hint(j) && hint(j + 1) {
                j += 1;
                let start = toks[j].span.offset;
                replacements.push((start, start, ", ".into()));
            }
        }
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
                if let Some((current, true)) = crate::identity_state(&cat, session, &tbl) {
                    ident_current.insert(format!("{}.{}", tbl.schema, tbl.name), current);
                    ident_current.insert(tbl.name.clone(), current);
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
        version: session.server_version,
        collation: session.collation,
        ident_current,
        date_first: session.date_first, // TYP:
        date_format: session.date_format.clone(), // TYP:
        data_dir: engine.data_dir.display().to_string(),
        compat_level,
        hadr_enabled: func.eq_ignore_ascii_case("SERVERPROPERTY") && engine.ha_status_source().is_some(),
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
        Expr::CompoundIdentifier(parts) => {
            if let Some(value) = row.resolve_qualified(parts) { return Ok(value); }
            if parts.len() >= 2 {
                let target = udt_receiver(&parts[..parts.len() - 1]);
                if udt_expr_type(engine, session, row, &target)?.is_some() {
                    return eval_udt_member(engine, session, row, ctes, overrides, &target,
                        cassql_platform::clr_host::ClrUdtOp::Get, &parts[parts.len() - 1], &[]);
                }
            }
            eval_compound_identifier_expr(parts, row)
        }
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
            let ty = udt_expr_type(engine, session, row, left)?;
            let sub = run_subquery(engine, session, subquery, ctes, row)?;
            eval_quantified_compare(engine, session, (lv, ty.as_ref()), *op, *quantifier, &sub.rs, collation)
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
            } else if let (SqlValue::I8(b), false) = (&v, cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2()) {
                Ok(SqlValue::I8(!b))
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
    let lty = value_udt_type(engine, session, row, left, &lv)?;
    let rty = value_udt_type(engine, session, row, right, &rv)?;
    let (lv, rv) = udt_comparison(engine, session, op, (lv, lty.as_ref()), (rv, rty.as_ref()))?;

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
        BinOp::Div => lv.div_typed(&rv, || (operand_type(engine, session, row, ctes, left), operand_type(engine, session, row, ctes, right))),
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

pub(super) fn check_udt_order(ty: Option<&cassql_types::ClrUdtType>, clause: &str) -> CasResult<()> {
    if let Some(ty) = ty.filter(|ty| !ty.byte_ordered) {
        let (number, message) = if clause == "DISTINCT" {
            (421, format!("O tipo '{}' não pode ser selecionado como DISTINCT, pois não é comparável.", ty.name))
        } else {
            (249, format!("O tipo '{}' não é comparável. Não pode ser usado em {clause}.", ty.name))
        };
        return Err(CasError::Sql { number, message });
    }
    Ok(())
}

pub(super) fn udt_comparison_error(ty: &cassql_types::ClrUdtType, op: BinOp) -> CasError {
    CasError::Sql { number: 403, message: format!("Operador {op:?} inválido para o tipo CLR '{}'.", ty.name) }
}

pub(super) fn udt_mismatch() -> CasError {
    CasError::Sql { number: 402, message: "Tipos incompatíveis na comparação de valores CLR.".into() }
}

fn udt_comparison(engine: &Engine, session: &SessionState, op: BinOp,
    (mut left, lty): (SqlValue, Option<&cassql_types::ClrUdtType>),
    (mut right, rty): (SqlValue, Option<&cassql_types::ClrUdtType>)) -> CasResult<(SqlValue, SqlValue)> {
    if let Some(ty) = lty.or(rty) {
        if !matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge) || !ty.byte_ordered {
            return Err(udt_comparison_error(ty, op));
        }
        if lty.zip(rty).is_some_and(|(left, right)| left != right) {
            return Err(udt_mismatch());
        }
        if lty.is_none() && !left.is_null() { left = crate::clr::coerce_udt(engine, session, ty, left)?; }
        if rty.is_none() && !right.is_null() { right = crate::clr::coerce_udt(engine, session, ty, right)?; }
    }
    Ok((left, right))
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
    let (lty, rty) = (value_udt_type(engine, session, row, left, &lv)?, value_udt_type(engine, session, row, right, &rv)?);
    let (lv, rv) = udt_comparison(engine, session, BinOp::Eq, (lv, lty.as_ref()), (rv, rty.as_ref()))?;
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
    let tv = eval_expr(engine, session, target, row, ctes, overrides)?;
    let ty = value_udt_type(engine, session, row, target, &tv)?;
    check_udt_order(ty.as_ref(), "IN")?;
    let item_types = if ty.is_some() {
        let types = list.iter().map(|expr| udt_expr_type(engine, session, row, expr)).collect::<CasResult<Vec<_>>>()?;
        for item_type in types.iter().flatten() {
            check_udt_order(Some(item_type), "IN")?;
            if ty.as_ref().is_some_and(|ty| ty != item_type) { return Err(udt_mismatch()); }
        }
        Some(types)
    } else { None };
    let collation = session.collation;
    if tv.is_null() {
        return Ok(SqlValue::Null);
    }
    let in_coll = extract_collation(target).unwrap_or(collation);
    let mut has_unknown = false;
    for (index, item) in list.iter().enumerate() {
        let iv = eval_expr(engine, session, item, row, ctes, overrides)?;
        let inferred;
        let item_ty = if let Some(types) = &item_types { types[index].as_ref() }
            else { inferred = value_udt_type(engine, session, row, item, &iv)?; inferred.as_ref() };
        let collation = extract_collation(item).unwrap_or(in_coll);
        let equal = if ty.is_some() || item_ty.is_some() {
            let (left, right) = udt_comparison(engine, session, BinOp::Eq, (tv.clone(), ty.as_ref()), (iv, item_ty))?;
            sql_eq(&left, &right, collation)?
        } else { sql_eq(&tv, &iv, collation)? };
        match equal {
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
    let tv = eval_expr(engine, session, target, row, ctes, overrides)?;
    let ty = value_udt_type(engine, session, row, target, &tv)?;
    check_udt_order(ty.as_ref(), "IN")?;
    let collation = session.collation;
    let sub = run_subquery(engine, session, subquery, ctes, row)?;
    let rs = &sub.rs;
    let rhs_ty = match rs.columns.first().map(|col| &col.sql_type) { Some(SqlType::ClrUdt(ty)) => Some(ty.as_ref()), _ => None };
    check_udt_order(rhs_ty, "IN")?;
    if ty.as_ref().zip(rhs_ty).is_some_and(|(left, right)| left != right) { return Err(udt_mismatch()); }
    if rs.rows.is_empty() {
        return Ok(SqlValue::Bool(negated));
    }
    if tv.is_null() {
        return Ok(SqlValue::Null);
    }
    // QRY: indice hash do resultado (cache de subconsulta nao correlacionada), mesma familia de tipo.
    if let Some((kind, set)) = sub.index.as_ref().filter(|_| ty.is_none() && rhs_ty.is_none()) {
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
        let (left, right) = udt_comparison(engine, session, BinOp::Eq, (tv.clone(), ty.as_ref()), (iv, rhs_ty))?;
        match sql_eq(&left, &right, collation)? {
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
    let target_ty = value_udt_type(engine, session, row, target, &tv)?;
    let low_ty = value_udt_type(engine, session, row, low, &lv)?;
    let high_ty = value_udt_type(engine, session, row, high, &hv)?;
    let bcoll = extract_collation(target)
        .or_else(|| extract_collation(low))
        .or_else(|| extract_collation(high))
        .unwrap_or(collation);
    let (left, right) = udt_comparison(engine, session, BinOp::Ge, (tv.clone(), target_ty.as_ref()), (lv, low_ty.as_ref()))?;
    let ge = sql_ge(&left, &right, bcoll)?;
    let (left, right) = udt_comparison(engine, session, BinOp::Le, (tv, target_ty.as_ref()), (hv, high_ty.as_ref()))?;
    let le = sql_le(&left, &right, bcoll)?;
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
    let mut picked = None;
    if let Some(op_expr) = operand {
        let op_val = eval_expr(engine, session, op_expr, row, ctes, overrides)?;
        if !op_val.is_null() {
            let ty = value_udt_type(engine, session, row, op_expr, &op_val)?;
            for (when_expr, then_expr) in when_clauses {
                let wv = eval_expr(engine, session, when_expr, row, ctes, overrides)?;
                let wty = value_udt_type(engine, session, row, when_expr, &wv)?;
                let equal = if ty.is_some() || wty.is_some() {
                    let (left, right) = udt_comparison(engine, session, BinOp::Eq, (op_val.clone(), ty.as_ref()), (wv, wty.as_ref()))?;
                    sql_eq(&left, &right, collation)?
                } else { sql_eq(&op_val, &wv, collation)? };
                if equal == SqlBool::True {
                    picked = Some(then_expr);
                    break;
                }
            }
        }
    } else {
        for (when_expr, then_expr) in when_clauses {
            if eval_predicate(engine, session, when_expr, row, ctes, overrides)?
                == SqlBool::True
            {
                picked = Some(then_expr);
                break;
            }
        }
    }
    let selected = picked.or(else_result);
    let value = match selected { Some(expr) => eval_expr(engine, session, expr, row, ctes, overrides)?, None => SqlValue::Null };
    promote_result(engine, session, row, &branches, selected, value)
}

/// Se o texto da expressão é nvarchar/nchar/xml (decide os bytes na conversão para binário).
pub(super) fn unicode_expr(engine: &Engine, session: &SessionState, row: &RowContext<'_>, ctes: &CteMap, expr: &Expr) -> UnicodeText {
    let check = |e: &Expr| unicode_expr(engine, session, row, ctes, e);
    match expr {
        Expr::Literal(Literal::NString(s)) => {
            if s.len() > 4000 && cassql_types::convert::utf16_len(s) > 4000 { UnicodeText::Max } else { UnicodeText::Bounded }
        }
        Expr::Literal(Literal::String(_)) => UnicodeText::None,
        Expr::Cast { data_type, .. } | Expr::Convert { data_type, .. } => unicode_sql_type(&cast_target_type(data_type)),
        Expr::Variable(name) => procedural::exact_var_type(&session.variables, name).as_ref().map_or(UnicodeText::None, unicode_sql_type),
        Expr::Binary { left, op: BinOp::Add | BinOp::Concat, right } => check(left).max(check(right)),
        Expr::Case { when_clauses, else_result, .. } => {
            when_clauses.iter().map(|(_, r)| r).chain(else_result.as_deref()).map(check).max().unwrap_or_default()
        }
        Expr::Function { name, args, .. } if name.parts.len() == 1 => match name.name().to_ascii_uppercase().as_str() {
            "NCHAR" | "QUOTENAME" | "FORMAT" | "DB_NAME" | "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" | "SCHEMA_NAME" | "USER_NAME" | "SUSER_NAME"
            | "SUSER_SNAME" | "ORIGINAL_LOGIN" | "HOST_NAME" | "APP_NAME" | "ERROR_MESSAGE" | "JSON_VALUE" => UnicodeText::Bounded,
            "JSON_QUERY" => UnicodeText::Max,
            "ISNULL" => {
                let i = usize::from(matches!(args.first(), Some(FunctionArg::Expr(Expr::Literal(Literal::Null)))));
                match args.get(i) { Some(FunctionArg::Expr(e)) => check(e), _ => UnicodeText::None }
            }
            "COALESCE" | "IIF" | "CONCAT" | "UPPER" | "LOWER" | "LTRIM" | "RTRIM" | "TRIM" | "SUBSTRING" | "LEFT"
            | "RIGHT" | "REPLACE" | "REPLICATE" | "REVERSE" | "STUFF" | "MAX" | "MIN" | "STRING_AGG" | "CONCAT_WS"
            | "TRANSLATE" | "NULLIF" | "CHOOSE" | "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE" => {
                args.iter().filter_map(|a| match a { FunctionArg::Expr(e) => Some(check(e)), _ => None }).max().unwrap_or_default()
            }
            _ => scalar_function_unicode(engine, session, name),
        },
        Expr::Function { name, .. } => scalar_function_unicode(engine, session, name),
        Expr::Collate { expr, .. } => check(expr),
        Expr::Identifier(ident) => row.unicode(std::slice::from_ref(ident)),
        Expr::CompoundIdentifier(idents) => row.unicode(idents),
        Expr::Subquery(query) => unicode_sql_type(&scalar_subquery_type(engine, session, row, ctes, query)),
        _ => UnicodeText::None,
    }
}

/// Troca texto Unicode pelos bytes UTF-16 quando o destino é binary/varbinary.
#[allow(clippy::too_many_arguments)]
fn unicode_to_binary(engine: &Engine, session: &SessionState, row: &RowContext<'_>, ctes: &CteMap, expr: &Expr, target: &SqlType, style: Option<i32>, v: SqlValue) -> SqlValue {
    match v {
        SqlValue::String(s)
            if matches!(target, SqlType::Binary { .. } | SqlType::VarBinary { .. })
                && matches!(style, None | Some(0))
                && !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2())
                && unicode_expr(engine, session, row, ctes, expr) != UnicodeText::None =>
        {
            SqlValue::Bytes(cassql_types::convert::utf16_bytes(&s))
        }
        other => other,
    }
}

pub(super) fn convert_in_db(engine: &Engine, session: &SessionState, value: &SqlValue, target: &SqlType, style: Option<i32>) -> CasResult<SqlValue> {
    let utf8 = matches!(target, SqlType::VarChar { .. } | SqlType::Char { .. })
        && match &session.utf8_databases {
            Some(databases) => databases.iter().any(|db| db.eq_ignore_ascii_case(&session.current_db)),
            None => engine.catalog.lock().unwrap().get_database(&session.current_db)
                .is_some_and(|db| Collation::uses_utf8(&db.collation_name)),
        };
    cassql_types::convert::convert_collated(value, target, style, utf8)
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
    if let Some(result) = udt_conversion(engine, session, row, data_type, inner, &target, &v, None)? {
        return handle_try_udt(result, is_try);
    }
    // P3: CAST(x AS json|vector(n)) valida o valor.
    let v = match data_type {
        DataType::Custom(o) => match check_native_type(o.name(), v) {
            Ok(v) => v,
            Err(_) if is_try => return Ok(SqlValue::Null),
            Err(e) => return Err(e),
        },
        _ => v,
    };
    let v = unicode_to_binary(engine, session, row, ctes, inner, &target, None, v);
    let result = convert_in_db(engine, session, &v, &target, None);
    if is_try { Ok(result.unwrap_or(SqlValue::Null)) } else { result }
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
    if let Some(result) = udt_conversion(engine, session, row, data_type, inner, &target, &v, style_num)? {
        return handle_try_udt(result, is_try);
    }
    let v = match v {
        SqlValue::DateTimeOffset(ticks, offset)
            if matches!(style_num, Some(21 | 25 | 121))
                && matches!(target, SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. })
                && !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2()) => {
            let source = match inner {
                Expr::Variable(name) => procedural::exact_var_type(&session.variables, name),
                Expr::Cast { data_type, .. } | Expr::Convert { data_type, .. } => Some(cast_target_type(data_type)),
                _ => None,
            };
            if let Some(SqlType::DateTimeOffset { scale }) = source {
                SqlValue::String(cassql_types::datetime::format_datetimeoffset(ticks, offset, Some(scale)))
            } else {
                SqlValue::DateTimeOffset(ticks, offset)
            }
        }
        value => value,
    };
    let v = unicode_to_binary(engine, session, row, ctes, inner, &target, style_num, v);
    let result = convert_in_db(engine, session, &v, &target, style_num);
    if is_try { Ok(result.unwrap_or(SqlValue::Null)) } else { result }
}

fn handle_try_udt(result: CasResult<SqlValue>, is_try: bool) -> CasResult<SqlValue> {
    match result {
        Err(CasError::Sql { number: 206 | 6234 | 6235 | 6522, .. }) if is_try => Ok(SqlValue::Null),
        result => result,
    }
}

fn value_udt_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, expr: &Expr, value: &SqlValue)
    -> CasResult<Option<cassql_types::ClrUdtType>> {
    if matches!(value, SqlValue::Null | SqlValue::Bytes(_)) { udt_expr_type(engine, session, row, expr) } else { Ok(None) }
}

pub(super) fn check_clr_assignment(source: &cassql_types::ClrUdtType, target: &str,
    target_udt: Option<&cassql_types::ClrUdtType>, column: bool) -> CasResult<()> {
    if target_udt == Some(source) { return Ok(()); }
    let base = target.split('(').next().unwrap_or(target).trim();
    let (number, message) = match base.to_ascii_lowercase().as_str() {
        "xml" if column => return Err(crate::clr::udt_value_unavailable()),
        "char" | "varchar" | "nchar" | "nvarchar" | "binary" | "varbinary" if target_udt.is_none() =>
            (257, format!("Conversão implícita de '{}' para {target} não permitida. Use CONVERT.", source.name)),
        _ => (206, format!("Tipo '{}' incompatível com {target}.", source.name)),
    };
    Err(CasError::Sql { number, message })
}

pub(crate) fn udt_expr_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, expr: &Expr) -> CasResult<Option<cassql_types::ClrUdtType>> {
    if !cassql_catalog::has_clr_types() { return Ok(None); }
    let bound = |qualifier: Option<&str>, name: &str| {
        let mut scope = Some(row);
        while let Some(current) = scope {
            if let Some(column) = current.columns.iter().find(|column| column.column_name.eq_ignore_ascii_case(name)
                && qualifier.is_none_or(|q| column.table_alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(q)
                    || a.rsplit_once('.').is_some_and(|(_, name)| name.eq_ignore_ascii_case(q))))) {
                return column.clr_type.as_deref().cloned();
            }
            scope = current.outer;
        }
        None
    };
    Ok(match expr {
        Expr::Variable(name) => crate::procedural::clr_var_type(&session.variables, name),
        Expr::Identifier(name) => bound(None, name),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            if row.resolves_qualified(parts) {
                bound(Some(&parts[parts.len() - 2]), &parts[parts.len() - 1])
            } else {
                let Some(ty) = udt_expr_type(engine, session, row, &udt_receiver(&parts[..parts.len() - 1]))? else { return Ok(None) };
                let member = crate::clr::udt_member(engine, session, &ty, cassql_platform::clr_host::ClrUdtOp::Get, &parts[parts.len() - 1])?;
                member.result.1.then_some(ty)
            }
        }
        Expr::Cast { data_type: DataType::Custom(name), .. } | Expr::Convert { data_type: DataType::Custom(name), .. } =>
            crate::clr::find_udt(engine, session.names_db.as_deref().unwrap_or(&session.current_db), name),
        Expr::Subquery(query) => scalar_subquery_udt(engine, session, row, query),
        Expr::Case { when_clauses, else_result, .. } => return branch_udt_type(engine, session, row,
            when_clauses.iter().map(|(_, expr)| expr).chain(else_result.as_deref())),
        Expr::Function { name, args, over: None, .. } if name.parts.len() >= 2 => {
            if let Some((target, op, name, _)) = encoded_udt_member(name, args) {
                let Some(ty) = udt_target_type(engine, session, row, &target, op)? else { return Ok(None) };
                let member = crate::clr::udt_member(engine, session, &ty, op, name)?;
                return Ok(member.result.1.then_some(ty));
            }
            let db = name.database().unwrap_or(session.names_db.as_deref().unwrap_or(&session.current_db));
            let schema = name.schema().unwrap_or("dbo");
            let return_type = {
                let cat = engine.catalog.lock().unwrap();
                cat.get_function_in_db(db, schema, name.name()).map(|f| f.return_type.clone())
                    .or_else(|| cat.get_clr_aggregate(db, schema, name.name()).map(|a| a.return_type.clone()))
            };
            if let Some(return_type) = return_type { return Ok(crate::clr::find_named_udt(engine, db, &return_type)); }
            let Some(ty) = udt_expr_type(engine, session, row, &udt_receiver(&name.parts[..name.parts.len() - 1]))? else { return Ok(None) };
            let member = crate::clr::udt_member(engine, session, &ty, cassql_platform::clr_host::ClrUdtOp::Invoke, name.name())?;
            member.result.1.then_some(ty)
        }
        Expr::Function { name, args, .. } if name.parts.len() == 1 => {
            let (start, count) = match name.name().to_ascii_uppercase().as_str() {
                "MIN" | "MAX" | "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE" | "NULLIF" => (0, 1),
                "ISNULL" => (usize::from(matches!(args.first(), Some(FunctionArg::Expr(Expr::Literal(Literal::Null))))), 1),
                "IIF" | "CHOOSE" => (1, args.len()),
                "COALESCE" => (0, args.len()),
                _ => return Ok(None),
            };
            return branch_udt_type(engine, session, row, args.iter().skip(start).take(count).filter_map(|arg| match arg {
                FunctionArg::Expr(expr) => Some(expr), FunctionArg::Star => None,
            }));
        }
        _ => None,
    })
}

pub(super) fn udt_receiver(parts: &[String]) -> Expr {
    match parts {
        [name] if name.starts_with('@') => Expr::Variable(name.clone()),
        [name] => Expr::Identifier(name.clone()),
        _ => Expr::CompoundIdentifier(parts.to_vec()),
    }
}

use cassql_platform::clr_host::{ClrUdtCall, ClrUdtOp};

fn encoded_udt_member<'a>(name: &'a ObjectName, args: &'a [FunctionArg]) -> Option<(Expr, ClrUdtOp, &'a str, &'a [FunctionArg])> {
    let [prefix, member] = name.parts.as_slice() else { return None };
    let (FunctionArg::Expr(target), args) = args.split_first()? else { return None };
    let op = match prefix.strip_prefix('\u{1}')? {
        "udt:static" => ClrUdtOp::Static, "udt:get" => ClrUdtOp::Get, "udt:call" => ClrUdtOp::Invoke,
        "udt:set" => ClrUdtOp::Set, "udt:mutate" => ClrUdtOp::Mutate, _ => return None,
    };
    Some((target.clone(), op, member, args))
}

fn udt_target_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, target: &Expr, op: ClrUdtOp) -> CasResult<Option<cassql_types::ClrUdtType>> {
    if op == ClrUdtOp::Static {
        let parts = match target { Expr::Identifier(name) => vec![name.clone()], Expr::CompoundIdentifier(parts) => parts.clone(), _ => return Ok(None) };
        Ok(crate::clr::find_udt(engine, session.names_db.as_deref().unwrap_or(&session.current_db), &ObjectName::from_parts(parts)))
    } else { udt_expr_type(engine, session, row, target) }
}

#[allow(clippy::too_many_arguments)]
fn eval_udt_member(engine: &Engine, session: &mut SessionState, row: &RowContext<'_>, ctes: &CteMap,
    overrides: Option<&HashMap<String, SqlValue>>, target: &Expr, op: ClrUdtOp, name: &str, args: &[FunctionArg]) -> CasResult<SqlValue> {
    let ty = udt_target_type(engine, session, row, target, op)?.ok_or_else(crate::clr::udt_value_unavailable)?;
    let signature = crate::clr::udt_member(engine, session, &ty, op, name)?;
    let args = eval_func_args(engine, session, args, row, ctes, overrides)?;
    let receiver = if op == ClrUdtOp::Static { None } else { Some(eval_expr(engine, session, target, row, ctes, overrides)?) };
    call_udt_member(engine, session, &ty, op, name, signature, receiver, args)
}

#[allow(clippy::too_many_arguments)]
fn call_udt_member(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, op: ClrUdtOp, name: &str,
    signature: cassql_platform::clr_host::ClrUdtMember, receiver: Option<SqlValue>, args: Vec<SqlValue>) -> CasResult<SqlValue> {
    let values = udt_arguments(engine, session, ty, &signature, receiver, args)?;
    let mut rows = udt_member_rows(engine, session, ty, op, name, &signature, &[values])?;
    rows.pop().ok_or_else(crate::clr::udt_value_unavailable)
}

fn udt_arguments(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType,
    signature: &cassql_platform::clr_host::ClrUdtMember, receiver: Option<SqlValue>, args: Vec<SqlValue>) -> CasResult<Vec<SqlValue>> {
    if args.len() != signature.arguments.len() { return Err(crate::clr::udt_value_unavailable()); }
    let mut values = receiver.into_iter().collect::<Vec<_>>();
    for (arg, &(kind, udt)) in args.into_iter().zip(&signature.arguments) {
        values.push(if udt { crate::clr::coerce_udt(engine, session, ty, arg)? }
            else { cassql_types::implicit_convert(&arg, &crate::clr::member_sql_type(kind))? });
    }
    Ok(values)
}

fn udt_member_rows(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, op: ClrUdtOp, name: &str,
    signature: &cassql_platform::clr_host::ClrUdtMember, rows: &[Vec<SqlValue>]) -> CasResult<Vec<SqlValue>> {
    use cassql_platform::clr_host::ClrType;
    let kinds = (op != ClrUdtOp::Static).then_some(ClrType::Binary).into_iter().chain(signature.arguments.iter().map(|param| param.0)).collect::<Vec<_>>();
    let (result, udt_result) = signature.result;
    crate::clr::udt_rows(engine, session, ty, ClrUdtCall { op, member: name, arguments: &kinds, result, udt_result }, rows)
}

#[allow(clippy::type_complexity)]
pub(super) fn udt_projection<'a>(engine: &Engine, session: &SessionState, row: &RowContext<'_>, expr: &'a Expr)
    -> CasResult<Option<(Expr, ClrUdtOp, &'a str, &'a [FunctionArg], cassql_types::ClrUdtType)>> {
    let (target, op, member, args) = match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 && !row.resolves_qualified(parts) =>
            (udt_receiver(&parts[..parts.len() - 1]), ClrUdtOp::Get, parts[parts.len() - 1].as_str(), &[][..]),
        Expr::Function { name, args, over: None, .. } if name.parts.len() >= 2 => {
            if let Some(encoded) = encoded_udt_member(name, args) { encoded }
            else {
                let db = name.database().unwrap_or(&session.current_db);
                let schema = name.schema().unwrap_or("dbo");
                let cat = engine.catalog.lock().unwrap();
                if cat.get_function_in_db(db, schema, name.name()).is_some() || cat.get_clr_aggregate(db, schema, name.name()).is_some() { return Ok(None); }
                (udt_receiver(&name.parts[..name.parts.len() - 1]), ClrUdtOp::Invoke, name.name(), args.as_slice())
            }
        }
        _ => return Ok(None),
    };
    let Some(ty) = udt_target_type(engine, session, row, &target, op)? else { return Ok(None) };
    Ok(Some((target, op, member, args, ty)))
}

#[allow(clippy::type_complexity)]
pub(super) fn batch_udt_projection(engine: &Engine, session: &mut SessionState, expr: &Expr, bindings: &[ColumnBinding],
    block: &mut [(Vec<SqlValue>, HashMap<String, SqlValue>)], ctes: &CteMap, outer: Option<&RowContext<'_>>) -> CasResult<()> {
    let context = RowContext { columns: bindings.to_vec(), values: Vec::new(), outer };
    let Some((target, op, name, args, ty)) = udt_projection(engine, session, &context, expr)? else { return Ok(()) };
    let signature = crate::clr::udt_member(engine, session, &ty, op, name)?;
    let key = expr_key(expr);
    let mut rows = Vec::with_capacity(block.len());
    for (values, overrides) in block.iter() {
        let context = RowContext { columns: bindings.to_vec(), values: values.clone(), outer };
        let receiver = if op == ClrUdtOp::Static { None } else { Some(eval_expr(engine, session, &target, &context, ctes, Some(overrides))?) };
        let args = eval_func_args(engine, session, args, &context, ctes, Some(overrides))?;
        rows.push(udt_arguments(engine, session, &ty, &signature, receiver, args)?);
    }
    let values = udt_member_rows(engine, session, &ty, op, name, &signature, &rows)?;
    for ((_, overrides), value) in block.iter_mut().zip(values) { overrides.insert(key.clone(), value); }
    Ok(())
}

pub(super) fn set_udt_member(engine: &Engine, session: &SessionState, ty: &cassql_types::ClrUdtType, name: &str, receiver: SqlValue, value: SqlValue) -> CasResult<SqlValue> {
    let signature = crate::clr::udt_member(engine, session, ty, ClrUdtOp::Set, name)?;
    call_udt_member(engine, session, ty, ClrUdtOp::Set, name, signature, Some(receiver), vec![value])
}

#[allow(clippy::too_many_arguments)]
fn udt_conversion(engine: &Engine, session: &SessionState, row: &RowContext<'_>, data_type: &DataType,
    inner: &Expr, target: &SqlType, value: &SqlValue, style: Option<i32>) -> CasResult<Option<CasResult<SqlValue>>> {
    let qualified = |ty: &cassql_types::ClrUdtType| format!("{}.{}.{}", ty.database, ty.schema, ty.name);
    let denied = |from: String, to: String| CasError::Sql { number: 529, message: format!(
        "Explicit conversion from data type {from} to {to} is not allowed.") };
    if let DataType::Custom(name) = data_type {
        if let Some(udt) = crate::clr::find_udt(engine, session.names_db.as_deref().unwrap_or(&session.current_db), name) {
            if let Some(from) = udt_expr_type(engine, session, row, inner)? {
                if from != udt { return Ok(Some(Err(denied(qualified(&from), qualified(&udt))))); }
            } else {
                let from = match inner {
                    Expr::Variable(name) => procedural::exact_var_type(&session.variables, name),
                    Expr::Literal(Literal::Null) => None,
                    _ => crate::query::infer_known_col_type(inner, &[], &[]),
                }.or_else(|| (!value.is_null()).then(|| value.sql_type()));
                if let Some(from) = from.filter(|from| !matches!(from,
                    SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. }
                    | SqlType::Binary { .. } | SqlType::VarBinary { .. })) {
                    return Ok(Some(Err(denied(sql_type_to_string(&from), qualified(&udt)))));
                }
            }
            return Ok(Some(if style.unwrap_or(0) == 0 { crate::clr::coerce_udt(engine, session, &udt, value.clone()) }
                else { Err(crate::clr::udt_value_unavailable()) }));
        }
    }
    let Some(udt) = udt_expr_type(engine, session, row, inner)? else { return Ok(None) };
    Ok(Some((|| {
        crate::clr::authorize_type(engine, session, &udt)?;
        if !matches!(data_type, DataType::Binary(_) | DataType::VarBinary(_) | DataType::Char(_) | DataType::Varchar(_)
            | DataType::NChar(_) | DataType::NVarchar(_) | DataType::Xml) {
            return Err(denied(qualified(&udt), data_type_to_string(data_type)));
        }
        if style.unwrap_or(0) != 0 { return Err(crate::clr::udt_value_unavailable()); }
        match target {
            SqlType::Binary { len } | SqlType::VarBinary { max: Some(len) } => {
                if let SqlValue::Bytes(bytes) = value {
                    if *len < bytes.len() {
                        return Err(CasError::Sql { number: 9801, message: format!("A conversão de {} para binário truncaria o valor.", qualified(&udt)) });
                    }
                    if *len > bytes.len() && matches!(target, SqlType::Binary { .. }) {
                        return Err(CasError::Sql { number: 6207, message: format!("A conversão de {} para binário de tamanho fixo preencheria o valor.", qualified(&udt)) });
                    }
                }
                cast(value, target)
            }
            SqlType::VarBinary { max: None } => cast(value, target),
            SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. } => {
                use cassql_platform::clr_host::{ClrType, ClrUdtCall, ClrUdtOp};
                if value.is_null() { return Ok(SqlValue::Null); }
                let value = crate::clr::udt_value(engine, session, &udt, ClrUdtCall {
                    op: ClrUdtOp::Text, member: "", arguments: &[ClrType::Binary], result: ClrType::Text, udt_result: false,
                }, value.clone())?;
                cast(&value, target)
            }
            _ => Err(crate::clr::udt_value_unavailable()),
        }
    })()))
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
                    "@@OPTIONS" if cassql_core::det::is_local_query() => {
                        let mut value = 5496;
                        for (name, bit) in [("ansi_warnings", 8), ("ansi_padding", 16), ("ansi_nulls", 32), ("arithabort", 64),
                            ("arithignore", 128), ("quoted_identifier", 256), ("ansi_null_dflt_on", 1024), ("ansi_null_dflt_off", 2048),
                            ("concat_null_yields_null", 4096), ("numeric_roundabort", 8192)] {
                            if let Some(SqlValue::Bool(on)) = session.variables.get(&format!("set:{name}")) {
                                if *on { value |= bit; } else { value &= !bit; }
                            }
                        }
                        value |= (i32::from(session.implicit_transactions) * 2) | (i32::from(session.nocount) * 512) | (i32::from(session.xact_abort) * 16384);
                        Ok(SqlValue::I32(value))
                    }
                    "@@OPTIONS" => Ok(SqlValue::I32(5496)),
                    "@@LANGUAGE" if cassql_core::det::is_local_query() => Ok(SqlValue::String(session.variables.get("set:language")
                        .map_or_else(|| "us_english".into(), SqlValue::to_string_repr))),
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
    engine: &Engine,
    session: &SessionState,
    (lv, ty): (SqlValue, Option<&cassql_types::ClrUdtType>),
    op: BinOp,
    quantifier: Quantifier,
    rs: &ResultSet,
    collation: Collation,
) -> CasResult<SqlValue> {
    let right = match rs.columns.first().map(|col| &col.sql_type) { Some(SqlType::ClrUdt(ty)) => Some(ty.as_ref()), _ => None };
    if let Some(ty) = ty.or(right).filter(|ty| !ty.byte_ordered) { return Err(udt_comparison_error(ty, op)); }
    if ty.zip(right).is_some_and(|(left, right)| left != right) { return Err(udt_mismatch()); }
    let is_all = matches!(quantifier, Quantifier::All);
    if rs.rows.is_empty() {
        return Ok(SqlValue::Bool(is_all));
    }
    let mut has_unknown = false;
    for r in &rs.rows {
        let rv = r.first().cloned().unwrap_or(SqlValue::Null);
        let (left, rv) = udt_comparison(engine, session, op, (lv.clone(), ty), (rv, right))?;
        let lv = &left;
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

fn branch_udt_type<'a>(engine: &Engine, session: &SessionState, row: &RowContext<'_>, branches: impl Iterator<Item = &'a Expr>)
    -> CasResult<Option<cassql_types::ClrUdtType>> {
    let mut result = None;
    for expr in branches {
        if let Some(ty) = udt_expr_type(engine, session, row, expr)? {
            if result.as_ref().is_some_and(|other| other != &ty) { return Err(udt_mismatch()); }
            result = Some(ty);
        }
    }
    Ok(result)
}

fn promote_result(engine: &Engine, session: &SessionState, row: &RowContext<'_>, branches: &[&Expr],
    selected: Option<&Expr>, value: SqlValue) -> CasResult<SqlValue> {
    if let Some(ty) = branch_udt_type(engine, session, row, branches.iter().copied())? {
        if value.is_null() || matches!(selected, Some(expr) if udt_expr_type(engine, session, row, expr)?.is_some()) { return Ok(value); }
        return crate::clr::coerce_udt(engine, session, &ty, value);
    }
    promote_branches(branches, value)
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
    if let Some((target, op, member, args)) = encoded_udt_member(name, args) {
        return eval_udt_member(engine, session, row, ctes, overrides, &target, op, member, args);
    }
    if name.parts.len() >= 2 {
        let db = name.database().unwrap_or(&session.current_db);
        let schema = name.schema().unwrap_or("dbo");
        let function_exists = {
            let cat = engine.catalog.lock().unwrap();
            cat.get_function_in_db(db, schema, name.name()).is_some() || cat.get_clr_aggregate(db, schema, name.name()).is_some()
        };
        if !function_exists {
            let target = udt_receiver(&name.parts[..name.parts.len() - 1]);
            if udt_expr_type(engine, session, row, &target)?.is_some() {
                return eval_udt_member(engine, session, row, ctes, overrides, &target, ClrUdtOp::Invoke, name.name(), args);
            }
        }
    }
    let fname = name.name();
    let upper = fname.to_ascii_uppercase();
    if name.parts.len() == 1 && upper == "GET_TRANSMISSION_STATUS" {
        let values = eval_func_args(engine, session, args, row, ctes, overrides)?;
        let [handle] = values.as_slice() else {
            return Err(CasError::Sql { number: 174, message: "GET_TRANSMISSION_STATUS requer um argumento.".into() });
        };
        return crate::broker::transmission_status(engine, session, handle);
    }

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
    if name.parts.len() == 1 && matches!(upper.as_str(), "ISNULL" | "NULLIF" | "CHOOSE") {
        let expressions: Vec<_> = args.iter().filter_map(|arg| match arg { FunctionArg::Expr(expr) => Some(expr), _ => None }).collect();
        if expressions.len() == args.len() && expressions.len() >= 2 {
            let branches = match upper.as_str() {
                "CHOOSE" => &expressions[1..],
                "ISNULL" if matches!(expressions[0], Expr::Literal(Literal::Null)) => &expressions[1..2],
                _ => &expressions[..1],
            };
            let result_type = branch_udt_type(engine, session, row, branches.iter().copied())?;
            let rhs_type = if upper == "NULLIF" { udt_expr_type(engine, session, row, expressions[1])? } else { None };
            if let Some(ty) = result_type.as_ref().or(rhs_type.as_ref()) {
                let first = eval_expr(engine, session, expressions[0], row, ctes, overrides)?;
                let selected = match upper.as_str() {
                    "NULLIF" if expressions.len() == 2 => {
                        let second = eval_expr(engine, session, expressions[1], row, ctes, overrides)?;
                        let (left, right) = udt_comparison(engine, session, BinOp::Eq, (first.clone(), result_type.as_ref()), (second, rhs_type.as_ref()))?;
                        return if sql_eq(&left, &right, session.collation)? == SqlBool::True { Ok(SqlValue::Null) } else { Ok(first) };
                    }
                    "ISNULL" if expressions.len() == 2 => {
                        if !first.is_null() { return Ok(first); }
                        Some(expressions[1])
                    }
                    "CHOOSE" => {
                        if first.is_null() { return Ok(SqlValue::Null); }
                        usize::try_from(first.to_i64()?).ok().filter(|&index| index != 0).and_then(|index| expressions.get(index)).copied()
                    }
                    _ => return Err(CasError::Sql { number: 174, message: format!("Quantidade inválida de argumentos para {upper}.") }),
                };
                let Some(expr) = selected else { return Ok(SqlValue::Null) };
                let value = eval_expr(engine, session, expr, row, ctes, overrides)?;
                return match udt_expr_type(engine, session, row, expr)? {
                    Some(from) if &from != ty => Err(udt_mismatch()),
                    Some(_) => Ok(value),
                    None => crate::clr::coerce_udt(engine, session, ty, value),
                };
            }
        }
    }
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
                promote_result(engine, session, row, &both, Some(e), v)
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
                    return promote_result(engine, session, row, &all, Some(e), v);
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
                let (db, schema, obj) = resolve_three_part_str(&session.current_db, &raw);
                // Support temp table lookup: OBJECT_ID('tempdb..#t') or OBJECT_ID('#t')
                if obj.starts_with('#') {
                    let tname = obj.to_ascii_lowercase();
                    if session.temp_tables.contains_key(&tname) {
                        return Ok(SqlValue::I32(-1000));
                    }
                    return Ok(SqlValue::Null);
                }
                crate::sec::check_foreign_db(engine, session, &db)?;
                let cat = engine.catalog.lock().unwrap();
                return Ok(cat
                    .get_object_id(&db, &schema, &obj)
                    .map(SqlValue::I32)
                    .unwrap_or(SqlValue::Null));
            }
            // Hook for the designer/SMO: real answers from the catalog (cassql-funcs only has constants).
            "ASSEMBLYPROPERTY" => {
                let values = eval_func_args(engine, session, args, row, ctes, overrides)?;
                return crate::clr::property(engine, session, &values);
            }
            "INDEXPROPERTY" => {
                let values = eval_func_args(engine, session, args, row, ctes, overrides)?;
                if let [id, index, property] = values.as_slice() {
                    if !id.is_null() && !index.is_null() && property.to_string_repr().trim().eq_ignore_ascii_case("IsDisabled") {
                        let name = index.to_string_repr();
                        let (schema, table, disabled) = {
                            let cat = engine.catalog.lock().unwrap();
                            let id = i32::try_from(id.to_i64()?).ok();
                            let Some((schema, table)) = id.and_then(|id| cat.get_object_name(&session.current_db, id)) else { return Ok(SqlValue::Null); };
                            let Some(index) = cat.get_index(&session.current_db, &schema, &table, &name) else { return Ok(SqlValue::Null); };
                            (schema, table, index.is_disabled)
                        };
                        return Ok(if crate::sec::metadata_visible(engine, session, &session.current_db, &schema, &table) {
                            SqlValue::I32(i32::from(disabled))
                        } else { SqlValue::Null });
                    }
                }
                return eval_function(&upper, &values, &build_func_context(engine, session));
            }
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
                        "isdeterministic" | "isprecise" if c.computed_expr.is_none() => SqlValue::Null,
                        "isdeterministic" | "isprecise" => b(true),
                        // Sem isto o designer do SSMS avisa que a tabela foi criada com ANSI_PADDING desligado.
                        "usesansitrim" => {
                            let ty = c.type_name.split('(').next().unwrap_or_default().trim().to_ascii_lowercase();
                            if matches!(ty.as_str(), "char" | "varchar" | "binary" | "varbinary") { b(true) } else { SqlValue::Null }
                        }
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
                            if let Some(p) = cat.get_procedure_in_db(d, sc, n) { return Some(if p.external.is_some() { "PC" } else { "P" }.into()); }
                            if let Some(f) = cat.get_function_in_db(d, sc, n) {
                                let code = match (f.external.is_some(), f.kind) {
                                    (true, cassql_catalog::FunctionKind::Scalar) => "FS", (true, _) => "FT", (false, kind) => kind.sql_type_code(),
                                };
                                return Some(code.into());
                            }
                            if let Some(t) = cat.get_trigger_in_db(d, sc, n) { return Some(if t.external.is_some() { "TA" } else { "TR" }.into()); }
                            if cat.get_clr_aggregate(d, sc, n).is_some() { return Some("AF".into()); }
                            None
                        };
                        let mut code = code_of(&session.current_db, &sch, &nm);
                        if code.is_none() {
                            if let Some(syn) = cat.get_synonym_in_db(&session.current_db, &sch, &nm) {
                                let (d, s2, n2) = resolve_three_part_str(&session.current_db, &syn.target_name);
                                code = code_of(&d, &s2, &n2);
                            }
                        }
                        code.map(SqlValue::String).unwrap_or(SqlValue::Null)
                    }
                    "isusertable" | "istable" => b(tbl.is_some()),
                    "isview" => b(kind_is("view")),
                    "isprocedure" => b(kind_is("proc")),
                    "istrigger" => b(kind_is("trigger")),
                    "isscalarfunction" | "istablefunction" | "isinlinefunction" => b(cat.get_function_in_db(&session.current_db, &sch, &nm).is_some_and(|f| match prop.as_str() {
                        "isscalarfunction" => f.kind == cassql_catalog::FunctionKind::Scalar,
                        "isinlinefunction" => f.kind.sql_type_code() == "IF",
                        _ => f.kind != cassql_catalog::FunctionKind::Scalar,
                    })),
                    "isansinullson" | "isquotedidenton" => b(true),
                    "isindexable" => b(tbl.is_some()),
                    "execisinserttrigger" | "execisupdatetrigger" | "execisdeletetrigger" | "execisaftertrigger" | "execisinsteadoftrigger" => {
                        b(cat.get_trigger_in_db(&session.current_db, &sch, &nm).is_some_and(|t| match prop.as_str() {
                            "execisinserttrigger" => t.events.contains(&cassql_catalog::TriggerEvent::Insert),
                            "execisupdatetrigger" => t.events.contains(&cassql_catalog::TriggerEvent::Update),
                            "execisdeletetrigger" => t.events.contains(&cassql_catalog::TriggerEvent::Delete),
                            "execisinsteadoftrigger" => t.timing == cassql_catalog::TriggerTiming::InsteadOf,
                            _ => t.timing != cassql_catalog::TriggerTiming::InsteadOf,
                        }))
                    }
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
            "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" if upper == "OBJECT_NAME" || (1..=2).contains(&args.len()) => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let Some(val) = eval_args.first() else {
                    return Ok(SqlValue::Null);
                };
                if val.is_null() {
                    return Ok(SqlValue::Null);
                }
                let oid = val.to_i64()? as i32;
                let db = if let Some(id) = eval_args.get(1).filter(|_| upper == "OBJECT_SCHEMA_NAME") {
                    if id.is_null() { return Ok(SqlValue::Null); }
                    let id = id.to_i64()? as i32;
                    let Some(db) = engine.catalog.lock().unwrap().list_databases().into_iter().find(|d| d.database_id == id) else {
                        return Ok(SqlValue::Null);
                    };
                    crate::sec::check_foreign_db(engine, session, &db.name)?;
                    db.name
                } else {
                    session.current_db.clone()
                };
                let Some((schema, n)) = engine.catalog.lock().unwrap().get_object_name(&db, oid) else {
                    return Ok(SqlValue::Null);
                };
                if upper == "OBJECT_NAME" { return Ok(SqlValue::String(n)); }
                return Ok(if crate::sec::metadata_visible(engine, session, &db, &schema, &n) { SqlValue::String(schema) } else { SqlValue::Null });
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
            "TYPE_NAME" => {
                let values = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let system = eval_function(&upper, &values, &build_func_context(engine, session))?;
                let Some(id) = values.first().and_then(|v| v.to_i64().ok()).filter(|id| *id > 256) else { return Ok(system) };
                let types = engine.catalog.lock().unwrap().list_user_types_in_db(&session.current_db);
                let Some(ty) = types.into_iter().find(|t| i64::from(t.object_id) == id) else { return Ok(system) };
                let name = format!("{}.{}", ty.schema, ty.name);
                return Ok(if crate::sec::user_type_id(engine, session, &name) == Some(ty.object_id) { SqlValue::String(ty.name) } else { SqlValue::Null });
            }
            "TYPE_ID" => {
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let system = eval_function(&upper, &eval_args, &build_func_context(engine, session))?;
                return Ok(match (system, eval_args.first()) {
                    (SqlValue::Null, Some(name)) if !name.is_null() => {
                        crate::sec::user_type_id(engine, session, &name.to_string_repr()).map_or(SqlValue::Null, SqlValue::I32)
                    }
                    (system, _) => system,
                });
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
                            v.full_text()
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
                    "IDENT_CURRENT" => crate::identity_state(&cat, session, t).filter(|(_, generated)| *generated).map_or(c.identity_seed, |(current, _)| current),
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
                        "compatibilitylevel" => Some(SqlValue::I32(compat.min(session.server_version.max_compatibility_level) as i32)),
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
                    if crate::replica_read(session) && !cassql_core::det::is_local_query() {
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
            "DATALENGTH" if !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2()) => {
                if let [FunctionArg::Expr(input)] = args {
                    if unicode_expr(engine, session, row, ctes, input) == UnicodeText::Max {
                        let val = eval_expr(engine, session, input, row, ctes, overrides)?;
                        return match val {
                            SqlValue::String(s) => Ok(SqlValue::I64((cassql_types::convert::utf16_len(&s) * 2) as i64)),
                            other => eval_function("DATALENGTH", &[other], &build_func_context(engine, session)),
                        };
                    }
                    if let Expr::Literal(Literal::NString(s)) = input {
                        return Ok(SqlValue::I32((s.encode_utf16().count() * 2) as i32));
                    }
                }
            }
            "DATALENGTH" if args.len() == 1 && matches!(&args[0], FunctionArg::Expr(Expr::Literal(Literal::NString(_)))) => {
                if let FunctionArg::Expr(Expr::Literal(Literal::NString(s))) = &args[0] {
                    return Ok(SqlValue::I32((s.encode_utf16().count() * 2) as i32));
                }
            }
            "REPLICATE" if matches!(args, [FunctionArg::Expr(_), _]) => {
                let FunctionArg::Expr(input) = &args[0] else { unreachable!() };
                let eval_args = eval_func_args(engine, session, args, row, ctes, overrides)?;
                let may_exceed = match eval_args.as_slice() {
                    [SqlValue::String(s), count] if !s.is_empty() && !count.is_null() =>
                        count.to_i64()? > (4000 / s.len()) as i64,
                    _ => false,
                };
                if may_exceed && unicode_expr(engine, session, row, ctes, input) == UnicodeText::Bounded {
                    return cassql_funcs::string_funcs::replicate_bounded_unicode(&eval_args);
                }
                let fctx = build_func_context(engine, session);
                let v = eval_function("REPLICATE", &eval_args, &fctx)?;
                return Ok(match v {
                    SqlValue::String(mut s) if matches!(input, Expr::Literal(Literal::String(_))) && s.len() > 8000 => {
                        let end = if s.as_bytes()[..8000].is_ascii() { 8000 } else { s.char_indices().nth(8000).map_or(s.len(), |(end, _)| end) };
                        s.truncate(end);
                        SqlValue::String(s)
                    }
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
            if cassql_core::det::is_local_query() {
                return Err(CasError::Sql { number: 40510, message: "Função de usuário fora da leitura local Raft.".into() });
            }
            // RT2: argumento DEFAULT em funcao escalar de usuario => default declarado do parametro.
            let mut eval_args = eval_args;
            for (i, a) in args.iter().enumerate() {
                if matches!(a, FunctionArg::Expr(Expr::Default)) && i < eval_args.len() {
                    eval_args[i] = SqlValue::String(procedural::DEFAULT_ARG_MARK.to_string());
                }
            }
            let object = (udf.database.as_str(), udf.schema.as_str(), udf.name.as_str());
            if udf.external.is_some() {
                crate::clr::local_only()?;
                crate::sec::authorize_clr_call(engine, session, object, cassql_auth::Permission::Execute)?;
            } else {
                crate::sec::check_foreign_object(engine, session, object, cassql_auth::Permission::Execute)?;
            }
            let written = |i| match args.get(i) { Some(FunctionArg::Expr(e)) => Some(e), _ => None };
            crate::clr::check_argument_types(engine, session, row, (0..args.len()).map(written), &udf.database, &udf.params)?;
            return procedural::with_table_args(engine, session, &udf, written, &eval_args, |session| {
                crate::sec::in_module(engine, session, &udf.database, &udf.definition_sql, |s| {
                    procedural::exec_scalar_udf(engine, s, &udf, &eval_args)
                })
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

/// Tipo de um lado da divisão de `decimal`, em que o literal inteiro vale pelos próprios dígitos.
pub(crate) fn operand_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, ctes: &CteMap, expr: &Expr) -> Option<SqlType> {
    integer_literal_type(expr).or_else(|| exact_sql_type(&numeric_type(engine, session, row, ctes, expr)))
}

/// Tipo declarado de uma expressão numérica; `sql_variant` quando não é conhecido.
pub(crate) fn numeric_type(engine: &Engine, session: &SessionState, row: &RowContext<'_>, ctes: &CteMap, expr: &Expr) -> SqlType {
    let check = |e: &Expr| numeric_type(engine, session, row, ctes, e);
    let column = |parts: &[String]| row.binding(parts).and_then(|c| c.exact.clone()).unwrap_or(SqlType::SqlVariant);
    match expr {
        Expr::Literal(lit) => infer_literal_type(lit, true),
        Expr::Variable(name) => procedural::operand_var_type(&session.variables, name).unwrap_or(SqlType::SqlVariant),
        Expr::Identifier(name) => column(std::slice::from_ref(name)),
        Expr::CompoundIdentifier(parts) => column(parts),
        Expr::Cast { data_type, .. } | Expr::Convert { data_type, .. } => cast_target_type(data_type),
        Expr::Unary { op, expr } => match (op, check(expr)) {
            (UnaryOp::Not, _) => SqlType::Bit,
            (UnaryOp::Minus, SqlType::TinyInt) => SqlType::SmallInt,
            (_, ty) => ty,
        },
        Expr::Binary { left, op, right } => match (check(left), check(right)) {
            (SqlType::SqlVariant, _) | (_, SqlType::SqlVariant) => SqlType::SqlVariant,
            (lt, rt) => infer_binary_type((left, lt), *op, (right, rt)),
        },
        Expr::Case { when_clauses, else_result, .. } => {
            let branches = || when_clauses.iter().map(|(_, r)| r).chain(else_result.as_deref());
            merge_branch_types(branches(), branches().map(check).collect())
        }
        Expr::Subquery(query) => scalar_subquery_type(engine, session, row, ctes, query),
        Expr::Function { name, args, .. } => {
            let mut types: Vec<_> = args.iter().map(|a| match a { FunctionArg::Expr(e) => check(e), FunctionArg::Star => SqlType::Int }).collect();
            function_literals(name, args, &mut types);
            let catalog = engine.catalog.lock().unwrap();
            Binder::new(&catalog, session.names_db.as_ref().unwrap_or(&session.current_db)).infer_function_return_type(name, &types)
        }
        _ => SqlType::SqlVariant,
    }
}

/// Applies compound assignment operator (`=`, `+=`, `-=`, `*=`, `/=`, `%=`, `&=`, `|=`, `^=`).
/// `types` dá os tipos declarados dos dois lados, só consultados na divisão.
pub fn apply_assign_op(cur: &SqlValue, op: AssignOp, rhs: &SqlValue,
    types: impl FnOnce() -> (Option<SqlType>, Option<SqlType>)) -> CasResult<SqlValue> {
    match op {
        AssignOp::Eq => Ok(rhs.clone()),
        AssignOp::PlusEq => cur.add(rhs),
        AssignOp::MinusEq => cur.sub(rhs),
        AssignOp::StarEq => cur.mul(rhs),
        AssignOp::SlashEq => cur.div_typed(rhs, types),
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

/// Partes de um nome com pontos. Entre colchetes o ponto é do nome, e `]]` é um `]`.
pub(crate) fn name_parts(raw: &str) -> Vec<String> {
    let (mut parts, mut part, mut quoted) = (Vec::new(), String::new(), false);
    let mut chars = raw.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ']' if quoted && chars.peek() == Some(&']') => { chars.next(); part.push(']'); }
            ']' if quoted => quoted = false,
            '[' if !quoted && part.trim().is_empty() => { part.clear(); quoted = true; }
            '.' if !quoted => parts.push(std::mem::take(&mut part).trim().to_string()),
            c => part.push(c),
        }
    }
    parts.push(part.trim().to_string());
    parts
}

/// O contrário de `name_parts`: só leva colchetes a parte que sem eles seria lida de outra forma.
pub(crate) fn join_name_parts(parts: &[String]) -> String {
    parts.iter().map(|p| if p.contains(['.', '[', ']']) { format!("[{}]", p.replace(']', "]]")) } else { p.clone() }).collect::<Vec<_>>().join(".")
}

/// Resolves a dotted string like `"dbo.MySeq"` or `"mydb.sales.MySeq"` into `(db, schema, name)`.
pub fn resolve_three_part_str(current_db: &str, raw: &str) -> (String, String, String) {
    let parts = name_parts(raw);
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
