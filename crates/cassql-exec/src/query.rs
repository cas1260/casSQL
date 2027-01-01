use std::sync::Arc;
use crate::eval::{
    apply_assign_op, eval_bool, eval_expr, expr_group_collation, expr_key, parse_sql_type_str,
    resolve_object_with_synonym, sql_type_to_string, sql_value_cmp, sql_value_eq_for_grouping,
    sql_value_group_key, sql_value_group_key_multi, ColumnBinding, RowContext, UnicodeText, exact_sql_type,
    exact_type, unicode_sql_type, unicode_type,
};
use crate::{procedural, CteMap, Engine, ResultSet, SessionState, TypedColumn};
use cassql_catalog::{query_system_view, ColumnMeta, TableMeta};
use cassql_core::{CasError, CasResult, IsolationLevel};
use cassql_diag::{fnv1a_64, ConnectionInfo, SessionInfo};
use cassql_funcs::{openjson, string_split};
use chrono::Utc;
use cassql_sql_parser::{
    parse_sql, BinOp, Cte, Expr, ForClause, ForJsonMode, ForXmlMode, FunctionArg, GroupByExpr,
    JoinType, Literal, ObjectName, OrderByExpr, Query, Select, SelectItem, SetExpr, SetOperator,
    Statement, TableAlias, TableFactor, TableWithJoins, WindowFrameBound, WindowFrameUnits,
    WindowSpec,
};
use cassql_storage::RowId;
use cassql_txn::{LockMode, LockResource};
use cassql_types::{collation::{comparable, fold_char}, Collation, SqlType, SqlValue};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

const MAX_CTE_RECURSION: usize = 100;

/// Widens variable-length runtime-inferred types so `COLMETADATA.max_len` never locks
/// to row 0's short string/binary length (which breaks strict TDS drivers like `mssql-jdbc`).
pub fn widen_inferred_type(ty: SqlType) -> SqlType {
    match ty {
        SqlType::NVarChar { max: Some(_) } => SqlType::NVarChar { max: Some(4000) },
        SqlType::VarChar { max: Some(_) } => SqlType::VarChar { max: Some(8000) },
        SqlType::VarBinary { max: Some(_) } => SqlType::VarBinary { max: Some(8000) },
        // Decimal inferido de um valor traz a precisão mínima DAQUELE valor; o encoder TDS corta a magnitude no
        // tamanho da precisão anunciada e corrompia linhas maiores. Anuncia 38 (como o binder em SUM/AVG/PRODUCT).
        SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } => SqlType::Decimal { precision: 38, scale },
        other => other,
    }
}

/// Infers a safe `SqlType` for column `col_idx` across all `rows`, widening variable-length
/// types to at least 4000 chars / 8000 bytes (or `MAX` if any row exceeds that).
pub fn infer_column_type_from_rows(
    rows: &[Vec<SqlValue>],
    col_idx: usize,
    fallback: SqlType,
) -> SqlType {
    let base = rows
        .iter()
        .find_map(|r| r.get(col_idx).filter(|v| !v.is_null()).map(|v| v.sql_type()))
        .map(widen_inferred_type)
        .unwrap_or(fallback);

    match base {
        SqlType::NVarChar { max: Some(limit) } => {
            let needs_max = rows.iter().any(|r| match r.get(col_idx) {
                Some(SqlValue::String(s)) => s.encode_utf16().count() > limit,
                _ => false,
            });
            if needs_max {
                SqlType::NVarChar { max: None }
            } else {
                SqlType::NVarChar { max: Some(limit) }
            }
        }
        SqlType::VarChar { max: Some(limit) } => {
            let needs_max = rows.iter().any(|r| match r.get(col_idx) {
                Some(SqlValue::String(s)) => s.len() > limit,
                _ => false,
            });
            if needs_max {
                SqlType::VarChar { max: None }
            } else {
                SqlType::VarChar { max: Some(limit) }
            }
        }
        SqlType::VarBinary { max: Some(limit) } => {
            let needs_max = rows.iter().any(|r| match r.get(col_idx) {
                Some(SqlValue::Bytes(b)) => b.len() > limit,
                _ => false,
            });
            if needs_max {
                SqlType::VarBinary { max: None }
            } else {
                SqlType::VarBinary { max: Some(limit) }
            }
        }
        // precisão 38 (widen_inferred_type) e a MAIOR escala entre as linhas, limitada pelos dígitos inteiros: o encoder reescala
        // as de escala menor. Sem nenhuma linha decimal o tipo veio do `fallback` (ex.: tipo declarado do OUTPUT) e fica como está.
        SqlType::Decimal { scale, precision } => {
            let dec = || {
                rows.iter().filter_map(move |r| match r.get(col_idx) {
                    Some(SqlValue::Decimal { value, scale }) => Some((*value, *scale)),
                    _ => None,
                })
            };
            // os inteiros das outras linhas também ocupam dígitos: `VALUES (0.1234...890), (12345678901)` anunciava (38,30) e o
            // 12345678901 não cabia (o ODBC abortava a leitura e o `SELECT INTO` criava uma coluna que dava 8115; Neo r15)
            let inteiros = || {
                rows.iter().filter_map(move |r| match r.get(col_idx) {
                    Some(v @ (SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_))) => {
                        v.to_i64().ok().map(|n| (i128::from(n), 0u8))
                    }
                    _ => None,
                })
            };
            match dec().map(|(_, s)| s).max() {
                Some(s) => SqlType::Decimal { precision: 38, scale: decimal_scale_that_fits(s.max(scale), 0, dec().chain(inteiros())) },
                None => SqlType::Decimal { precision, scale },
            }
        }
        other => other,
    }
}

/// Troca o `decimal(38, s)` deduzido das linhas pelo tipo da expressão, se ele comporta todas: a divisão sobre a coluna depende dele.
fn declared_decimal(rows: &[Vec<SqlValue>], col_idx: usize, inferred: SqlType, declared: impl FnOnce() -> Option<SqlType>) -> SqlType {
    if !matches!(inferred, SqlType::Decimal { .. }) || cassql_core::det::is_active() { return inferred; }
    let Some(SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale }) = declared() else { return inferred };
    let fits = rows.iter().filter_map(|r| r.get(col_idx)).all(|v| match v {
        SqlValue::Null => true,
        SqlValue::Decimal { .. } | SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) => v.to_decimal()
            .is_ok_and(|d| d.scale <= scale && decimal_scale_that_fits(38, 0, std::iter::once((d.value, d.scale))) >= 38 - (precision - scale)),
        _ => false,
    });
    if fits { SqlType::Decimal { precision, scale } } else { inferred }
}

/// Escala de uma coluna `decimal(38, s)` que comporta os valores dados: a maior escala pedida, reduzida para os dígitos inteiros
/// caberem nos 38 (`12345.6` com `0.1` em `decimal(38,38)` pediria escala 38 e não comportaria o `12345`; vira 33, como a
/// regra de tipos do SQL Server). Sem a redução o encoder TDS cortava a magnitude e o `SELECT INTO` criava uma coluna que
/// recusava os próprios dados (8115).
/// Dígitos inteiros que o tipo exige quando se junta a um decimal (a regra de tipos do SQL Server: `int` = 10). `decimal(38, s)`
/// e o que não é número contam 0: aí valem os dígitos dos valores. ponytail: `decimal(38,s)` declarado também conta só pelos
/// valores; a escala pode sair maior que a do SQL Server, sempre comportando os dados.
fn digitos_inteiros_do_tipo(t: &SqlType) -> u8 {
    match t {
        SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } if *precision < 38 => precision.saturating_sub(*scale),
        SqlType::TinyInt => 3,
        SqlType::SmallInt => 5,
        SqlType::Int => 10,
        SqlType::BigInt => 19,
        SqlType::SmallMoney => 6,
        SqlType::Money => 15,
        _ => 0,
    }
}

/// `declarados` = dígitos inteiros que os TIPOS já exigem (`int` = 10); os valores só completam o que o tipo não diz.
fn decimal_scale_that_fits(scale: u8, declarados: u8, vals: impl Iterator<Item = (i128, u8)>) -> u8 {
    let int_digits = vals
        .map(|(v, s)| {
            let inteiro = v.unsigned_abs() / 10u128.pow(u32::from(s.min(38)));
            if inteiro == 0 { 0 } else { inteiro.ilog10() as u8 + 1 }
        })
        .fold(declarados, u8::max);
    scale.min(38u8.saturating_sub(int_digits))
}

/// Coluna anunciada como inteiro cujas linhas trazem decimal, float ou inteiro mais largo (`ISNULL(SUM(d), 0)`: o 1º
/// argumento tem tipo desconhecido e o `0` dava `int`; `VALUES (1), (2.5)`): o encoder TDS cortaria a fração ou os bytes
/// altos. Devolve o tipo que comporta as linhas. `tipo_conta`: os dígitos inteiros do tipo `t` entram na conta da escala. Em
/// `VALUES`, `t` é o tipo de uma linha e conta; no `ISNULL`, `t` é só o do 2º argumento, que é convertido ao tipo do 1º sem
/// mudar a escala dele (`ISNULL(SUM(decimal(38,30)), 0)` é `decimal(38,30)`; contar o `int` do `0` arredondava para 28).
fn promote_int_column(rows: &[Vec<SqlValue>], col_idx: usize, t: SqlType, tipo_conta: bool) -> SqlType {
    let vals = || rows.iter().filter_map(move |r| r.get(col_idx));
    if vals().any(|v| matches!(v, SqlValue::F64(_) | SqlValue::F32(_))) {
        return SqlType::Float { n: 53 };
    }
    if let Some(s) = vals().filter_map(|v| if let SqlValue::Decimal { scale, .. } = v { Some(*scale) } else { None }).max() {
        // a escala cede aos dígitos inteiros do tipo (`int` = 10) e dos valores: `VALUES (1), (1234...789.5), (0.123456789012)`
        // anunciava `decimal(38,12)` com um valor de 29 dígitos inteiros (o cliente abortava a leitura; Neo r14)
        let inteiros = vals().filter_map(|v| match v {
            SqlValue::Decimal { value, scale } => Some((*value, *scale)),
            SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_) => v.to_i64().ok().map(|n| (i128::from(n), 0)),
            _ => None,
        });
        let declarados = if tipo_conta { digitos_inteiros_do_tipo(&t) } else { 0 };
        return SqlType::Decimal { precision: 38, scale: decimal_scale_that_fits(s, declarados, inteiros) };
    }
    let rank = |t: &SqlType| match t {
        SqlType::TinyInt => 0,
        SqlType::SmallInt => 1,
        SqlType::BigInt => 3,
        _ => 2,
    };
    let widest = vals()
        .filter_map(|v| match v {
            SqlValue::I8(_) => Some(SqlType::TinyInt),
            SqlValue::I16(_) => Some(SqlType::SmallInt),
            SqlValue::I32(_) => Some(SqlType::Int),
            SqlValue::I64(_) => Some(SqlType::BigInt),
            _ => None,
        })
        .max_by_key(rank);
    match widest {
        Some(w) if rank(&w) > rank(&t) => w,
        _ => t,
    }
}

/// `ISNULL(<1º argumento de tipo desconhecido>, y)` recebeu o tipo de `y` (`0`, `''`), mas o resultado tem o tipo do 1º
/// argumento, que só as linhas revelam: texto vira nvarchar que comporta todas (antes o `0` impunha `int` e `'abc'` chegava
/// como `0`; o `varchar(1)` de `''` fazia o ODBC falhar na leitura), data e guid ficam com o próprio tipo, número segue
/// `promote_int_column`.
fn promote_isnull_column(rows: &[Vec<SqlValue>], col_idx: usize, t: SqlType) -> SqlType {
    let vals = || rows.iter().filter_map(move |r| r.get(col_idx));
    if vals().any(|v| matches!(v, SqlValue::String(_))) {
        let long = vals().any(|v| matches!(v, SqlValue::String(s) if s.encode_utf16().count() > 4000));
        return SqlType::NVarChar { max: if long { None } else { Some(4000) } };
    }
    let temporal = vals().find(|v| {
        matches!(v, SqlValue::Date(_) | SqlValue::Time(_) | SqlValue::DateTime(_) | SqlValue::DateTimeOffset(..) | SqlValue::Guid(_))
    });
    if let Some(v) = temporal {
        return v.sql_type();
    }
    match t {
        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => promote_int_column(rows, col_idx, t, false),
        other => other,
    }
}

/// Coluna calculada cujo tipo anunciado é numérico, de data/hora, `uniqueidentifier` ou `bit` e cujas linhas trazem texto
/// (`CASE WHEN .. THEN 1 ELSE 'abc' END`, `ISNULL(n, 'abc')`, `ISNULL(data, '1900-01-01')`, `VALUES (1), ('abc')`): o SQL
/// Server converte o texto ao tipo anunciado ou dá 245/241/8114/8169; o encoder TDS escrevia o valor padrão (`0`,
/// `1970-01-01`, GUID zero, `False`) sem erro, e `SELECT INTO` gravava esse valor.
fn coerce_text_in_numeric_column(rows: &mut [Vec<SqlValue>], col_idx: usize, ty: &SqlType) -> CasResult<()> {
    let temporal = matches!(
        ty,
        SqlType::Date | SqlType::Time { .. } | SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2 { .. } | SqlType::DateTimeOffset { .. }
    );
    if !(temporal
        || matches!(
            ty,
            SqlType::TinyInt
                | SqlType::SmallInt
                | SqlType::Int
                | SqlType::BigInt
                | SqlType::Decimal { .. }
                | SqlType::Numeric { .. }
                | SqlType::Float { .. }
                | SqlType::Real
                | SqlType::Money
                | SqlType::SmallMoney
                | SqlType::UniqueIdentifier
                | SqlType::Bit
        ))
    {
        return Ok(());
    }
    for row in rows.iter_mut() {
        if let Some(v) = row.get_mut(col_idx) {
            if let SqlValue::String(s) = v {
                // `''` e só espaços viram o valor zero do tipo de data/hora (1900-01-01 / 00:00:00), como no SQL Server;
                // em `uniqueidentifier` seguem dando 8169 e em numérico 245/8114 (money: 0.00, ver `convert.rs`).
                let alvo = if temporal && s.trim().is_empty() { SqlValue::String("1900-01-01".into()) } else { v.clone() };
                *v = cassql_types::cast(&alvo, ty)?;
            } else if let (SqlValue::Decimal { scale: s, .. }, SqlType::Decimal { scale: ts, .. }) = (&*v, ty) {
                // escala da coluna reduzida por `decimal_scale_that_fits`: o valor arredonda a ela (o encoder TDS cortaria).
                // Só a escala muda (precisão 38): a precisão anunciada não é conferida aqui.
                if s > ts {
                    *v = cassql_types::cast(v, &SqlType::Decimal { precision: 38, scale: *ts })?;
                }
            }
        }
    }
    Ok(())
}

/// Internal relational table representation during query execution, carrying both
/// `TypedColumn` metadata and table-alias `ColumnBinding`s.
#[derive(Debug, Clone)]
pub struct RelTable {
    pub bindings: Vec<ColumnBinding>,
    pub typed_cols: Vec<TypedColumn>,
    pub rows: Vec<Vec<SqlValue>>,
    hidden: Vec<usize>,
}

fn clr_binding(ty: &SqlType) -> Option<Arc<cassql_types::ClrUdtType>> {
    if let SqlType::ClrUdt(ty) = ty { Some(Arc::new((**ty).clone())) } else { None }
}

impl RelTable {
    pub fn into_result_set(self) -> ResultSet {
        ResultSet {
            columns: self.typed_cols,
            rows: self.rows,
        }
    }

    pub fn from_result_set(rs: ResultSet, alias: Option<String>) -> Self {
        let bindings = rs
            .columns
            .iter()
            .map(|c| ColumnBinding {
                table_alias: alias.clone(),
                column_name: c.name.clone(),
                unicode: unicode_sql_type(&c.sql_type), exact: exact_sql_type(&c.sql_type), clr_type: clr_binding(&c.sql_type),
            })
            .collect();
        Self {
            bindings,
            typed_cols: rs.columns,
            rows: rs.rows,
            hidden: Vec::new(),
        }
    }

    pub fn apply_alias(&mut self, alias: &TableAlias) {
        let mut names = alias.columns.iter();
        for (i, b) in self.bindings.iter_mut().enumerate() {
            b.table_alias = Some(alias.name.clone());
            if self.hidden.contains(&i) { continue; }
            if let Some(col_rename) = names.next() {
                b.column_name = col_rename.clone();
                if let Some(tc) = self.typed_cols.get_mut(i) {
                    tc.name = col_rename.clone();
                }
            }
        }
    }
}

/// Top-level query execution result: either a regular `ResultSet`, a `SELECT ... INTO` row count,
/// or a `SELECT @var = ...` variable-only assignment (no result set emitted).
pub enum QueryExecOutcome {
    ResultSet(ResultSet),
    SelectInto { rows_affected: usize, table: String },
    VarAssignOnly { rows_affected: usize },
}

pub fn execute_query_top(
    engine: &Engine,
    session: &mut SessionState,
    query: &Query,
    outer_ctes: &CteMap,
) -> CasResult<QueryExecOutcome> {
    if cassql_core::det::captures_raft_v4_counters()
        && leftmost_select_into(&query.body).is_some_and(|target| target.parts.len() != 1 || !target.name().starts_with('#')) {
        return Err(crate::change_set::permanent_into_error());
    }
    let _binary_text_scope = crate::eval::BinaryTextScope::enter();
    let _subq_scope = crate::eval::SubqScope::enter();
    let mut ctes = outer_ctes.clone();
    eval_ctes(engine, session, &query.ctes, &mut ctes, None, query.max_recursion)?;

    // Check for SELECT ... INTO or SELECT @var = ... on a single Select body
    if let SetExpr::Select(ref sel) = query.body {
        let all_var_assign = !sel.projection.is_empty()
            && sel
                .projection
                .iter()
                .all(|p| matches!(p, SelectItem::VarAssign { .. }));
        if all_var_assign {
            let count = exec_select_var_assign(engine, session, sel, &ctes, None)?;
            return Ok(QueryExecOutcome::VarAssignOnly {
                rows_affected: count,
            });
        }
    }

    // `SELECT ... INTO t` e `SELECT ... INTO t FROM a UNION [ALL] SELECT ...`: o INTO fica no SELECT mais à esquerda e a tabela
    // recebe o resultado da união inteira (antes, com a união, devolvia as linhas ao cliente e a tabela NÃO era criada, sem erro).
    // A permissão (CREATE TABLE + ALTER no schema) é conferida em `sec::check_stmt` pelo MESMO `leftmost_select_into`.
    if let Some(into_target) = leftmost_select_into(&query.body) {
        let mut rs = execute_query_body(engine, session, query, &ctes, None)?;
        if let Some(ref fc) = query.for_clause {
            rs = apply_for_clause(rs, fc)?;
        }
        let count = materialize_select_into(engine, session, into_target, &rs)?;
        return Ok(QueryExecOutcome::SelectInto {
            rows_affected: count,
            table: into_target.full_name(),
        });
    }

    let mut rs = execute_query_body(engine, session, query, &ctes, None)?;
    if let Some(ref fc) = query.for_clause {
        rs = apply_for_clause(rs, fc)?;
    }
    Ok(QueryExecOutcome::ResultSet(rs))
}

/// Alvo do `SELECT ... INTO` de uma união: o `INTO` fica no primeiro `SELECT` (mais à esquerda) da árvore de operações.
/// Usado pela execução e pela checagem de permissão (`sec::check_stmt`): os dois têm de achar o mesmo alvo.
pub(crate) fn leftmost_select_into(body: &SetExpr) -> Option<&ObjectName> {
    match body {
        SetExpr::SetOperation { left, .. } => leftmost_select_into(left),
        SetExpr::Select(sel) => sel.into.as_ref(),
        _ => None,
    }
}

pub fn execute_query_with_outer(
    engine: &Engine,
    session: &mut SessionState,
    query: &Query,
    outer_ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<ResultSet> {
    // CTEs locais podem conter valores diferentes para cada linha externa.
    let correlated_ctes = outer_row.is_some() && !query.ctes.is_empty();
    let _isolated = correlated_ctes.then(crate::eval::SubqIsolated::enter);
    let _scope = correlated_ctes.then(crate::eval::SubqScope::enter);
    let mut ctes = outer_ctes.clone();
    eval_ctes(engine, session, &query.ctes, &mut ctes, outer_row, query.max_recursion)?;
    let mut rs = execute_query_body(engine, session, query, &ctes, outer_row)?;
    if let Some(ref fc) = query.for_clause {
        rs = apply_for_clause(rs, fc)?;
    }
    Ok(rs)
}

fn eval_ctes(
    engine: &Engine,
    session: &mut SessionState,
    cte_defs: &[Cte],
    ctes: &mut CteMap,
    outer_row: Option<&RowContext<'_>>,
    max_recursion: Option<u32>,
) -> CasResult<()> {
    for cte in cte_defs {
        let key = cte.name.to_ascii_lowercase();
        let mut rs = if let Some((op, anchor, recursive)) = detect_recursive_cte(cte) {
            eval_recursive_cte(
                engine,
                session,
                &cte.name,
                &cte.columns,
                op,
                anchor,
                recursive,
                ctes,
                outer_row,
                max_recursion,
            )?
        } else {
            execute_query_with_outer(engine, session, &cte.query, ctes, outer_row)?
        };
        // Apply CTE column rename list if specified
        for (i, col_name) in cte.columns.iter().enumerate() {
            if let Some(tc) = rs.columns.get_mut(i) {
                tc.name = col_name.clone();
            }
        }
        ctes.insert(key, rs);
    }
    Ok(())
}

/// Usado também pela conferência de permissão (`sec::check_cte_body`): os dois têm de decidir igual o que é a âncora e o ramo
/// recursivo de uma CTE.
pub(crate) fn detect_recursive_cte(cte: &Cte) -> Option<(SetOperator, &SetExpr, &SetExpr)> {
    if let SetExpr::SetOperation { op, left, right } = &cte.query.body {
        if matches!(op, SetOperator::Union | SetOperator::UnionAll)
            && set_expr_references_table(right, &cte.name)
        {
            return Some((*op, left.as_ref(), right.as_ref()));
        }
    }
    None
}

fn set_expr_references_table(se: &SetExpr, target: &str) -> bool {
    match se {
        SetExpr::Select(sel) => sel
            .from
            .iter()
            .any(|twj| table_with_joins_references(twj, target)),
        SetExpr::Query(q) => set_expr_references_table(&q.body, target),
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_references_table(left, target) || set_expr_references_table(right, target)
        }
        SetExpr::Values(_) => false,
    }
}

fn table_with_joins_references(twj: &TableWithJoins, target: &str) -> bool {
    table_factor_references(&twj.relation, target)
        || twj
            .joins
            .iter()
            .any(|j| table_factor_references(&j.relation, target))
}

fn table_factor_references(tf: &TableFactor, target: &str) -> bool {
    match tf {
        TableFactor::Table { name, .. } => {
            name.parts.len() == 1 && name.name().eq_ignore_ascii_case(target)
        }
        TableFactor::Derived { subquery, .. } => set_expr_references_table(&subquery.body, target),
        TableFactor::NestedJoin(inner) => table_with_joins_references(inner, target),
        TableFactor::TableFunction { .. } => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_recursive_cte(
    engine: &Engine,
    session: &mut SessionState,
    cte_name: &str,
    cte_columns: &[String],
    op: SetOperator,
    anchor: &SetExpr,
    recursive: &SetExpr,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
    max_recursion: Option<u32>,
) -> CasResult<ResultSet> {
    // OPTION (MAXRECURSION n): None = 100, 0 = unlimited
    let max_depth: usize = match max_recursion {
        None => MAX_CTE_RECURSION,
        Some(0) => usize::MAX,
        Some(n) => n as usize,
    };
    let key = cte_name.to_ascii_lowercase();
    let collation = session.collation;
    let anchor_rs = execute_set_expr(engine, session, anchor, ctes, outer_row, &[], None)?;
    let mut columns = anchor_rs.columns.clone();
    for (i, col_name) in cte_columns.iter().enumerate() {
        if let Some(tc) = columns.get_mut(i) {
            tc.name = col_name.clone();
        }
    }
    let mut accumulated = anchor_rs.rows.clone();
    let mut seen_keys: HashSet<Vec<u8>> = if op == SetOperator::Union {
        accumulated
            .iter()
            .map(|r| sql_value_group_key(r, collation))
            .collect()
    } else {
        HashSet::new()
    };
    let mut working = anchor_rs.rows;

    let mut depth = 0usize;
    while !working.is_empty() {
        depth += 1;
        crate::eval::SubqScope::invalidate(); // o conjunto de trabalho da CTE muda a cada nivel
        let mut iter_ctes = ctes.clone();
        iter_ctes.insert(
            key.clone(),
            ResultSet {
                columns: columns.clone(),
                rows: working,
            },
        );
        let next_rs = execute_set_expr(engine, session, recursive, &iter_ctes, outer_row, &[], None)?;
        // the limit is hit only when level (max+1) actually produces rows
        if depth > max_depth && !next_rs.rows.is_empty() {
            return Err(CasError::Sql {
                number: 530,
                message: format!(
                    "The statement terminated. The maximum recursion {} has been exhausted before statement completion.",
                    max_depth
                ),
            });
        }
        let mut next_working = Vec::new();
        for row in next_rs.rows {
            if op == SetOperator::Union {
                let k = sql_value_group_key(&row, collation);
                if seen_keys.insert(k) {
                    accumulated.push(row.clone());
                    next_working.push(row);
                }
            } else {
                accumulated.push(row.clone());
                next_working.push(row);
            }
        }
        working = next_working;
    }

    // O tipo da âncora pode não comportar o passo recursivo (o SQL Server dá 240): aí vale o deduzido de todas as linhas.
    for (i, column) in columns.iter_mut().enumerate() {
        if matches!(column.sql_type, SqlType::Decimal { .. }) {
            let anchor = column.sql_type.clone();
            column.sql_type = declared_decimal(&accumulated, i, infer_column_type_from_rows(&accumulated, i, anchor.clone()), || Some(anchor));
        }
    }
    Ok(ResultSet {
        columns,
        rows: accumulated,
    })
}

fn execute_query_body(
    engine: &Engine,
    session: &mut SessionState,
    query: &Query,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<ResultSet> {
    if let Some(of) = query.offset_fetch.as_ref() {
        if query.order_by.is_empty() {
            return Err(CasError::Sql {
                number: 153,
                message: "Invalid usage of the option NEXT in the FETCH statement.".into(),
            });
        }
        if let Some(Expr::Literal(Literal::Int(n))) = of.fetch.as_ref() {
            if *n <= 0 {
                return Err(CasError::Sql {
                    number: 10744,
                    message: "The number of rows provided for a FETCH clause must be greater then zero.".into(),
                });
            }
        }
    }
    execute_set_expr(
        engine,
        session,
        &query.body,
        ctes,
        outer_row,
        &query.order_by,
        query.offset_fetch.as_ref(),
    )
}

/// Tamanho comum de duas colunas de texto ou de binário de uma união: o MAIOR dos dois (`varchar(10)` ∪ `varchar(50)` =
/// `varchar(50)`; qualquer lado `max` dá `max`); o tipo é o de maior precedência (`nvarchar` vence `varchar`, `varchar` vence
/// `char`). Antes a união ficava com o tipo do 1º ramo, e `SELECT INTO` criava a coluna pequena, com os valores do 2º ramo
/// gravados maiores que ela.
fn widen_set_text_type(a: &SqlType, b: &SqlType) -> Option<SqlType> {
    use SqlType::{Binary, Char, NChar, NVarChar, VarBinary, VarChar};
    let len = |t: &SqlType| match t {
        Char { len } | NChar { len } | Binary { len } => Some(*len),
        VarChar { max } | NVarChar { max } | VarBinary { max } => *max,
        _ => None,
    };
    // um lado `max` (sem tamanho) torna o resultado `max`
    let wide = match (len(a), len(b)) {
        (Some(x), Some(y)) => Some(x.max(y)),
        _ => None,
    };
    let n = matches!(a, NChar { .. } | NVarChar { .. }) || matches!(b, NChar { .. } | NVarChar { .. });
    let var = matches!(a, VarChar { .. } | NVarChar { .. } | VarBinary { .. }) || matches!(b, VarChar { .. } | NVarChar { .. } | VarBinary { .. });
    match (a, b) {
        (Char { .. } | VarChar { .. } | NChar { .. } | NVarChar { .. }, Char { .. } | VarChar { .. } | NChar { .. } | NVarChar { .. }) => Some(match (n, var) {
            // `nchar(n)`/`nvarchar(n)` vão até 4000 caracteres: `char(8000)` ∪ `nchar(1)` anunciava `nchar(8000)` (o encoder cortava
            // em 4000 sem erro) e `char(5000)` ∪ `N'b'` criava `nvarchar(5000)` no `SELECT INTO`, tipos que não existem. Acima de
            // 4000 o resultado é `nvarchar(max)`.
            (true, _) if wide.is_some_and(|w| w > 4000) => NVarChar { max: None },
            (true, true) => NVarChar { max: wide },
            (true, false) => NChar { len: wide.unwrap_or(1) },
            (false, true) => VarChar { max: wide },
            (false, false) => Char { len: wide.unwrap_or(1) },
        }),
        (Binary { .. } | VarBinary { .. }, Binary { .. } | VarBinary { .. }) => Some(if var { VarBinary { max: wide } } else { Binary { len: wide.unwrap_or(1) } }),
        _ => None,
    }
}

/// `vector` com texto: o resultado é texto `(max)` (`varchar` para `char`/`varchar`, `nvarchar` para `nchar`/`nvarchar`).
fn widen_vector_text_type(a: &SqlType, b: &SqlType) -> Option<SqlType> {
    use SqlType::{Char, NChar, NVarChar, VarChar, Vector};
    match (a, b) {
        (Vector { .. }, t) | (t, Vector { .. }) => match t {
            Char { .. } | VarChar { .. } => Some(VarChar { max: None }),
            NChar { .. } | NVarChar { .. } => Some(NVarChar { max: None }),
            _ => None,
        },
        _ => None,
    }
}

/// Texto com binário: o binário (menor precedência) vira texto e o tamanho é o maior dos dois (`varchar(5)` ∪ `varbinary(4)` =
/// `varchar(5)`; `char(3)` ∪ `binary(8)` = `varchar(8)`).
fn widen_text_binary_type(a: &SqlType, b: &SqlType) -> Option<SqlType> {
    use SqlType::{Binary, Char, NChar, NVarChar, VarBinary, VarChar};
    let como_texto = |t: &SqlType| match t {
        Binary { len } => Some(Char { len: *len }),
        VarBinary { max } => Some(VarChar { max: *max }),
        _ => None,
    };
    match (a, b) {
        (Char { .. } | VarChar { .. } | NChar { .. } | NVarChar { .. }, Binary { .. } | VarBinary { .. }) => widen_set_text_type(a, &como_texto(b)?),
        (Binary { .. } | VarBinary { .. }, Char { .. } | VarChar { .. } | NChar { .. } | NVarChar { .. }) => widen_set_text_type(&como_texto(a)?, b),
        _ => None,
    }
}

/// `char(n)`/`nchar(n)` e `binary(n)` têm tamanho fixo: o valor do ramo menor sai completado (`char(3)` `'ab '` numa união
/// com `char(8)` vira `'ab      '`; `binary(2)` ganha zeros à direita), como no SQL Server.
fn pad_set_values(rs: &mut ResultSet, col: usize, t: &SqlType) {
    // sem tamanho fixo não há o que completar: sem esta saída cada nível da união varria de novo todas as linhas acumuladas
    // (200 ramos `varchar`: 415 ms contra 290 da v0.1.1)
    if !matches!(t, SqlType::Char { .. } | SqlType::NChar { .. } | SqlType::Binary { .. }) {
        return;
    }
    for row in rs.rows.iter_mut() {
        match (row.get_mut(col), t) {
            (Some(SqlValue::String(s)), SqlType::Char { len } | SqlType::NChar { len }) => {
                let n = if matches!(t, SqlType::NChar { .. }) { cassql_types::convert::utf16_len(s) } else { s.chars().count() };
                if n < *len {
                    s.push_str(&" ".repeat(*len - n));
                }
            }
            (Some(SqlValue::Bytes(b)), SqlType::Binary { len }) if b.len() < *len => b.resize(*len, 0),
            _ => {}
        }
    }
}

/// Colunas de um ramo de união que são o literal `NULL` SEM tipo (`SELECT NULL`, `SELECT NULL AS x`): o SQL Server não deixa
/// esse `NULL` impor o tipo `int` ao outro ramo (`SELECT NULL UNION ALL SELECT 'texto'` devolve `texto`). Decide-se pelo AST,
/// nunca pelos dados: `CAST(NULL AS t)`, coluna de tabela (mesmo vazia ou só com `NULL`), variável e subconsulta TÊM tipo
/// e o mantêm.
fn untyped_null_cols(body: &SetExpr, ncols: usize) -> Vec<bool> {
    match body {
        SetExpr::Select(sel) => {
            // `*` expande para um número de colunas desconhecido aqui: só valem as posições ANTES do 1º item que não é expressão
            let prefixo = sel.projection.iter().take_while(|p| matches!(p, SelectItem::Expr { .. })).count();
            (0..ncols)
                .map(|i| i < prefixo && matches!(sel.projection.get(i), Some(SelectItem::Expr { expr: Expr::Literal(Literal::Null), .. })))
                .collect()
        }
        SetExpr::Query(q) => untyped_null_cols(&q.body, ncols),
        SetExpr::SetOperation { left, right, .. } => {
            let (a, b) = (untyped_null_cols(left, ncols), untyped_null_cols(right, ncols));
            a.iter().zip(&b).map(|(x, y)| *x && *y).collect()
        }
        SetExpr::Values(rows) => (0..ncols)
            .map(|i| !rows.is_empty() && rows.iter().all(|r| matches!(r.get(i), Some(Expr::Literal(Literal::Null)))))
            .collect(),
    }
}

/// Promotes both sides of a set operation to the higher-precedence type per column
/// (`SELECT 1 UNION ALL SELECT 2.5` -> decimal). Text and binary columns take the larger of the two sizes (e `char`/`binary`
/// do ramo menor são completados); variant / xml are left alone. O tipo vem do TIPO declarado de cada ramo, não dos dados:
/// ramo vazio ou só com `NULL` e tipado (`int`, `decimal(5,2)`, `date`...) converte os valores do outro ramo (ou dá
/// 245/241/8114/8169) e dita a escala do decimal. `l_nulo`/`r_nulo` marcam o literal `NULL` sem tipo, que toma o tipo do outro.
fn coerce_udt_set_column(engine: &Engine, session: &SessionState, result: &mut ResultSet, index: usize,
    ty: &cassql_types::ClrUdtType) -> CasResult<()> {
    let mut values: Vec<_> = result.rows.iter_mut().map(|row| std::mem::replace(&mut row[index], SqlValue::Null)).collect();
    crate::clr::coerce_udt_rows(engine, session, ty, &mut values)?;
    for (row, value) in result.rows.iter_mut().zip(values) { row[index] = value; }
    result.columns[index].sql_type = SqlType::ClrUdt(Box::new(ty.clone()));
    Ok(())
}

fn unify_set_columns(engine: &Engine, session: &SessionState, l: &mut ResultSet, r: &mut ResultSet, l_nulo: &[bool], r_nulo: &[bool]) -> CasResult<()> {
    use cassql_types::{cast, higher_precedence};
    let is_text = |t: &SqlType| matches!(t, SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. });
    let is_opaque = |t: &SqlType| matches!(t, SqlType::SqlVariant | SqlType::Xml | SqlType::RowVersion | SqlType::Binary { .. } | SqlType::VarBinary { .. });
    for i in 0..l.columns.len() {
        let (lt, rt) = (l.columns[i].sql_type.clone(), r.columns[i].sql_type.clone());
        // `NULL` literal sem tipo de um lado só: toma o tipo do outro ramo (os valores são todos NULL, nada a converter)
        let (ln, rn) = (l_nulo.get(i).copied().unwrap_or(false), r_nulo.get(i).copied().unwrap_or(false));
        if ln && !rn {
            l.columns[i].sql_type = rt;
            continue;
        }
        if rn && !ln {
            r.columns[i].sql_type = lt;
            continue;
        }
        if matches!(lt, SqlType::ClrUdt(_)) || matches!(rt, SqlType::ClrUdt(_)) {
            match (&lt, &rt) {
                (SqlType::ClrUdt(_), SqlType::ClrUdt(_)) if lt == rt => (),
                (SqlType::ClrUdt(ty), SqlType::Binary { .. } | SqlType::VarBinary { .. }) => {
                    coerce_udt_set_column(engine, session, r, i, ty)?;
                }
                (SqlType::Binary { .. } | SqlType::VarBinary { .. }, SqlType::ClrUdt(ty)) => {
                    coerce_udt_set_column(engine, session, l, i, ty)?;
                }
                _ => return Err(crate::eval::udt_mismatch()),
            }
            continue;
        }
        // ramo SEM linhas e com o tipo-reserva `nvarchar(max)` (expressão calculada de tipo desconhecido: `0x01`,
        // `HASHBYTES(...)`) não dita o tipo ao ramo binário: o binário mantém o seu (senão virava texto e os bytes saíam crus).
        let eh_binario = |t: &SqlType| matches!(t, SqlType::Binary { .. } | SqlType::VarBinary { .. });
        let reserva = |rs: &ResultSet, t: &SqlType| rs.rows.is_empty() && matches!(t, SqlType::NVarChar { max: None });
        if reserva(l, &lt) && eh_binario(&rt) {
            l.columns[i].sql_type = rt;
            continue;
        }
        if reserva(r, &rt) && eh_binario(&lt) {
            r.columns[i].sql_type = lt;
            continue;
        }
        // `vector` com texto: o vetor vira texto `(max)`. O texto do vetor (`[1.0000000e+000,...]`) passa de qualquer tamanho do
        // outro ramo, e o tipo do texto (`varchar(7)` de `'[4,5,6]'`) cortava o vetor em `[1.0000`.
        if let Some(t) = widen_vector_text_type(&lt, &rt) {
            for rs in [&mut *l, &mut *r] {
                for row in rs.rows.iter_mut() {
                    if let Some(v) = row.get_mut(i) {
                        if !v.is_null() && !matches!(v, SqlValue::String(_)) {
                            *v = cast(v, &t)?;
                        }
                    }
                }
            }
            l.columns[i].sql_type = t.clone();
            r.columns[i].sql_type = t;
            continue;
        }
        // binário com texto: o binário (menor precedência) vira texto e o tamanho comum é o maior dos dois. Antes ficava o tipo do
        // 1º ramo e o valor do outro ia sem converter (`binary(2)` com 3 bytes: o `sqlcmd` abortava a leitura).
        if let Some(t) = widen_text_binary_type(&lt, &rt) {
            for rs in [&mut *l, &mut *r] {
                for row in rs.rows.iter_mut() {
                    if let Some(v) = row.get_mut(i) {
                        if matches!(v, SqlValue::Bytes(_)) {
                            *v = cast(v, &t)?;
                        }
                    }
                }
                pad_set_values(rs, i, &t);
            }
            l.columns[i].sql_type = t.clone();
            r.columns[i].sql_type = t;
            continue;
        }
        // texto com texto e binário com binário: o tamanho comum é o maior dos dois ramos
        if let Some(t) = widen_set_text_type(&lt, &rt) {
            pad_set_values(l, i, &t);
            pad_set_values(r, i, &t);
            l.columns[i].sql_type = t.clone();
            r.columns[i].sql_type = t;
            continue;
        }
        // número, data e GUID têm precedência maior que `binary`: o binário converte ao tipo do outro ramo (`7 UNION ALL
        // 0x0102` = 7 e 258; antes o binário era "opaco" e a coluna `int` recebia 0). `xml` não recebe esses tipos: o SQL
        // Server dá o 257 (antes devolvia 0 e o `SELECT INTO` criava a tabela `int` com o texto xml, ilegível).
        let escalar = |t: &SqlType| {
            use SqlType::*;
            matches!(
                t,
                Bit | TinyInt | SmallInt | Int | BigInt | Decimal { .. } | Numeric { .. } | Money | SmallMoney | Float { .. } | Real
                    | Date | Time { .. } | DateTime | SmallDateTime | DateTime2 { .. } | DateTimeOffset { .. } | UniqueIdentifier
            )
        };
        let binario = eh_binario;
        let xml_com_escalar = (matches!(lt, SqlType::Xml) && escalar(&rt)) || (matches!(rt, SqlType::Xml) && escalar(&lt));
        if xml_com_escalar {
            let outro = if matches!(lt, SqlType::Xml) { &rt } else { &lt };
            return Err(CasError::Sql {
                number: 257,
                message: format!(
                    "Implicit conversion from data type {} to xml is not allowed. Use the CONVERT function to run this query.",
                    sql_type_to_string(outro).split('(').next().unwrap_or("int")
                ),
            });
        }
        let bin_escalar = (binario(&lt) && escalar(&rt)) || (escalar(&lt) && binario(&rt));
        if lt == rt || (!bin_escalar && (is_opaque(&lt) || is_opaque(&rt))) || (is_text(&lt) && is_text(&rt)) {
            continue;
        }
        let mut target = higher_precedence(&lt, &rt);
        // `datetime2`/`time`/`datetimeoffset`: a escala é a MAIOR dos dois ramos. O tipo de maior precedência trazia a escala de um
        // ramo só e a conversão cortava a fração de segundo do outro (`datetime2(3)` ∪ `datetime2(7)` saía `datetime2(3)`).
        let escala_tempo = |t: &SqlType| match t {
            SqlType::DateTime2 { scale } | SqlType::Time { scale } | SqlType::DateTimeOffset { scale } => Some(*scale),
            // `datetime` tem escala implícita 3 (milissegundos): `datetime2(0)` ∪ `datetime` é `datetime2(3)` e o `.997` fica
            SqlType::DateTime => Some(3),
            _ => None,
        };
        if let Some(s) = escala_tempo(&lt).max(escala_tempo(&rt)) {
            target = match target {
                SqlType::DateTime2 { .. } => SqlType::DateTime2 { scale: s },
                SqlType::Time { .. } => SqlType::Time { scale: s },
                SqlType::DateTimeOffset { .. } => SqlType::DateTimeOffset { scale: s },
                other => other,
            };
        }
        if matches!(target, SqlType::Decimal { .. } | SqlType::Numeric { .. }) {
            // a escala é a maior entre os TIPOS dos dois ramos (um ramo vazio ou só NULL conta) e os valores
            let escala = |t: &SqlType| match t {
                SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } => *scale,
                SqlType::Money | SqlType::SmallMoney => 4,
                _ => 0,
            };
            let mut scale = escala(&lt).max(escala(&rt));
            for row in l.rows.iter().chain(r.rows.iter()) {
                if let Some(SqlValue::Decimal { scale: s, .. }) = row.get(i) {
                    scale = scale.max(*s);
                }
            }
            // os dígitos inteiros limitam a escala (`12345.6` ∪ `decimal(38,38)` dava 8115): os do TIPO declarado, como a regra do
            // SQL Server (`int` ∪ `decimal(38,38)` = `decimal(38,28)`), e os dos valores onde o tipo não diz (decimal calculado
            // é anunciado com precisão 38)
            let inteiros = l.rows.iter().chain(r.rows.iter()).filter_map(|row| match row.get(i) {
                Some(SqlValue::Decimal { value, scale }) => Some((*value, *scale)),
                Some(v @ (SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_))) => v.to_i64().ok().map(|n| (i128::from(n), 0)),
                _ => None,
            });
            let declarados = digitos_inteiros_do_tipo(&lt).max(digitos_inteiros_do_tipo(&rt));
            let scale = decimal_scale_that_fits(scale, declarados, inteiros);
            // `decimal(38, s)` conta só pelos valores e `bit` não conta: aí a precisão segue 38.
            let aberto = |t: &SqlType| matches!(t, SqlType::Decimal { precision: 38, .. } | SqlType::Numeric { precision: 38, .. } | SqlType::Bit);
            let precision = if aberto(&lt) || aberto(&rt) || cassql_core::det::is_active() { 38 } else { (declarados + scale).clamp(1, 38) };
            target = SqlType::Decimal { precision, scale };
        }
        for rs in [&mut *l, &mut *r] {
            for row in rs.rows.iter_mut() {
                if let Some(v) = row.get_mut(i) {
                    if v.is_null() || v.sql_type() == target {
                        continue;
                    }
                    let same_family = matches!((&*v, &target), (SqlValue::Decimal { scale, .. }, SqlType::Decimal { scale: ts, .. }) if scale == ts);
                    if same_family {
                        continue;
                    }
                    *v = cast(v, &target).map_err(|e| match (&*v, e) {
                        (SqlValue::String(s), CasError::Sql { number: 8114, .. } | CasError::Sql { number: 245, .. }) => CasError::Sql {
                            number: 245,
                            message: format!(
                                "Conversion failed when converting the varchar value '{}' to data type {}.",
                                s,
                                sql_type_to_string(&target).split('(').next().unwrap_or("int")
                            ),
                        },
                        (_, e) => e,
                    })?;
                }
            }
        }
        l.columns[i].sql_type = target.clone();
        r.columns[i].sql_type = target;
    }
    Ok(())
}

fn execute_set_expr(
    engine: &Engine,
    session: &mut SessionState,
    body: &SetExpr,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
    order_by: &[OrderByExpr],
    offset_fetch: Option<&cassql_sql_parser::OffsetFetch>,
) -> CasResult<ResultSet> {
    match body {
        SetExpr::Select(sel) => {
            execute_select(engine, session, sel, ctes, outer_row, order_by, offset_fetch)
        }
        SetExpr::Query(inner) => {
            let mut rs = execute_query_with_outer(engine, session, inner, ctes, outer_row)?;
            rs = apply_order_and_offset(engine, session, rs, order_by, offset_fetch, ctes, outer_row)?;
            Ok(rs)
        }
        SetExpr::Values(rows_exprs) => {
            let empty_row = match outer_row {
                Some(o) => RowContext::with_outer(o),
                None => RowContext::empty(),
            };
            let mut rows = Vec::with_capacity(rows_exprs.len());
            let mut col_count = 0usize;
            let mut udt_columns = Vec::new();
            let has_clr_types = cassql_catalog::has_clr_types();
            for r_exprs in rows_exprs {
                let mut vals = Vec::with_capacity(r_exprs.len());
                for (index, e) in r_exprs.iter().enumerate() {
                    if has_clr_types && udt_columns.get(index).is_none_or(Option::is_none) {
                        if let Some(ty) = crate::eval::udt_expr_type(engine, session, &empty_row, e)? {
                            if index >= udt_columns.len() { udt_columns.resize_with(index + 1, || None); }
                            udt_columns[index] = Some(SqlType::ClrUdt(Box::new(ty)));
                        }
                    }
                    vals.push(eval_expr(engine, session, e, &empty_row, ctes, None)?);
                }
                col_count = col_count.max(vals.len());
                rows.push(vals);
            }
            let columns: Vec<TypedColumn> = (0..col_count)
                .map(|i| {
                    let sql_type = udt_columns.get_mut(i).and_then(Option::take)
                        .unwrap_or_else(|| infer_column_type_from_rows(&rows, i, SqlType::SqlVariant));
                    // `VALUES (1), (2.5)`: o tipo vem da 1ª linha (int) e o 2,5 chegava como 2.
                    let sql_type = match sql_type {
                        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => promote_int_column(&rows, i, sql_type, true),
                        other => other,
                    };
                    let sql_type = declared_decimal(&rows, i, sql_type, || {
                        let exprs = || rows_exprs.iter().filter_map(|r| r.get(i));
                        let types = exprs().map(|e| crate::eval::numeric_type(engine, session, &empty_row, ctes, e)).collect();
                        exact_sql_type(&cassql_plan::merge_branch_types(exprs(), types))
                    });
                    TypedColumn {
                        name: format!("column{}", i + 1),
                        sql_type,
                        nullable: true,
                    }
                })
                .collect();
            // `VALUES (1), ('abc')`: o SQL Server converte o texto ao tipo numérico (maior precedência) ou dá 245;
            // antes o encoder TDS escrevia `0` sem erro.
            for (i, c) in columns.iter().enumerate() {
                coerce_text_in_numeric_column(&mut rows, i, &c.sql_type)?;
            }
            let rs = ResultSet { columns, rows };
            apply_order_and_offset(engine, session, rs, order_by, offset_fetch, ctes, outer_row)
        }
        SetExpr::SetOperation { op, left, right } => {
            let mut lrs = execute_set_expr(engine, session, left, ctes, outer_row, &[], None)?;
            let mut rrs = execute_set_expr(engine, session, right, ctes, outer_row, &[], None)?;
            if lrs.columns.len() != rrs.columns.len() {
                return Err(CasError::Sql {
                    number: 205,
                    message: "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists.".into(),
                });
            }
            let (l_nulo, r_nulo) = (untyped_null_cols(left, lrs.columns.len()), untyped_null_cols(right, rrs.columns.len()));
            unify_set_columns(engine, session, &mut lrs, &mut rrs, &l_nulo, &r_nulo)?;
            let collation = session.collation;
            let columns = lrs.columns;
            if !matches!(op, SetOperator::UnionAll) {
                for ty in columns.iter().filter_map(|col| clr_binding(&col.sql_type)) {
                    crate::eval::check_udt_order(Some(&ty), "DISTINCT")?;
                }
            }
            let rows = match op {
                SetOperator::UnionAll => {
                    let mut out = lrs.rows;
                    out.extend(rrs.rows);
                    out
                }
                SetOperator::Union => {
                    let mut seen = HashSet::new();
                    let mut out = Vec::new();
                    for r in lrs.rows.into_iter().chain(rrs.rows) {
                        if seen.insert(sql_value_group_key(&r, collation)) {
                            out.push(r);
                        }
                    }
                    out
                }
                SetOperator::Intersect => {
                    let right_keys: HashSet<Vec<u8>> = rrs
                        .rows
                        .iter()
                        .map(|r| sql_value_group_key(r, collation))
                        .collect();
                    let mut seen = HashSet::new();
                    let mut out = Vec::new();
                    for r in lrs.rows {
                        let k = sql_value_group_key(&r, collation);
                        if right_keys.contains(&k) && seen.insert(k) {
                            out.push(r);
                        }
                    }
                    out
                }
                SetOperator::Except => {
                    let right_keys: HashSet<Vec<u8>> = rrs
                        .rows
                        .iter()
                        .map(|r| sql_value_group_key(r, collation))
                        .collect();
                    let mut seen = HashSet::new();
                    let mut out = Vec::new();
                    for r in lrs.rows {
                        let k = sql_value_group_key(&r, collation);
                        if !right_keys.contains(&k) && seen.insert(k) {
                            out.push(r);
                        }
                    }
                    out
                }
            };
            let rs = ResultSet { columns, rows };
            apply_order_and_offset(engine, session, rs, order_by, offset_fetch, ctes, outer_row)
        }
    }
}

fn exec_select_var_assign(
    engine: &Engine,
    session: &mut SessionState,
    sel: &Select,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<usize> {
    // `SELECT @v = MAX(x), @n = COUNT(*) FROM t`: run as a normal aggregate select, then assign from its rows.
    let known = crate::clr::aggregate_names(engine);
    let is_aggregate = |name: &ObjectName| is_query_aggregate(name, &session.current_db, &known);
    let has_agg = sel.projection.iter().any(|i| match i {
        SelectItem::VarAssign { expr, .. } => expr_contains_aggregate(expr, &is_aggregate),
        _ => false,
    }) || !sel.group_by.is_empty();
    if has_agg {
        let mut sel2 = sel.clone();
        sel2.projection = sel
            .projection
            .iter()
            .map(|i| match i {
                SelectItem::VarAssign { variable, expr, .. } => SelectItem::Expr {
                    expr: expr.clone(),
                    alias: Some(variable.clone()),
                },
                other => other.clone(),
            })
            .collect();
        let rs = execute_select(engine, session, &sel2, ctes, outer_row, &[], None)?;
        for (item, column) in sel.projection.iter().zip(&rs.columns) {
            if let (SelectItem::VarAssign { variable, .. }, SqlType::ClrUdt(source)) = (item, &column.sql_type) {
                crate::procedural::check_clr_variable_assignment(session, variable, source)?;
            }
            if let SelectItem::VarAssign { variable, .. } = item {
                crate::procedural::check_binary_var_assignment(session, &variable.to_ascii_lowercase(), || crate::eval::unicode_sql_type(&column.sql_type))?;
            }
        }
        for row in &rs.rows {
            for (idx, item) in sel.projection.iter().enumerate() {
                if let SelectItem::VarAssign { variable, op, .. } = item {
                    let rhs = row.get(idx).cloned().unwrap_or(SqlValue::Null);
                    let key = variable.to_ascii_lowercase();
                    let cur = session.variables.get(&key).cloned().unwrap_or(SqlValue::Null);
                    let next = apply_assign_op(&cur, *op, &rhs, || (procedural::operand_var_type(&session.variables, &key), Some(rs.columns[idx].sql_type.clone())))?;
                    let next = crate::procedural::coerce_var_assignment(engine, session, &key, next)?;
                    session.variables.insert(key, next);
                }
            }
        }
        return Ok(rs.rows.len());
    }
    let base = eval_from_and_where(engine, session, &sel.from, sel.where_clause.as_ref(), ctes, outer_row)?;
    if cassql_catalog::has_clr_types() {
        let ctx = RowContext { columns: base.bindings.clone(), values: Vec::new(), outer: outer_row };
        for item in &sel.projection {
            if let SelectItem::VarAssign { variable, expr, .. } = item {
                if let Some(source) = crate::eval::udt_expr_type(engine, session, &ctx, expr)? {
                    crate::procedural::check_clr_variable_assignment(session, variable, &source)?;
                }
            }
        }
    }
    let mut matched = 0usize;
    for row_vals in &base.rows {
        matched += 1;
        let rctx = RowContext {
            columns: base.bindings.clone(),
            values: row_vals.clone(),
            outer: outer_row,
        };
        for item in &sel.projection {
            if let SelectItem::VarAssign { variable, op, expr } = item {
                let rhs = eval_expr(engine, session, expr, &rctx, ctes, None)?;
                let key = variable.to_ascii_lowercase();
                crate::procedural::check_binary_var_assignment(session, &key, || crate::eval::unicode_expr(engine, session, &rctx, ctes, expr))?;
                let cur = session
                    .variables
                    .get(&key)
                    .cloned()
                    .unwrap_or(SqlValue::Null);
                let next = apply_assign_op(&cur, *op, &rhs, || (procedural::operand_var_type(&session.variables, &key),
                    crate::eval::operand_type(engine, session, &rctx, ctes, expr)))?;
                let next = crate::procedural::coerce_var_assignment(engine, session, &key, next)?;
                session.variables.insert(key, next);
                session.effects += 1;
            }
        }
    }
    Ok(matched)
}

/// Evaluates `FROM` + `JOIN`s + optional `WHERE` filter.
/// Also reused by `UPDATE ... FROM` and `DELETE ... FROM` in `lib.rs`.
pub fn eval_from_and_where(
    engine: &Engine,
    session: &mut SessionState,
    from: &[TableWithJoins],
    where_clause: Option<&Expr>,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    eval_from_with_reservation(engine, session, from, where_clause, ctes, outer_row, None)
}

#[derive(Clone, Copy)]
struct QueueRead<'a> {
    order_by: &'a [OrderByExpr],
    limit: usize,
}

#[allow(clippy::too_many_arguments)]
fn eval_from_with_reservation(
    engine: &Engine, session: &mut SessionState, from: &[TableWithJoins], where_clause: Option<&Expr>,
    ctes: &CteMap, outer_row: Option<&RowContext<'_>>, queue: Option<QueueRead<'_>>,
) -> CasResult<RelTable> {
    if from.is_empty() {
        // Single dummy row (SELECT without FROM)
        let rctx = match outer_row {
            Some(o) => RowContext::with_outer(o),
            None => RowContext::empty(),
        };
        let keep = match where_clause {
            Some(w) => eval_bool(engine, session, w, &rctx, ctes, None)?,
            None => true,
        };
        return Ok(RelTable {
            bindings: Vec::new(),
            typed_cols: Vec::new(),
            rows: if keep { vec![Vec::new()] } else { Vec::new() },
            hidden: Vec::new(),
        });
    }

    use crate::query_store::Access;
    let observation = session.query_store_observation.as_mut().filter(|o| o.target == from.as_ptr() as usize);
    let observed = observation.is_some();
    let forced = observation.and_then(|o| {
        o.access = o.base.clone().unwrap_or(Access::Executor);
        let (_, plan) = o.forced.as_ref()?;
        let compatible = match (plan, &o.base) {
            (Access::Scan { .. }, base) => Some(plan) == base.as_ref(),
            (Access::Seek { table, object_id, .. }, Some(Access::Scan { table: current, object_id: current_id })) => table == current && object_id == current_id,
            _ => false,
        };
        o.failure = if compatible { 0 } else { 8698 };
        compatible.then(|| plan.clone())
    });
    // Index Seek fast-path for single regular table with no joins and equality predicate in WHERE
    if from.len() == 1 && from[0].joins.is_empty() {
        if let TableFactor::Table { name, alias, hints } = &from[0].relation {
            if let Some(reservation) = Reservation::new(session, hints)? {
                if let Some(o) = session.query_store_observation.as_mut().filter(|_| forced.is_some()) { o.failure = 8698; }
                let mut filtered = false;
                let mut rel = eval_named_table(engine, session, (name, alias.as_ref(), hints), ctes, outer_row,
                    Some((reservation, where_clause, queue, false)), &mut filtered)?;
                if !filtered {
                    if let Some(expr) = where_clause { filter_udt_where(engine, session, &mut rel, expr, ctes, outer_row)?; }
                }
                return Ok(rel);
            }
            if let Some(where_expr) = where_clause.filter(|_| !matches!(forced, Some(Access::Scan { .. }))) {
                let seek = match &forced {
                    Some(Access::Seek { index, table, object_id }) => Some((index.as_str(), table.as_str(), *object_id)),
                    _ => None,
                };
                let mut rel = try_index_seek_table(engine, session, (name, alias.as_ref(), hints), where_expr, ctes, (outer_row, observed, seek))?;
                if rel.is_none() && seek.is_some() {
                    if let Some(o) = session.query_store_observation.as_mut() {
                        if o.failure == 0 { o.failure = 8698; }
                    }
                    rel = try_index_seek_table(engine, session, (name, alias.as_ref(), hints), where_expr, ctes, (outer_row, observed, None))?;
                }
                if let Some(mut seek_rel) = rel {
                    // Apply full WHERE clause to filter any residual predicates
                    filter_udt_where(engine, session, &mut seek_rel, where_expr, ctes, outer_row)?;
                    return Ok(seek_rel);
                }
            } else if let Some(o) = session.query_store_observation.as_mut().filter(|_| matches!(forced, Some(Access::Seek { .. } | Access::Executor))) {
                o.failure = 8698;
            }
        }
    }

    let mut combined = eval_join_sources(engine, session, &from[0], ctes, outer_row, where_clause)?;
    for extra in &from[1..] {
        let right = eval_join_sources(engine, session, extra, ctes, outer_row, where_clause)?;
        combined = cross_join_tables(engine, session, combined, right)?;
    }

    if let Some(wc) = where_clause {
        let plan = if let Expr::Binary { left, op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, right } = wc {
            let simple = |expr: &Expr| matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_) | Expr::Variable(_));
            (if simple(right) { crate::clr::batch_function(engine, session, left) } else { None })
                .or_else(|| if matches!(left.as_ref(), Expr::Literal(_)) { crate::clr::batch_function(engine, session, right) } else { None })
        } else { crate::clr::batch_function(engine, session, wc) };
        if let Some((call, function)) = plan.filter(|_| combined.rows.len() > 1) {
            let key = expr_key(call);
            let mut filtered = Vec::new();
            let mut rows = combined.rows.into_iter();
            loop {
                let block: Vec<_> = rows.by_ref().take(cassql_platform::clr_host::CLR_BLOCK).collect();
                if block.is_empty() { break; }
                let (values, error) = crate::clr::batch_values(engine, session, (call, &function), &combined.bindings,
                    block.iter().map(|row| (row, None)), ctes, outer_row)?;
                for (row, value) in block.into_iter().zip(values) {
                    let ctx = RowContext { columns: combined.bindings.clone(), values: row, outer: outer_row };
                    if eval_bool(engine, session, wc, &ctx, ctes, Some(&HashMap::from([(key.clone(), value)])))? { filtered.push(ctx.values); }
                }
                if let Some(error) = error { return Err(error); }
            }
            combined.rows = filtered;
            return Ok(combined);
        }
        filter_udt_where(engine, session, &mut combined, wc, ctes, outer_row)?;
    }

    Ok(combined)
}

fn filter_udt_where(engine: &Engine, session: &mut SessionState, rel: &mut RelTable, predicate: &Expr,
    ctes: &CteMap, outer: Option<&RowContext<'_>>) -> CasResult<()> {
    let mut context = RowContext { columns: rel.bindings.clone(), values: Vec::new(), outer };
    let candidate = match predicate {
        Expr::Binary { left, op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, right }
            if matches!(right.as_ref(), Expr::Literal(_) | Expr::Variable(_)) => left.as_ref(),
        Expr::Binary { left, op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge, right }
            if matches!(left.as_ref(), Expr::Literal(_) | Expr::Variable(_)) => right.as_ref(),
        _ => predicate,
    };
    let batch = rel.rows.len() > 1 && crate::eval::udt_projection(engine, session, &context, candidate)?.is_some();
    let mut rows = std::mem::take(&mut rel.rows).into_iter();
    if batch {
        loop {
            let mut block: Vec<_> = rows.by_ref().take(cassql_platform::clr_host::CLR_BLOCK).map(|row| (row, HashMap::new())).collect();
            if block.is_empty() { break; }
            crate::eval::batch_udt_projection(engine, session, candidate, &rel.bindings, &mut block, ctes, outer)?;
            for (values, overrides) in block {
                context.values = values;
                if eval_bool(engine, session, predicate, &context, ctes, Some(&overrides))? { rel.rows.push(std::mem::take(&mut context.values)); }
            }
        }
    } else {
        for values in rows {
            context.values = values;
            if eval_bool(engine, session, predicate, &context, ctes, None)? { rel.rows.push(std::mem::take(&mut context.values)); }
        }
    }
    Ok(())
}

/// Checks if a single-table scan can use a B-Tree Index Seek for `WHERE col = literal`
/// (including inside `AND` conjunctions).
type SeekRequest<'a> = (Option<&'a RowContext<'a>>, bool, Option<(&'a str, &'a str, i32)>);

fn try_index_seek_table(
    engine: &Engine,
    session: &mut SessionState,
    (name, alias, hints): (&ObjectName, Option<&TableAlias>, &[String]),
    where_expr: &Expr,
    ctes: &CteMap,
    (outer_row, observed, forced): SeekRequest<'_>,
) -> CasResult<Option<RelTable>> {
    if crate::replica_read(session) {
        return Ok(None);
    }
    let raw_name = name.name();
    if raw_name.starts_with('#')
        || raw_name.starts_with('@')
        || ctes.contains_key(&raw_name.to_ascii_lowercase())
    {
        return Ok(None);
    }
    let qualifier = alias.map_or(raw_name, |a| a.name.as_str());
    let eq_preds = collect_conjunctive_eq_literals(where_expr, session, qualifier, alias.is_some());
    if eq_preds.is_empty() {
        return Ok(None);
    }
    let meta = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, tbl_name) = resolve_object_with_synonym(&cat, &session.current_db, name);
        match cat.get_table_in_db(&db, &schema, &tbl_name).filter(|table| !table.internal) {
            Some(meta) if forced.is_some() || !cat.storage_ref().list_table_indexes(&meta.storage_key).is_empty() => meta.clone(),
            _ => return Ok(None),
        }
    };

    // Acquire table IS lock if inside an explicit transaction (a espera nunca segura o catálogo)
    if let Some(tid) = session.current_txn {
        crate::lock_wait(engine, session, tid, LockResource::Table(meta.storage_key.clone()), LockMode::IntentShared)?;
    }

    let raw_rows: Vec<Vec<u8>> = {
        let mut cat = engine.catalog.lock().unwrap();
        let Some(current) = cat.get_table_in_db(&meta.database, &meta.schema, &meta.name)
            .filter(|current| current.storage_key == meta.storage_key) else { return Ok(None); };
        check_index_access(current, name, hints)?;
        // RT: com outra transacao ativa na tabela a varredura (committed_scan) cuida da visibilidade; o seek leria nao confirmado.
        // Conferência, busca e leitura ficam sob a mesma trava: toda escrita passa pelo catálogo e registra o undo nele.
        if engine.txn.lock().unwrap().others_changed(session.current_txn, &meta.storage_key) {
            return Ok(None);
        }
        let storage = cat.storage();
        let indexes = storage.list_table_indexes(&meta.storage_key);
        if let Some((index, table, object_id)) = forced {
            if table != meta.storage_key || object_id != meta.object_id || !indexes.iter().any(|item| item.name == index) {
                if let Some(o) = session.query_store_observation.as_mut() { o.failure = 8712; }
                return Ok(None);
            }
        }
        if indexes.is_empty() {
            return Ok(None);
        }
        let mut matched_rids: Option<Vec<RowId>> = None;
        let mut exact: Option<(usize, &str)> = None;
        for idx in &indexes {
            if forced.is_some_and(|(index, _, _)| idx.name != index) { continue; }
            if let [place] = idx.column_indices[..] {
                // Pela posição: o nome guardado no índice é o de quando ele foi criado, e a coluna pode ter sido renomeada.
                let Some(idx_col) = meta.columns.get(place).map(|c| &c.name) else { continue };
                if let Some((_, lit_val)) = eq_preds
                    .iter()
                    .find(|(c, _)| c.eq_ignore_ascii_case(idx_col))
                {
                    // QRY: so usa o seek quando a familia do literal bate com a da coluna; senao a varredura
                    // aplica a conversao implicita (erro 245 para 'abc' em int, string -> date etc.).
                    let col_ty = meta
                        .columns
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(idx_col))
                        .map(|c| c.sql_type(parse_sql_type_str));
                    let family_ok = match (lit_val, &col_ty) {
                        (_, None) => false,
                        (SqlValue::String(_), Some(t)) => matches!(
                            t,
                            SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. }
                        ),
                        (SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_), Some(t)) => matches!(
                            t,
                            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt
                        ),
                        _ => false,
                    };
                    if !family_ok {
                        continue;
                    }
                    let found = match lit_val {
                        // A coluna calculada sem PERSISTED é recalculada na leitura, e o valor pode não ser o gravado na linha.
                        _ if meta.columns[place].computed_expr.is_some() && !meta.columns[place].is_persisted => continue,
                        SqlValue::String(_) if session.collation != Collation::default() => continue,
                        SqlValue::String(_) => storage.index_text_rows(&idx.name, lit_val),
                        _ => storage.index_seek(&idx.name, std::slice::from_ref(lit_val)).map(Some),
                    };
                    if let Ok(Some(rids)) = found {
                        // A coluna que distingue maiúsculas e acentos fica só com o texto procurado, sem contar os espaços no fim.
                        let collation = meta.columns[place].collation.to_ascii_uppercase();
                        if let (SqlValue::String(text), true) = (lit_val, collation.contains("_CS_AS") || collation.contains("_BIN")) {
                            exact = Some((place, text.trim_end_matches(' ')));
                        }
                        matched_rids = Some(rids);
                        if observed {
                            if let Some(observation) = session.query_store_observation.as_mut() {
                                observation.access = crate::query_store::Access::Seek { index: idx.name.clone(), table: meta.storage_key.clone(), object_id: meta.object_id };
                            }
                        }
                        break;
                    }
                }
            }
        }
        let Some(rids) = matched_rids else {
            return Ok(None);
        };
        let mut out = Vec::with_capacity(rids.len());
        for rid in rids {
            let Some(bytes) = storage.get_row(rid)? else { continue };
            let other_text = |(place, text): (usize, &str)| {
                let values: Vec<SqlValue> = serde_json::from_slice(&bytes).unwrap_or_default();
                matches!(values.get(place), Some(SqlValue::String(value)) if value.trim_end_matches(' ') != text)
            };
            if !exact.is_some_and(other_text) {
                out.push(bytes);
            }
        }
        out
    };

    let rel = build_rel_table_from_raw(engine, session, &meta, raw_rows, alias, ctes, outer_row)?;
    Ok(Some(rel))
}

fn collect_conjunctive_eq_literals(expr: &Expr, session: &SessionState, qualifier: &str, aliased: bool) -> Vec<(String, SqlValue)> {
    let mut out = Vec::new();
    match expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => {
            out.extend(collect_conjunctive_eq_literals(left, session, qualifier, aliased));
            out.extend(collect_conjunctive_eq_literals(right, session, qualifier, aliased));
        }
        Expr::Binary {
            left,
            op: BinOp::Eq,
            right,
        } => {
            if let (Some(col), Some(val)) = (extract_seek_column(left, qualifier, aliased), extract_literal_val(right, session)) {
                out.push((col, val));
            } else if let (Some(val), Some(col)) =
                (extract_literal_val(left, session), extract_seek_column(right, qualifier, aliased))
            {
                out.push((col, val));
            }
        }
        _ => {}
    }
    out
}

fn extract_seek_column(e: &Expr, qualifier: &str, aliased: bool) -> Option<String> {
    match e {
        Expr::Identifier(s) => Some(s.clone()),
        Expr::CompoundIdentifier(parts) if parts.len() == 2 || !aliased && parts.len() > 2 => {
            let (name, prefix) = parts.split_last()?;
            prefix.last().filter(|p| p.eq_ignore_ascii_case(qualifier))?;
            Some(name.clone())
        }
        _ => None,
    }
}

fn extract_col_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Identifier(name) => Some(name.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().cloned(),
        _ => None,
    }
}

fn extract_literal_val(e: &Expr, session: &SessionState) -> Option<SqlValue> {
    match e {
        Expr::Literal(lit) if !matches!(lit, Literal::Null) => Some(lit.to_sql_value()),
        Expr::Variable(name) if !name.starts_with("@@") => session.variables.get(&name.to_ascii_lowercase()).filter(|v| !v.is_null()).cloned(),
        Expr::Unary { op: cassql_sql_parser::UnaryOp::Minus, expr } => match expr.as_ref() {
            Expr::Literal(Literal::Int(value)) => value.checked_neg().map(SqlValue::I64),
            _ => None,
        },
        _ => None,
    }
}

pub fn eval_table_with_joins(
    engine: &Engine,
    session: &mut SessionState,
    twj: &TableWithJoins,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    eval_join_sources(engine, session, twj, ctes, outer_row, None)
}

fn eval_join_sources(
    engine: &Engine, session: &mut SessionState, twj: &TableWithJoins, ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>, condition: Option<&Expr>,
) -> CasResult<RelTable> {
    let inner_only = twj.joins.iter().all(|j| matches!(j.join_type, JoinType::Inner | JoinType::Cross));
    let condition = condition.filter(|_| inner_only);
    let mut left = eval_factor_with_reservation(engine, session, &twj.relation, ctes, outer_row, condition)?;
    for join in &twj.joins {
        match join.join_type {
            JoinType::CrossApply | JoinType::OuterApply => {
                left = eval_apply_join(
                    engine,
                    session,
                    left,
                    &join.relation,
                    join.join_type == JoinType::OuterApply,
                    ctes,
                    outer_row,
                )?;
            }
            JoinType::Cross => {
                let right = eval_factor_with_reservation(engine, session, &join.relation, ctes, outer_row, condition)?;
                left = cross_join_tables(engine, session, left, right)?;
            }
            jt => {
                let right = eval_factor_with_reservation(engine, session, &join.relation, ctes, outer_row, condition)?;
                left = eval_join(
                    engine,
                    session,
                    left,
                    right,
                    jt,
                    join.on.as_ref(),
                    ctes,
                    outer_row,
                )?;
            }
        }
    }
    Ok(left)
}

fn eval_apply_join(
    engine: &Engine,
    session: &mut SessionState,
    left: RelTable,
    right_factor: &TableFactor,
    is_outer: bool,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    let mut out_bindings = left.bindings.clone();
    let mut out_typed = left.typed_cols.clone();
    let mut hidden = left.hidden.clone();
    let mut right_meta_set = false;
    let mut right_col_count = 0usize;
    let mut out_rows = Vec::new();

    for lrow in &left.rows {
        let lctx = RowContext {
            columns: left.bindings.clone(),
            values: lrow.clone(),
            outer: outer_row,
        };
        let rrel = eval_table_factor(engine, session, right_factor, ctes, Some(&lctx))?;
        if !right_meta_set {
            right_col_count = rrel.bindings.len();
            hidden.extend(rrel.hidden.iter().map(|i| i + left.bindings.len()));
            out_bindings.extend(rrel.bindings.clone());
            out_typed.extend(rrel.typed_cols.clone().into_iter().map(|mut c| {
                if is_outer {
                    c.nullable = true;
                }
                c
            }));
            right_meta_set = true;
        }
        if rrel.rows.is_empty() {
            if is_outer {
                let mut combined = lrow.clone();
                combined.resize(lrow.len() + right_col_count, SqlValue::Null);
                out_rows.push(combined);
            }
        } else {
            for rrow in rrel.rows {
                let mut combined = lrow.clone();
                combined.extend(rrow);
                out_rows.push(combined);
            }
        }
    }

    if !right_meta_set {
        // Left table was empty; probe right schema with empty row if possible
        let empty = RowContext {
            columns: left.bindings.clone(),
            values: vec![SqlValue::Null; left.bindings.len()],
            outer: outer_row,
        };
        match eval_table_factor(engine, session, right_factor, ctes, Some(&empty)) {
            Ok(rrel) => {
                hidden.extend(rrel.hidden.iter().map(|i| i + left.bindings.len()));
                out_bindings.extend(rrel.bindings);
                out_typed.extend(rrel.typed_cols);
            }
            Err(e) if crate::is_wait_error(&e) => return Err(e),
            Err(_) => {}
        }
    }

    Ok(RelTable {
        bindings: out_bindings,
        typed_cols: out_typed,
        rows: out_rows,
        hidden,
    })
}

fn cross_join_tables(engine: &Engine, session: &SessionState, left: RelTable, right: RelTable) -> CasResult<RelTable> {
    let mut hidden = left.hidden;
    hidden.extend(right.hidden.iter().map(|i| i + left.bindings.len()));
    let mut bindings = left.bindings;
    bindings.extend(right.bindings);
    let mut typed_cols = left.typed_cols;
    typed_cols.extend(right.typed_cols);
    let mut rows = Vec::with_capacity(left.rows.len().saturating_mul(right.rows.len()));
    for lr in &left.rows {
        crate::ensure_not_killed(engine, session)?;
        for rr in &right.rows {
            let mut r = Vec::with_capacity(lr.len() + rr.len());
            r.extend_from_slice(lr);
            r.extend_from_slice(rr);
            rows.push(r);
        }
    }
    Ok(RelTable {
        bindings,
        typed_cols,
        rows,
        hidden,
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_join(
    engine: &Engine,
    session: &mut SessionState,
    left: RelTable,
    right: RelTable,
    join_type: JoinType,
    on: Option<&Expr>,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    let left_len = left.bindings.len();
    let right_len = right.bindings.len();
    let mut bindings = left.bindings.clone();
    bindings.extend(right.bindings.clone());
    let mut typed_cols = left.typed_cols.clone();
    if matches!(join_type, JoinType::Right | JoinType::Full) {
        for c in &mut typed_cols {
            c.nullable = true;
        }
    }
    let mut right_typed = right.typed_cols.clone();
    if matches!(join_type, JoinType::Left | JoinType::Full) {
        for c in &mut right_typed {
            c.nullable = true;
        }
    }
    typed_cols.extend(right_typed);

    let mut parts = Vec::new();
    on.into_iter().for_each(|on| and_parts(on, &mut parts));
    let seen = Default::default();
    let keys = join_keys(engine, session, &parts, &left, &right, ctes, outer_row, &seen)?;
    let mut rows = Vec::new();
    let mut right_matched = vec![false; right.rows.len()];
    let mut pair = RowContext { columns: bindings, values: Vec::with_capacity(left_len + right_len), outer: outer_row };

    for (li, lr) in left.rows.iter().enumerate() {
        crate::check_pairs(engine, session, &seen)?;
        let found = keys.as_ref().map(|(left_keys, map)| {
            left_keys[li].as_ref().and_then(|key| map.get(key)).map_or(&[][..], Vec::as_slice)
        });
        pair.values.clear();
        pair.values.extend_from_slice(lr);
        let mut l_matched = false;
        for i in 0..found.map_or(right.rows.len(), <[usize]>::len) {
            crate::check_pairs(engine, session, &seen)?;
            let ri = found.map_or(i, |found| found[i]);
            pair.values.truncate(left_len);
            pair.values.extend_from_slice(&right.rows[ri]);
            if pair_matches(engine, session, &parts, &pair, ctes)? {
                l_matched = true;
                right_matched[ri] = true;
                rows.push(pair.values.clone());
            }
        }
        if !l_matched && matches!(join_type, JoinType::Left | JoinType::Full) {
            let mut combined = Vec::with_capacity(left_len + right_len);
            combined.extend_from_slice(lr);
            combined.resize(left_len + right_len, SqlValue::Null);
            rows.push(combined);
        }
    }

    if matches!(join_type, JoinType::Right | JoinType::Full) {
        for (ri, rr) in right.rows.iter().enumerate() {
            if !right_matched[ri] {
                let mut combined = vec![SqlValue::Null; left_len];
                combined.extend_from_slice(rr);
                rows.push(combined);
            }
        }
    }

    Ok(RelTable {
        bindings: pair.columns,
        typed_cols,
        rows,
        hidden: left.hidden.into_iter().chain(right.hidden.into_iter().map(|i| i + left_len)).collect(),
    })
}

/// Todas as partes do ON valem para o par. O erro de conversão só conta se nenhuma outra parte descartar o par: a ordem em que elas
/// foram escritas não muda o resultado.
fn pair_matches(engine: &Engine, session: &mut SessionState, parts: &[&Expr], pair: &RowContext<'_>, ctes: &CteMap) -> CasResult<bool> {
    let mut failed = None;
    for part in parts {
        match eval_bool(engine, session, part, pair, ctes, None) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error @ CasError::Sql { number: 241 | 245 | 8114 | 8169, .. }) => {
                failed.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    failed.map_or(Ok(true), Err)
}

/// Chave de cada linha da esquerda (`None` se for NULL) e posições das linhas da direita por chave, pela primeira igualdade do ON em
/// que todos os valores dos dois lados têm o mesmo tipo; sem nenhuma, pela primeira em que cada lado tem um tipo só, com os valores na
/// forma em que o `=` os compara. Se algum não converte, ou se a expressão dá erro, vale a comparação par a par: o erro só conta se
/// algum par chegar a ele. O da espera por trava, o KILL e o cancelamento encerram o comando.
#[allow(clippy::too_many_arguments)]
fn join_keys(
    engine: &Engine,
    session: &mut SessionState,
    parts: &[&Expr],
    left: &RelTable,
    right: &RelTable,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
    seen: &std::cell::Cell<usize>,
) -> CasResult<Option<JoinKeys>> {
    let collation = session.collation;
    for convert in [false, true] {
        for part in parts {
            let Some((left_key, right_key)) = extract_equi_join_keys(part, &left.bindings, &right.bindings) else {
                continue;
            };
            let context = |rel: &RelTable| RowContext { columns: rel.bindings.clone(), values: Vec::new(), outer: outer_row };
            let left_udt = crate::eval::udt_expr_type(engine, session, &context(left), &left_key)?;
            let right_udt = crate::eval::udt_expr_type(engine, session, &context(right), &right_key)?;
            if let Some(ty) = left_udt.as_ref().or(right_udt.as_ref()) {
                if !ty.byte_ordered { return Err(crate::eval::udt_comparison_error(ty, BinOp::Eq)); }
                if left_udt.is_some() && right_udt.is_some() && left_udt != right_udt { return Err(crate::eval::udt_mismatch()); }
                // Uma chave física só representa o comparador SQL se os dois lados forem do mesmo UDT.
                if left_udt != right_udt { continue; }
            }
            let mut values = |rel: &RelTable, key: &Expr| -> CasResult<Option<Vec<SqlValue>>> {
                let mut row = RowContext { columns: rel.bindings.clone(), values: Vec::new(), outer: outer_row };
                let mut out = Vec::with_capacity(rel.rows.len());
                for values in &rel.rows {
                    crate::check_pairs(engine, session, seen)?;
                    row.values.clone_from(values);
                    match eval_expr(engine, session, key, &row, ctes, None) {
                        Ok(value) => out.push(value),
                        Err(e) if crate::is_wait_error(&e) => return Err(e),
                        Err(_) => return Ok(None),
                    }
                }
                Ok(Some(out))
            };
            let Some(right_values) = values(right, &right_key)? else { continue };
            let Some(left_values) = values(left, &left_key)? else { continue };
            let sample = |values: &[SqlValue]| values.iter().find(|v| convert && !v.is_null()).cloned();
            let (left_sample, right_sample) = (sample(&left_values), sample(&right_values));
            let mut kind = None;
            let Some(right_keys) = side_keys(right_values, left_sample.as_ref(), &mut kind, collation) else { continue };
            if convert {
                kind = None;
            }
            let Some(left_keys) = side_keys(left_values, right_sample.as_ref(), &mut kind, collation) else { continue };
            let mut map = RowsByKey::with_capacity(right_keys.len());
            for (i, key) in right_keys.into_iter().enumerate() {
                if let Some(key) = key {
                    map.entry(key).or_default().push(i);
                }
            }
            return Ok(Some((left_keys, map)));
        }
    }
    Ok(None)
}

/// Chaves de um lado do JOIN, se todos os valores têm o tipo `kind`; com `other`, um valor do outro lado, na forma em que o `=` compara.
fn side_keys(values: Vec<SqlValue>, other: Option<&SqlValue>, kind: &mut Option<u8>, collation: Collation) -> Option<Vec<Option<Vec<u8>>>> {
    values.into_iter().map(|value| {
        if value.is_null() {
            return Some(None);
        }
        let converted = match other {
            Some(other) => Some(comparable(&value, other).ok()??),
            None => None,
        };
        let key = pair_key(value, collation);
        if key[0] == 0x0C || *kind.get_or_insert(key[0]) != key[0] {
            return None;
        }
        Some(Some(converted.map_or(key, |value| pair_key(value, collation))))
    }).collect()
}

fn extract_equi_join_keys(
    on_expr: &Expr,
    left_bindings: &[ColumnBinding],
    right_bindings: &[ColumnBinding],
) -> Option<(Expr, Expr)> {
    match on_expr {
        Expr::Binary {
            left,
            op: BinOp::And,
            right,
        } => extract_equi_join_keys(left, left_bindings, right_bindings)
            .or_else(|| extract_equi_join_keys(right, left_bindings, right_bindings)),
        Expr::Binary {
            left,
            op: BinOp::Eq,
            right,
        } => {
            if expr_side_only(left, left_bindings, right_bindings)
                && expr_side_only(right, right_bindings, left_bindings)
            {
                Some((left.as_ref().clone(), right.as_ref().clone()))
            } else if expr_side_only(right, left_bindings, right_bindings)
                && expr_side_only(left, right_bindings, left_bindings)
            {
                Some((right.as_ref().clone(), left.as_ref().clone()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn and_parts<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::Binary { left, op: BinOp::And, right } => {
            and_parts(left, out);
            and_parts(right, out);
        }
        e => out.push(e),
    }
}

/// Chave de um lado da igualdade: igual sempre que o `=` é, com a mesma dobra de letras (`fold_char`). Em `datetimeoffset`, ele compara o
/// instante, e não o fuso.
fn pair_key(value: SqlValue, collation: Collation) -> Vec<u8> {
    let value = match value {
        SqlValue::String(s) if !collation.is_case_sensitive() => {
            let accents = collation != Collation::SqlLatin1GeneralCp1CiAi;
            SqlValue::String(s.chars().map(|c| match fold_char(c) {
                (_, accent) if accents && accent != 0 => char::from_u32(accent).unwrap_or(c),
                (base, _) => base,
            }).collect())
        }
        SqlValue::DateTimeOffset(instant, _) => SqlValue::DateTimeOffset(instant, 0),
        value => value,
    };
    sql_value_group_key(&[value], collation)
}

/// Posições das linhas por chave.
type RowsByKey = HashMap<Vec<u8>, Vec<usize>>;
/// Chave de cada linha da esquerda e linhas da direita por chave.
type JoinKeys = (Vec<Option<Vec<u8>>>, RowsByKey);

/// FROM de um UPDATE ou DELETE cujo alvo não está nele: produto cartesiano com a tabela alvo, sem guardar os pares. Cada linha do
/// alvo vale uma vez, com a primeira linha do FROM que satisfaz o WHERE (qual delas, o SQL Server também não garante).
/// ponytail: sem igualdade entre o alvo e o FROM, o tempo cresce com o produto das duas tabelas.
pub(crate) struct OutsidePairs {
    rel: RelTable,
    /// Partes do WHERE que só citam o alvo, e as que citam os dois; as só do FROM já filtraram `rel`.
    own: Vec<Expr>,
    both: Vec<Expr>,
    /// Chave do alvo, tipo e linhas de `rel` por chave.
    key: Option<(Expr, u8, RowsByKey)>,
    seen: std::cell::Cell<usize>,
}

impl OutsidePairs {
    pub(crate) fn bindings(&self) -> &[ColumnBinding] { &self.rel.bindings }

    pub(crate) fn new(
        engine: &Engine,
        session: &mut SessionState,
        from: &[TableWithJoins],
        where_clause: Option<&Expr>,
        ctes: &CteMap,
        target: &[ColumnBinding],
    ) -> CasResult<Self> {
        let mut rel = eval_from_and_where(engine, session, from, None, ctes, None)?;
        let mut parts = Vec::new();
        where_clause.into_iter().for_each(|w| and_parts(w, &mut parts));
        let (mut own, mut both, mut only_from) = (Vec::new(), Vec::new(), Vec::new());
        for part in parts {
            let mut sides = (false, false, false);
            expr_column_sides(part, target, &rel.bindings, &mut sides);
            match sides {
                (_, false, false) => own.push(part.clone()),
                (false, true, false) => only_from.push(part),
                _ => both.push(part.clone()),
            }
        }
        let row = |rel: &RelTable, values: Vec<SqlValue>| RowContext { columns: rel.bindings.clone(), values, outer: None };
        if !only_from.is_empty() {
            let mut kept = Vec::new();
            'rows: for values in std::mem::take(&mut rel.rows) {
                let rctx = row(&rel, values);
                for part in &only_from {
                    if !eval_bool(engine, session, part, &rctx, ctes, None)? {
                        continue 'rows;
                    }
                }
                kept.push(rctx.values);
            }
            rel.rows = kept;
        }
        let mut key = None;
        if let Some((left, right)) = both.iter().find_map(|part| extract_equi_join_keys(part, target, &rel.bindings)) {
            let left_ctx = RowContext { columns: target.to_vec(), values: Vec::new(), outer: None };
            let lty = crate::eval::udt_expr_type(engine, session, &left_ctx, &left)?;
            let rty = crate::eval::udt_expr_type(engine, session, &row(&rel, Vec::new()), &right)?;
            if let Some(ty) = lty.as_ref().or(rty.as_ref()) {
                if !ty.byte_ordered { return Err(crate::eval::udt_comparison_error(ty, BinOp::Eq)); }
                if lty.is_some() && rty.is_some() && lty != rty { return Err(crate::eval::udt_mismatch()); }
                if lty != rty { return Ok(Self { rel, own, both, key, seen: Default::default() }); }
            }
            let mut map = RowsByKey::new();
            for (i, values) in rel.rows.iter().enumerate() {
                let value = eval_expr(engine, session, &right, &row(&rel, values.clone()), ctes, None)?;
                if !value.is_null() {
                    map.entry(pair_key(value, session.collation)).or_default().push(i);
                }
            }
            // O primeiro byte da chave é o tipo: com tipos diferentes, valores iguais têm chaves diferentes, e vale a comparação
            // par a par; em `vector`, também.
            let kinds: HashSet<u8> = map.keys().map(|k| k[0]).collect();
            key = kinds.iter().next().filter(|kind| kinds.len() == 1 && **kind != 0x0C).map(|kind| (left, *kind, map));
        }
        Ok(Self { rel, own, both, key, seen: Default::default() })
    }

    /// Contexto do alvo com a primeira linha do FROM que o casa.
    pub(crate) fn first(
        &self,
        engine: &Engine,
        session: &mut SessionState,
        mut row: RowContext<'static>,
        ctes: &CteMap,
    ) -> CasResult<Option<RowContext<'static>>> {
        crate::check_pairs(engine, session, &self.seen)?;
        if self.rel.rows.is_empty() {
            return Ok(None);
        }
        for part in &self.own {
            if !eval_bool(engine, session, part, &row, ctes, None)? {
                return Ok(None);
            }
        }
        let mut found: Option<&[usize]> = None;
        if let Some((left, kind, map)) = &self.key {
            let value = eval_expr(engine, session, left, &row, ctes, None)?;
            if value.is_null() {
                return Ok(None);
            }
            let key = pair_key(value, session.collation);
            if key[0] == *kind {
                found = Some(map.get(&key).map_or(&[], Vec::as_slice));
            }
        }
        let width = row.values.len();
        row.columns.extend(self.rel.bindings.iter().cloned());
        'pairs: for i in 0..found.map_or(self.rel.rows.len(), <[usize]>::len) {
            crate::check_pairs(engine, session, &self.seen)?;
            row.values.truncate(width);
            row.values.extend_from_slice(&self.rel.rows[found.map_or(i, |found| found[i])]);
            for part in &self.both {
                if !eval_bool(engine, session, part, &row, ctes, None)? {
                    continue 'pairs;
                }
            }
            return Ok(Some(row));
        }
        Ok(None)
    }
}

/// QRY: classifica as colunas referenciadas por `e` (so expressoes sem subquery): (usa_minhas, usa_outras, desconhecido).
fn expr_column_sides(e: &Expr, mine: &[ColumnBinding], other: &[ColumnBinding], acc: &mut (bool, bool, bool)) {
    let sub = |x: &Expr, acc: &mut (bool, bool, bool)| expr_column_sides(x, mine, other, acc);
    match e {
        Expr::Literal(_) | Expr::Variable(_) => {}
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            let m = expr_belongs_exclusively(e, mine, other);
            let o = expr_belongs_exclusively(e, other, mine);
            if m {
                acc.0 = true;
            } else if o {
                acc.1 = true;
            } else {
                acc.2 = true;
            }
        }
        // COLLATE muda a igualdade: o hash (chave pela collation da sessao) nao serve, usa laco aninhado.
        Expr::Collate { .. } => acc.2 = true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => sub(expr, acc),
        Expr::Convert { expr, style, .. } => {
            sub(expr, acc);
            if let Some(s) = style {
                sub(s, acc);
            }
        }
        Expr::Binary { left, right, .. } => {
            sub(left, acc);
            sub(right, acc);
        }
        Expr::Function { args, over: None, distinct: false, .. } => {
            for a in args {
                match a {
                    FunctionArg::Expr(x) => sub(x, acc),
                    FunctionArg::Star => acc.2 = true,
                }
            }
        }
        _ => acc.2 = true,
    }
}

/// QRY: expressao de uma so lado do join (ex.: `b.i + 1`, `UPPER(b.nome)`), usavel como chave de hash.
fn expr_side_only(e: &Expr, mine: &[ColumnBinding], other: &[ColumnBinding]) -> bool {
    let mut acc = (false, false, false);
    expr_column_sides(e, mine, other, &mut acc);
    acc.0 && !acc.1 && !acc.2
}

fn expr_belongs_exclusively(
    e: &Expr,
    mine: &[ColumnBinding],
    other: &[ColumnBinding],
) -> bool {
    match e {
        Expr::Identifier(name) => {
            let in_mine = mine.iter().any(|b| b.column_name.eq_ignore_ascii_case(name));
            let in_other = other.iter().any(|b| b.column_name.eq_ignore_ascii_case(name));
            in_mine && !in_other
        }
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let col = &parts[parts.len() - 1];
            let tbl = &parts[parts.len() - 2];
            let matches_side = |side: &[ColumnBinding]| {
                side.iter().any(|b| {
                    b.column_name.eq_ignore_ascii_case(col)
                        && b.table_alias
                            .as_deref()
                            .map(|a| a.eq_ignore_ascii_case(tbl))
                            .unwrap_or(false)
                })
            };
            matches_side(mine) && !matches_side(other)
        }
        _ => false,
    }
}

fn eval_table_factor(
    engine: &Engine,
    session: &mut SessionState,
    tf: &TableFactor,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    eval_factor_with_reservation(engine, session, tf, ctes, outer_row, None)
}

fn eval_factor_with_reservation(
    engine: &Engine, session: &mut SessionState, tf: &TableFactor, ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>, condition: Option<&Expr>,
) -> CasResult<RelTable> {
    match tf {
        TableFactor::NestedJoin(twj) => eval_table_with_joins(engine, session, twj, ctes, outer_row),
        TableFactor::Derived { subquery, alias } => {
            let rs = execute_query_with_outer(engine, session, subquery, ctes, outer_row)?;
            for (i, c) in rs.columns.iter().enumerate() {
                if !c.name.is_empty()
                    && rs.columns[..i].iter().any(|p| p.name.eq_ignore_ascii_case(&c.name))
                    && alias.as_ref().is_none_or(|a| a.columns.is_empty())
                {
                    return Err(CasError::Sql {
                        number: 8156,
                        message: format!(
                            "The column '{}' was specified multiple times for '{}'.",
                            c.name,
                            alias.as_ref().map(|a| a.name.as_str()).unwrap_or("")
                        ),
                    });
                }
            }
            let mut rel = RelTable::from_result_set(rs, alias.as_ref().map(|a| a.name.clone()));
            if let Some(a) = alias {
                rel.apply_alias(a);
            }
            Ok(rel)
        }
        TableFactor::TableFunction { name, args, alias } => {
            eval_table_function(engine, session, name, args, alias.as_ref(), ctes, outer_row)
        }
        TableFactor::Table { name, alias, hints } => {
            let reservation = Reservation::new(session, hints)?.map(|request| (request, condition, None, true));
            eval_named_table(engine, session, (name, alias.as_ref(), hints), ctes, outer_row, reservation, &mut false)
        }
    }
}

fn eval_table_function(
    engine: &Engine,
    session: &mut SessionState,
    name: &ObjectName,
    args: &[Expr],
    alias: Option<&TableAlias>,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    let rctx = match outer_row {
        Some(o) => RowContext::with_outer(o),
        None => RowContext::empty(),
    };
    let mut eval_args = Vec::with_capacity(args.len());
    for a in args {
        eval_args.push(eval_expr(engine, session, a, &rctx, ctes, None)?);
    }

    let upper = name.name().to_ascii_uppercase();
    let table_alias = alias
        .map(|a| a.name.clone())
        .unwrap_or_else(|| name.name().to_string());

    // SEC: sys.fn_my_permissions(securable, class)
    if upper == "FN_MY_PERMISSIONS" {
        let mut rel = crate::sec::fn_my_permissions(engine, session, &eval_args, &table_alias)?;
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    // TYP: GENERATE_SERIES(start, stop [, step]) -> coluna `value`
    if name.parts.len() == 1 && upper == "GENERATE_SERIES" {
        let items = cassql_funcs::string_funcs::generate_series(&eval_args)?;
        let big = items.first().is_some_and(|v| matches!(v, SqlValue::I64(_)));
        let mut rel = RelTable {
            hidden: Vec::new(),
            bindings: vec![ColumnBinding {
                table_alias: Some(table_alias),
                column_name: "value".into(),
                unicode: UnicodeText::None, exact: None, clr_type: None,
            }],
            typed_cols: vec![TypedColumn {
                name: "value".into(),
                sql_type: if big { SqlType::BigInt } else { SqlType::Int },
                nullable: false,
            }],
            rows: items.into_iter().map(|v| vec![v]).collect(),
        };
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    if name.parts.len() == 1 && upper == "STRING_SPLIT" {
        if eval_args.len() < 2 {
            return Err(CasError::Sql {
                number: 174,
                message: "STRING_SPLIT requires 2 arguments.".into(),
            });
        }
        let items = string_split(&eval_args[0], &eval_args[1])?;
        // TYP: 3rd argument enable_ordinal = 1 adds the `ordinal` column
        let with_ord = eval_args.get(2).is_some_and(|v| v.to_i64().unwrap_or(0) == 1);
        let mut bindings = vec![ColumnBinding {
            table_alias: Some(table_alias.clone()),
            column_name: "value".into(),
            unicode: UnicodeText::None, exact: None, clr_type: None,
        }];
        let mut typed_cols = vec![TypedColumn {
            name: "value".into(),
            sql_type: SqlType::NVarChar { max: None },
            nullable: false,
        }];
        if with_ord {
            bindings.push(ColumnBinding { table_alias: Some(table_alias), column_name: "ordinal".into(), unicode: UnicodeText::None, exact: None, clr_type: None, });
            typed_cols.push(TypedColumn { name: "ordinal".into(), sql_type: SqlType::BigInt, nullable: false });
        }
        let mut rel = RelTable {
            hidden: Vec::new(),
            bindings,
            typed_cols,
            rows: items
                .into_iter()
                .enumerate()
                .map(|(i, v)| if with_ord { vec![v, SqlValue::I64(i as i64 + 1)] } else { vec![v] })
                .collect(),
        };
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    // C2: REGEXP_MATCHES / REGEXP_SPLIT_TO_TABLE (SQL Server 2025). Abaixo do nível 170 caem no 208 do fim.
    if name.parts.len() == 1
        && matches!(upper.as_str(), "REGEXP_MATCHES" | "REGEXP_SPLIT_TO_TABLE")
        && engine.catalog.lock().unwrap().get_database(&session.current_db).is_none_or(|d| {
            d.compatibility_level >= cassql_core::version::DEFAULT_COMPATIBILITY_LEVEL
        })
    {
        let (rows, cols): (_, &[(&str, SqlType)]) = if upper == "REGEXP_MATCHES" {
            (
                cassql_funcs::regexp_matches(&eval_args, session.session_id)?,
                &[
                    ("match_id", SqlType::BigInt),
                    ("start_position", SqlType::Int),
                    ("end_position", SqlType::Int),
                    ("match_value", SqlType::NVarChar { max: None }),
                    ("substring_matches", SqlType::Json),
                ],
            )
        } else {
            (
                cassql_funcs::regexp_split_to_table(&eval_args, session.session_id)?,
                &[("value", SqlType::NVarChar { max: None }), ("ordinal", SqlType::BigInt)],
            )
        };
        let mut rel = RelTable {
            hidden: Vec::new(),
            bindings: cols
                .iter()
                .map(|(n, _)| ColumnBinding { table_alias: Some(table_alias.clone()), column_name: (*n).into(), unicode: UnicodeText::None, exact: None, clr_type: None, })
                .collect(),
            typed_cols: cols
                .iter()
                .map(|(n, t)| TypedColumn { name: (*n).into(), sql_type: t.clone(), nullable: false })
                .collect(),
            rows,
        };
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    if name.parts.len() == 1 && upper == "OPENJSON" {
        let Some(doc) = eval_args.first() else {
            return Err(CasError::Sql {
                number: 174,
                message: "OPENJSON requires at least 1 argument.".into(),
            });
        };
        let path_opt = eval_args.get(1).and_then(|v| {
            if v.is_null() {
                None
            } else {
                Some(v.to_string_repr())
            }
        });
        let rows_oj = openjson(doc, path_opt.as_deref())?;
        let mut rel = RelTable {
            hidden: Vec::new(),
            bindings: vec![
                ColumnBinding {
                    table_alias: Some(table_alias.clone()),
                    column_name: "key".into(),
                    unicode: UnicodeText::Bounded, exact: None, clr_type: None,
                },
                ColumnBinding {
                    table_alias: Some(table_alias.clone()),
                    column_name: "value".into(),
                    unicode: UnicodeText::Max, exact: None, clr_type: None,
                },
                ColumnBinding {
                    table_alias: Some(table_alias),
                    column_name: "type".into(),
                    unicode: UnicodeText::None, exact: None, clr_type: None,
                },
            ],
            typed_cols: vec![
                TypedColumn {
                    name: "key".into(),
                    sql_type: SqlType::NVarChar { max: Some(4000) },
                    nullable: false,
                },
                TypedColumn {
                    name: "value".into(),
                    sql_type: SqlType::NVarChar { max: None },
                    nullable: true,
                },
                TypedColumn {
                    name: "type".into(),
                    sql_type: SqlType::TinyInt,
                    nullable: false,
                },
            ],
            rows: rows_oj
                .into_iter()
                .map(|r| vec![r.key, r.value, SqlValue::I8(r.json_type as i8)])
                .collect(),
        };
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    // CAT: fn_listextendedproperty(name, l0type, l0name, l1type, l1name, l2type, l2name)
    if upper == "FN_LISTEXTENDEDPROPERTY" && name.schema().is_none_or(|s| s.eq_ignore_ascii_case("sys")) {
        let arg = |i: usize| -> Option<String> {
            eval_args.get(i).filter(|v| !v.is_null()).map(|v| v.to_string_repr()).filter(|s| !s.eq_ignore_ascii_case("default"))
        };
        let rows = {
            let cat = engine.catalog.lock().unwrap();
            let target = cat.resolve_extended_property_target(
                &session.current_db,
                [(arg(1).as_deref(), arg(2).as_deref()), (arg(3).as_deref(), arg(4).as_deref()), (arg(5).as_deref(), arg(6).as_deref())],
            );
            let mut rows: Vec<Vec<SqlValue>> = Vec::new();
            if let Ok((class, major, minor)) = target {
                let pat = arg(0);
                for p in cat.list_extended_properties(&session.current_db) {
                    if p.class == class && p.major_id == major && p.minor_id == minor
                        && pat.as_ref().is_none_or(|n| n.eq_ignore_ascii_case(&p.name))
                    {
                        let objtype = if minor > 0 { "COLUMN" } else { "" };
                        let objname = arg(6).or_else(|| arg(4)).unwrap_or_default();
                        rows.push(vec![
                            SqlValue::String(objtype.into()),
                            SqlValue::String(objname),
                            SqlValue::String(p.name),
                            SqlValue::String(p.value),
                        ]);
                    }
                }
            }
            rows
        };
        let cols = ["objtype", "objname", "name", "value"]
            .iter()
            .map(|n| TypedColumn { name: (*n).into(), sql_type: SqlType::NVarChar { max: Some(4000) }, nullable: true })
            .collect();
        let mut rel = RelTable::from_result_set(ResultSet { columns: cols, rows }, Some(table_alias));
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    // System table-valued functions (`sys.fn_helpcollations()`, `sys.dm_exec_sql_text(..)`, ...)
    if name.schema().is_none_or(|s| s.eq_ignore_ascii_case("sys")) {
        if let Some((cols, mut rows)) = cassql_catalog::query_system_tvf(name.name()) {
            let builtin_permissions = upper == "FN_BUILTIN_PERMISSIONS";
            if builtin_permissions {
                let [class] = eval_args.as_slice() else {
                    let (number, message) = if eval_args.is_empty() {
                        (313, "An insufficient number of arguments were supplied for the procedure or function sys.fn_builtin_permissions.")
                    } else {
                        (8144, "Procedure or function sys.fn_builtin_permissions has too many arguments specified.")
                    };
                    return Err(CasError::Sql { number, message: message.into() });
                };
                if !class.is_null() {
                    let class = class.to_string_repr();
                    let class = class.trim_end_matches(' ');
                    if !class.is_empty() {
                        rows.retain(|row| matches!(&row[0], SqlValue::String(value) if value.eq_ignore_ascii_case(class)));
                    }
                }
            }
            let typed_cols = cols
                .iter()
                .enumerate()
                .map(|(i, c)| TypedColumn {
                    name: c.clone(),
                    sql_type: if builtin_permissions {
                        if c == "type" { SqlType::VarChar { max: Some(4) } } else { SqlType::NVarChar { max: Some(60) } }
                    } else {
                        infer_column_type_from_rows(&rows, i, SqlType::NVarChar { max: Some(4000) })
                    },
                    nullable: !builtin_permissions || i >= 3,
                })
                .collect();
            let mut rel = RelTable::from_result_set(ResultSet { columns: typed_cols, rows }, Some(table_alias));
            if let Some(a) = alias {
                rel.apply_alias(a);
            }
            return Ok(rel);
        }
    }

    // Check catalog for user table-valued function (InlineTable / MultiStatementTable)
    let db = name.database().unwrap_or(&session.current_db).to_string();
    let schema = name.schema().unwrap_or("dbo").to_string();
    let udf_opt = {
        let cat = engine.catalog.lock().unwrap();
        cat.get_function_in_db(&db, &schema, name.name()).cloned()
    };
    if let Some(udf) = udf_opt {
        if udf.external.is_some() {
            crate::clr::local_only()?;
            crate::sec::authorize_clr_call(engine, session, (&udf.database, &udf.schema, &udf.name), cassql_auth::Permission::Select)?;
        }
        crate::clr::check_argument_types(engine, session, &rctx, args.iter().map(Some), &udf.database, &udf.params)?;
        let rs = procedural::with_table_args(engine, session, &udf, |i| args.get(i), &eval_args, |session| {
            crate::sec::in_module(engine, session, &udf.database, &udf.definition_sql, |s| {
                procedural::exec_table_udf(engine, s, &udf, &eval_args)
            })
        })?;
        let mut rel = RelTable::from_result_set(rs, Some(table_alias));
        if let Some(a) = alias {
            rel.apply_alias(a);
        }
        return Ok(rel);
    }

    Err(CasError::Sql {
        number: 208,
        message: format!("Invalid object name '{}'.", name.full_name()),
    })
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn eval_named_table(
    engine: &Engine,
    session: &mut SessionState,
    (name, alias, hints): (&ObjectName, Option<&TableAlias>, &[String]),
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
    reservation: Option<(Reservation, Option<&Expr>, Option<QueueRead<'_>>, bool)>,
    filtered: &mut bool,
) -> CasResult<RelTable> {
    let raw_name = name.name();
    let default_alias = alias
        .map(|a| a.name.clone())
        .unwrap_or_else(|| raw_name.to_string());
    if cassql_core::det::is_local_query() {
        if let Some(db) = name.database() { crate::sec::check_foreign_db(engine, session, db)?; }
    }

    // 1. CTE lookup (unqualified)
    if name.parts.len() == 1 {
        if let Some(cte_rs) = ctes.get(&raw_name.to_ascii_lowercase()) {
            let mut rel = RelTable::from_result_set(cte_rs.clone(), Some(default_alias));
            if let Some(a) = alias {
                rel.apply_alias(a);
            }
            return Ok(rel);
        }
    }

    // 2. Temp tables (#temp), table variables (@t), and trigger virtual tables (inserted / deleted)
    if name.parts.len() == 1 {
        let lower = raw_name.to_ascii_lowercase();
        if let Some((meta, rows)) = session.temp_tables.get(&lower).cloned() {
            if meta.columns.iter().any(|col| col.clr_type.is_some()) { crate::clr::udt_local_only()?; }
            let mut rel = build_rel_table_from_values(&meta, rows, Some(default_alias));
            if let Some(a) = alias {
                rel.apply_alias(a);
            }
            return Ok(rel);
        }
    }

    // AGT: msdb.dbo.sysjobs / sysjobsteps / sysschedules / sysjobhistory / sysoperators / sysalerts ... (typed, even when empty)
    if name.schema().is_none_or(|s| s.eq_ignore_ascii_case("dbo"))
        && name.database().unwrap_or(&session.current_db).eq_ignore_ascii_case("msdb")
        && cassql_agent::AgentManager::is_msdb_table(raw_name)
    {
        crate::sec::check_agent(engine, session, "SELECT", raw_name)?;
        let t = engine.agent.lock().unwrap().msdb_table(raw_name);
        if let Some(t) = t {
            let mut rel = RelTable::from_result_set(
                crate::procedural::agt_table_to_result_set(t),
                Some(default_alias),
            );
            if let Some(a) = alias {
                rel.apply_alias(a);
            }
            return Ok(rel);
        }
    }

    // BAK: msdb.dbo.backupset / backupmediafamily / backupmediaset / backupfile / backupfilegroup / restorehistory /
    // restorefile / logmarkhistory and sys.backup_devices, fed by cassql-backup's history (typed, even when empty).
    {
        // `msdb..backupset` (empty schema, what SMO's Database.LastBackupDate sends) means `dbo`
        let is_msdb = name.schema().is_none_or(|s| s.is_empty() || s.eq_ignore_ascii_case("dbo"))
            && name.database().unwrap_or(&session.current_db).eq_ignore_ascii_case("msdb");
        let is_dev = name.schema().is_some_and(|s| s.eq_ignore_ascii_case("sys"))
            && raw_name.eq_ignore_ascii_case("backup_devices");
        if is_msdb || is_dev {
            if let Some((cols, rows)) = cassql_backup::msdb_view(&engine.data_dir, raw_name) {
                let columns = cols
                    .into_iter()
                    .map(|(n, t)| TypedColumn { name: n, sql_type: t, nullable: true })
                    .collect();
                let mut rel = RelTable::from_result_set(ResultSet { columns, rows }, Some(default_alias));
                if let Some(a) = alias {
                    rel.apply_alias(a);
                }
                return Ok(rel);
            }
        }
    }

    // 3. Live DMVs and Security system views (`sys.dm_*`, `sys.server_principals`, `sys.database_principals`)
    // Legacy compatibility views (`master.dbo.sysprocesses`, bare `sysobjects` / `syscolumns` / `sysindexes`)
    // are resolved to their `sys.*` equivalents unless a user object with that name exists.
    let legacy_schema = {
        let lname = raw_name.to_ascii_lowercase();
        let is_legacy = matches!(
            lname.as_str(),
            "sysprocesses" | "sysobjects" | "syscolumns" | "sysindexes" | "sysdatabases" | "sysusers" | "syslogins" | "sysfiles"
                | "sysforeignkeys" | "sysconstraints" | "sysreferences" | "sysdepends" | "sysindexkeys" | "sysmembers"
                | "spt_values" | "syscomments" | "sysfilegroups" | "systypes" | "sysfulltextcatalogs" // CAT
        );
        if is_legacy && name.schema().is_none_or(|s| s.eq_ignore_ascii_case("dbo")) {
            let user_has = {
                let cat = engine.catalog.lock().unwrap();
                let db_u = name.database().unwrap_or(&session.current_db);
                cat.get_table_in_db(db_u, "dbo", raw_name).is_some()
            };
            if user_has { None } else { Some("sys") }
        } else {
            None
        }
    };
    if let Some(schema) = legacy_schema.or_else(|| name.schema()) {
        // o catálogo de outro banco exige acesso a ele (916)
        if let Some(db) = name.database().filter(|_| schema.eq_ignore_ascii_case("sys") || schema.eq_ignore_ascii_case("INFORMATION_SCHEMA")) {
            crate::sec::check_foreign_db(engine, session, db)?;
        }
        if schema.eq_ignore_ascii_case("sys") {
            let db_ctx = name.database().unwrap_or(&session.current_db);
            let view = raw_name.to_ascii_lowercase();
            if let Some(hadr_columns) = cassql_catalog::system_views::hadr_columns(&view) {
                let rows = if let Some(source) = engine.ha_status_source() {
                    let allowed = crate::sec::sees_all_sessions(engine, session);
                    if !allowed && view.starts_with("dm_hadr_") {
                        return Err(CasError::Sql { number: 300, message: "VIEW SERVER STATE permission was denied on object 'server', database 'master'.".into() });
                    }
                    if allowed {
                        crate::eval::ha_sample(source).map_or_else(Vec::new, |status| {
                            let cat = engine.catalog.lock().unwrap();
                            cassql_catalog::system_views::hadr_rows(&cat, &view, &status)
                        })
                    } else { Vec::new() }
                } else { Vec::new() };
                let columns = hadr_columns.iter().map(|(name, sql_type)| TypedColumn {
                    name: (*name).into(), sql_type: sql_type.clone(), nullable: true,
                }).collect();
                let mut rel = RelTable::from_result_set(ResultSet { columns, rows }, Some(default_alias));
                if let Some(a) = alias { rel.apply_alias(a); }
                return Ok(rel);
            }
            if raw_name.eq_ignore_ascii_case("dm_exec_query_stats") && !crate::sec::sees_all_sessions(engine, session) {
                return Err(CasError::Sql { number: 300, message: "VIEW SERVER STATE permission was denied on object 'server', database 'master'.".into() });
            }
            let own = match crate::ledger::system_view(engine, session, db_ctx, raw_name)? {
                None => crate::query_store::system_view(engine, session, db_ctx, raw_name)?,
                found => found,
            };
            if let Some(rs) = own {
                let mut rel = RelTable::from_result_set(rs, Some(default_alias));
                if let Some(a) = alias { rel.apply_alias(a); }
                return Ok(rel);
            }
            let clr = crate::clr::view(engine, session, db_ctx, &view)?;
            if let Some(mut rs) = clr.or_else(|| crate::broker::activation_view(engine, session, raw_name))
                .or_else(|| query_live_dmv_or_security_view(engine, session, db_ctx, raw_name)) {
                // sem VIEW SERVER STATE só a própria sessão (Learn, sys.dm_exec_sessions, Permissions)
                if matches!(
                    view.as_str(),
                    "dm_exec_sessions" | "dm_exec_requests" | "dm_exec_connections" | "sysprocesses"
                ) && !crate::sec::sees_all_sessions(engine, session)
                {
                    if let Some(i) = rs
                        .columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case("session_id") || c.name.eq_ignore_ascii_case("spid"))
                    {
                        let me = i64::from(session.session_id);
                        rs.rows.retain(|r| r.get(i).and_then(|v| v.to_i64().ok()) == Some(me));
                    }
                }
                cat_shift_datetimes_to_local(&mut rs.rows); // CAT
                let mut rel = RelTable::from_result_set(rs, Some(default_alias));
                if let Some(a) = alias {
                    rel.apply_alias(a);
                }
                return Ok(rel);
            }
        }
        // 4. Catalog system views (`sys.*`, `INFORMATION_SCHEMA.*`)
        if cassql_catalog::is_system_view(schema, raw_name) {
            let db_ctx = name.database().unwrap_or(&session.current_db).to_string();
            let broker = if schema.eq_ignore_ascii_case("sys") {
                crate::broker::conversation_view(engine, session, &db_ctx, &raw_name.to_ascii_lowercase())?
            } else { None };
            let cat = engine.catalog.lock().unwrap();
            let catalog_view = || {
                if !cassql_core::det::is_local_query() && crate::change_set::leader().is_none() {
                    return query_system_view(&cat, &db_ctx, schema, raw_name);
                }
                cassql_catalog::system_views::query_system_view_with_counts(&cat, &db_ctx, schema, raw_name, |key| {
                    crate::countable_rows(engine, session, &cat, key).map_or(0, |rows| rows.len() as i64)
                })
            };
            if let Some((cols, mut rows)) = broker.or_else(catalog_view) {
                crate::sec::filter_metadata_rows(engine, session, &cat, &db_ctx, (schema, raw_name), &cols, &mut rows);
                crate::sec::fill_database_owner(engine, raw_name, &cols, &mut rows);
                crate::query_store::fill_databases(engine, raw_name, &cols, &mut rows);
                // O SSMS antigo não conhece o nível 170: a sessão vê no máximo o nível da versão informada a ela. O gravado não muda.
                let level = match raw_name.to_ascii_lowercase().as_str() { "databases" => "compatibility_level", "sysdatabases" => "cmptlevel", _ => "" };
                if let Some(i) = cols.iter().position(|c| c == level) {
                    let max = i16::from(session.server_version.max_compatibility_level);
                    for row in &mut rows { if let SqlValue::I16(v) = &mut row[i] { *v = (*v).min(max); } }
                }
                drop(cat);
                let parameters = schema.eq_ignore_ascii_case("sys") && (raw_name.eq_ignore_ascii_case("parameters") || raw_name.eq_ignore_ascii_case("all_parameters"));
                if parameters { crate::clr::parameter_defaults(engine, session, &db_ctx, &mut rows)?; }
                cat_shift_datetimes_to_local(&mut rows); // CAT
                let typed_cols = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        // Empty views still need a sensible column type (SMO reads is_*/has_* as bit, *_id as int).
                        let lc = c.to_ascii_lowercase();
                        let fallback = if lc.starts_with("is_") || lc.starts_with("has_") || lc.starts_with("uses_") || lc.starts_with("allow_") {
                            SqlType::Bit
                        } else if matches!(lc.as_str(), "label" | "label_id" | "information_type" | "information_type_id") {
                            // sys.sensitivity_classifications: ids textuais (sysname).
                            SqlType::NVarChar { max: Some(128) }
                        } else if lc == "vector_dimensions" {
                            // SQL Server 2025 (Learn: sys.columns): int, tinyint e nvarchar(10); sem nenhuma coluna `vector` no
                            // banco as 3 são só NULL e saíam `nvarchar(max)`, `int` e `nvarchar(max)`.
                            SqlType::Int
                        } else if lc == "vector_base_type" {
                            SqlType::TinyInt
                        } else if lc == "vector_base_type_desc" {
                            SqlType::NVarChar { max: Some(10) }
                        } else if lc.ends_with("_id")
                            || lc == "id"
                            || lc == "ledger_view_column_type"
                            // ponytail: colunas numéricas de catálogo que o SMO converte em enum (int); views vazias não têm linha para inferir.
                            || matches!(lc.as_str(), "rank" | "type" | "state" | "class" | "status" | "level" | "position" | "partition_number" | "procedure_number") // CAT2: numbered_procedures
                            || lc.ends_with("_type")
                            || lc.ends_with("_count")
                            || lc.ends_with("_level")
                        {
                            SqlType::Int
                        } else {
                            SqlType::NVarChar { max: None }
                        };
                        let sql_type = if parameters && lc == "default_value" { SqlType::SqlVariant }
                            else if raw_name.eq_ignore_ascii_case("sysfulltextcatalogs") && matches!(lc.as_str(), "ftcatid" | "status") { SqlType::SmallInt }
                            else if raw_name.eq_ignore_ascii_case("edge_constraints") && lc == "delete_referential_action" { SqlType::TinyInt }
                            else if raw_name.eq_ignore_ascii_case("edge_constraint_clauses") { SqlType::Int }
                            else { crate::broker::view_column_type(raw_name, &lc).unwrap_or_else(|| infer_column_type_from_rows(&rows, i, fallback)) };
                        TypedColumn {
                            name: c.clone(),
                            sql_type,
                            nullable: true,
                        }
                    })
                    .collect();
                let rs = ResultSet {
                    columns: typed_cols,
                    rows,
                };
                let mut rel = RelTable::from_result_set(rs, Some(default_alias));
                if let Some(a) = alias {
                    rel.apply_alias(a);
                }
                return Ok(rel);
            }
        }
    }

    // 5. Regular catalog tables & views (with synonym resolution!)
    enum CatalogSource {
        Table(TableMeta),
        /// banco e definição
        View(String, String),
    }

    let source = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, obj_name) = resolve_object_with_synonym(&cat, &session.current_db, name);
        if let Some(tbl) = cat.get_table_in_db(&db, &schema, &obj_name).filter(|table| !table.internal) {
            // RT: nome de 3 partes em banco RESTORING/OFFLINE/SUSPECT (927/942/926).
            if !db.eq_ignore_ascii_case(&session.current_db) {
                if let Some(d) = cat.get_database(&db) {
                    crate::check_group_access(session, d)?;
                    if d.state != cassql_catalog::DatabaseState::Online {
                        let st = d.state;
                        let dn = d.name.clone();
                        drop(cat);
                        return Err(match st {
                            cassql_catalog::DatabaseState::Restoring => CasError::Sql {
                                number: 927,
                                message: format!("Database '{}' cannot be opened. It is in the middle of a restore.", dn),
                            },
                            cassql_catalog::DatabaseState::Offline => CasError::Sql {
                                number: 942,
                                message: format!("Database '{}' cannot be opened because it is offline.", dn),
                            },
                            _ => CasError::Sql {
                                number: 926,
                                message: format!("Database '{}' cannot be opened. It has been marked SUSPECT by recovery.", dn),
                            },
                        });
                    }
                }
            }
            CatalogSource::Table(tbl.clone())
        } else if let Some(view) = cat.get_view_in_db(&db, &schema, &obj_name) {
            if cassql_core::det::is_local_query() && cat.ledger_view_table(view).is_none() {
                return Err(CasError::Sql { number: 40510, message: "View de usuário fora da leitura local Raft.".into() });
            }
            CatalogSource::View(view.database.clone(), view.definition_sql.clone())
        } else {
            // Banco à espera do diferencial ainda não tem tabelas: o motivo é o estado dele (927), não o nome.
            drop(cat);
            crate::check_database_open(engine, session, &db, false)?;
            return Err(CasError::Sql {
                number: 208,
                message: format!("Invalid object name '{}'.", name.full_name()),
            });
        }
    };

    match source {
        CatalogSource::View(view_db, def_sql) => {
            crate::check_database_open(engine, session, &view_db, false)?;
            // o corpo vale no banco da view, e a cadeia de propriedade dela não alcança os outros
            // ponytail: confere todas as colunas do corpo; quem só tem SELECT em algumas, na tabela de outro banco, recebe 230
            // mesmo sem pedir as demais.
            let _cache = crate::eval::SubqIsolated::enter();
            let _scope = crate::eval::SubqScope::enter();
            let rs = crate::sec::in_module(engine, session, &view_db, "", |s| {
                let pre = crate::eval::preprocess_sql_with_catalog(engine, s, &def_sql);
                let stmts = parse_sql(&pre)?;
                let Some(Statement::Query(view_q)) = stmts.into_iter().next() else {
                    return Err(CasError::Sql {
                        number: 4413,
                        message: format!("View '{}' has invalid definition.", name.full_name()),
                    });
                };
                crate::sec::check_select_query(engine, s, &view_q)?;
                execute_query_with_outer(engine, s, &view_q, &CteMap::new(), None)
            })?;
            let mut rel = RelTable::from_result_set(rs, Some(default_alias));
            if let Some(a) = alias {
                rel.apply_alias(a);
            }
            Ok(rel)
        }
        CatalogSource::Table(meta) => {
            if let Some((request, predicate, queue, joined)) = reservation {
                let (rel, applied) = reserved_table(engine, session, &meta, (name, alias, hints), predicate, ctes, outer_row, request, queue, joined)?;
                *filtered = applied;
                return Ok(rel);
            }
            // Acquire IS lock if inside an explicit transaction
            if let Some(tid) = session.current_txn.filter(|_| !crate::replica_read(session)) {
                crate::lock_wait(engine, session, tid, LockResource::Table(meta.storage_key.clone()), LockMode::IntentShared)?;
            }
            // RT: leitura READ COMMITTED (esconde nao confirmado de outras transacoes).
            let raw_rows = crate::scan_with_index_access(engine, session, &meta.storage_key, |table| check_index_access(table, name, hints))?;
            build_rel_table_from_raw(engine, session, &meta, raw_rows, alias, ctes, outer_row)
        }
    }
}

fn check_index_access(table: &TableMeta, name: &ObjectName, hints: &[String]) -> CasResult<()> {
    for hint in hints {
        let disabled = if let Some(name) = hint.strip_prefix("INDEX=") {
            table.indexes.iter().find(|index| index.is_disabled && index.name.eq_ignore_ascii_case(name))
        } else if let Some(id) = hint.strip_prefix("INDEX#").and_then(|id| id.parse::<i32>().ok()) {
            table.indexes.iter().find(|index| index.is_disabled && index.index_id == id)
        } else {
            None
        };
        if let Some(index) = disabled {
            return Err(CasError::Sql { number: 315, message: format!(
                "Index \"{}\" on table \"{}\" (specified in the FROM clause) is disabled or resides in a filegroup which is not online.",
                index.name, name.full_name()) });
        }
    }
    crate::check_clustered_access(table)
}

fn has_hint(hints: &[String], option: &str) -> bool {
    hints.iter().any(|hint| hint.eq_ignore_ascii_case(option))
}

pub(crate) fn query_reserves_rows(query: &Query) -> bool {
    fn factor(tf: &TableFactor) -> bool {
        match tf {
            TableFactor::Table { hints, .. } => hints.iter().any(|hint| {
                ["UPDLOCK", "HOLDLOCK", "XLOCK", "SERIALIZABLE", "REPEATABLEREAD", "TABLOCKX", "READPAST"]
                    .iter().any(|option| hint.eq_ignore_ascii_case(option))
            }),
            TableFactor::Derived { subquery, .. } => query_reserves_rows(subquery),
            TableFactor::NestedJoin(table) => tables(table),
            TableFactor::TableFunction { args, .. } => args.iter().any(reservation_expr),
        }
    }
    fn tables(table: &TableWithJoins) -> bool {
        factor(&table.relation) || table.joins.iter().any(|join|
            factor(&join.relation) || join.on.as_ref().is_some_and(reservation_expr))
    }
    fn body(set: &SetExpr) -> bool {
        match set {
            SetExpr::Select(select) => select.from.iter().any(tables)
                || select.where_clause.as_ref().is_some_and(reservation_expr)
                || select.having.as_ref().is_some_and(reservation_expr)
                || select.projection.iter().any(|item| match item {
                    SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => reservation_expr(expr),
                    _ => false,
                }),
            SetExpr::SetOperation { left, right, .. } => body(left) || body(right),
            SetExpr::Query(query) => query_reserves_rows(query),
            SetExpr::Values(rows) => rows.iter().flatten().any(reservation_expr),
        }
    }
    query.ctes.iter().any(|cte| query_reserves_rows(&cte.query)) || body(&query.body)
        || query.order_by.iter().any(|o| reservation_expr(&o.expr))
}

fn reservation_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Exists { subquery, .. } => query_reserves_rows(subquery),
        Expr::Subquery(subquery) => query_reserves_rows(subquery),
        Expr::InSubquery { expr, subquery, .. } | Expr::QuantifiedCompare { left: expr, subquery, .. } =>
            reservation_expr(expr) || query_reserves_rows(subquery),
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => reservation_expr(expr),
        Expr::Convert { expr, style, .. } => reservation_expr(expr) || style.as_deref().is_some_and(reservation_expr),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => reservation_expr(left) || reservation_expr(right),
        Expr::InList { expr, list, .. } => reservation_expr(expr) || list.iter().any(reservation_expr),
        Expr::Between { expr, low, high, .. } => reservation_expr(expr) || reservation_expr(low) || reservation_expr(high),
        Expr::Like { expr, pattern, escape, .. } => reservation_expr(expr) || reservation_expr(pattern) || escape.as_deref().is_some_and(reservation_expr),
        Expr::Case { operand, when_clauses, else_result } => operand.as_deref().is_some_and(reservation_expr)
            || when_clauses.iter().any(|(a, b)| reservation_expr(a) || reservation_expr(b)) || else_result.as_deref().is_some_and(reservation_expr),
        Expr::Function { args, .. } => args.iter().any(|arg| matches!(arg, FunctionArg::Expr(expr) if reservation_expr(expr))),
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct Reservation {
    tid: cassql_core::TxnId,
    row: LockMode,
    range: bool,
    all: bool,
    readpast: bool,
}

impl Reservation {
    fn new(session: &SessionState, hints: &[String]) -> CasResult<Option<Self>> {
        if cassql_core::det::is_local_query() { return Ok(None); }
        let readpast = has_hint(hints, "READPAST");
        let deterministic = cassql_core::det::is_active();
        let serializable_hint = has_hint(hints, "HOLDLOCK") || has_hint(hints, "SERIALIZABLE");
        if !deterministic && readpast && !has_hint(hints, "NOLOCK") && !has_hint(hints, "READUNCOMMITTED") {
            let effective_level = if serializable_hint {
                Some(IsolationLevel::Serializable)
            } else if has_hint(hints, "REPEATABLEREAD") {
                Some(IsolationLevel::RepeatableRead)
            } else if has_hint(hints, "READCOMMITTED") || has_hint(hints, "READCOMMITTEDLOCK") {
                Some(IsolationLevel::ReadCommitted)
            } else {
                Some(session.isolation_level)
            };
            if matches!(effective_level, Some(IsolationLevel::Serializable | IsolationLevel::ReadUncommitted)) {
                return Err(CasError::Sql {
                    number: 650,
                    message: "You can only specify the READPAST lock in the READ COMMITTED or REPEATABLE READ isolation levels.".into(),
                });
            }
        }
        let Some(tid) = session.current_txn.filter(|_| !cassql_core::det::is_active()) else { return Ok(None) };
        let all = has_hint(hints, "TABLOCKX");
        let level_hint_overrides_session = !deterministic && readpast && (has_hint(hints, "READCOMMITTED")
            || has_hint(hints, "READCOMMITTEDLOCK") || has_hint(hints, "REPEATABLEREAD"));
        let range = serializable_hint || session.isolation_level == IsolationLevel::Serializable
            && !level_hint_overrides_session;
        let row = if all || has_hint(hints, "XLOCK") { LockMode::Exclusive }
            else if has_hint(hints, "UPDLOCK") { LockMode::Update }
            else if range || readpast || has_hint(hints, "REPEATABLEREAD") || session.isolation_level == IsolationLevel::RepeatableRead { LockMode::Shared }
            else { return Ok(None) };
        Ok(Some(Self { tid, row, range, all, readpast }))
    }
}

#[allow(clippy::too_many_arguments)]
fn reserved_table(
    engine: &Engine, session: &mut SessionState, meta: &TableMeta, (name, alias, hints): (&ObjectName, Option<&TableAlias>, &[String]), predicate: Option<&Expr>,
    ctes: &CteMap, outer: Option<&RowContext<'_>>, request: Reservation, queue: Option<QueueRead<'_>>, joined: bool,
) -> CasResult<(RelTable, bool)> {
    let alias_name = alias.map_or(meta.name.as_str(), |a| &a.name);
    let bindings = meta.columns.iter().enumerate().map(|(i, c)| ColumnBinding {
        table_alias: Some(alias_name.to_string()),
        column_name: alias.and_then(|a| a.columns.get(i)).unwrap_or(&c.name).clone(), unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
    }).collect::<Vec<_>>();
    let mut filters = Vec::new();
    if let Some(predicate) = predicate { and_parts(predicate, &mut filters); }
    if joined {
        filters.retain(|expr| qualified_filter(expr) && expr_side_only(expr, &bindings, &[]));
    }
    let table = LockResource::Table(meta.storage_key.clone());
    let level = if session.isolation_level == IsolationLevel::ReadUncommitted { IsolationLevel::ReadCommitted } else { session.isolation_level };
    let keys = if request.range && !request.all { reserve_keys(session, meta, &bindings, &filters, engine, ctes, outer) } else { Vec::new() };
    if request.all || request.range && keys.is_empty() {
        // ponytail: sem busca por chave exata, trava a tabela para cobrir fantasmas. Faixas exigem espera cancelável.
        crate::lock_wait(engine, session, request.tid, table, request.row)?;
        let previous = std::mem::replace(&mut session.isolation_level, level);
        let rows = crate::scan_with_index_access(engine, session, &meta.storage_key, |table| check_index_access(table, name, hints));
        session.isolation_level = previous;
        let rows = rows?;
        return build_rel_table_from_raw(engine, session, meta, rows, alias, ctes, outer).map(|rel| (rel, false));
    }
    let intent = if request.row == LockMode::Shared { LockMode::IntentShared } else { LockMode::IntentExclusive };
    crate::lock_wait(engine, session, request.tid, table, intent)?;
    {
        let cat = engine.catalog.lock().unwrap();
        if let Some(current) = cat.find_table_by_storage_key(&meta.storage_key) { check_index_access(current, name, hints)?; }
    }
    for key in keys { crate::lock_wait(engine, session, request.tid, key, request.row)?; }
    if crate::sec::permissions_changed(engine, session, &meta.database) {
        return Err(CasError::Sql { number: crate::STALE_TABLE, message: "As permissões mudaram enquanto a leitura esperava. Repita o comando.".into() });
    }

    let matching = |session: &mut SessionState, rows: crate::HeapRows| -> CasResult<(Vec<crate::DmlMatch>, bool)> {
        let mut result = Vec::new();
        for (rid, raw) in rows {
            crate::ensure_not_interrupted(engine, session)?;
            let mut values: Vec<SqlValue> = serde_json::from_slice(&raw)?;
            values.resize(bindings.len(), SqlValue::Null);
            let ctx = RowContext { columns: bindings.clone(), values, outer };
            let mut matched = true;
            for filter in &filters {
                if !eval_bool(engine, session, filter, &ctx, ctes, None)? { matched = false; break; }
            }
            if matched { result.push((rid, raw, ctx.values, RowContext::empty())); }
        }
        Ok((result, false))
    };
    let rows = if request.readpast {
        // A linha que outra transação mudou está travada e seria pulada: o valor pendente dela nem chega ao filtro.
        let rows = {
            let cat = engine.catalog.lock().unwrap();
            let mut rows = cat.storage_ref().scan_rows_with_ids(&meta.storage_key)?;
            // O RECEIVE reserva o grupo da conversa, e não a linha: fora do cluster, na fila só a trava decide.
            if meta.queue.is_none() || crate::change_set::leader().is_some() {
                let mut busy = HashSet::new();
                engine.txn.lock().unwrap().visit_other_table_undo(session.current_txn, &[&meta.storage_key], |_, entry| {
                    if let crate::UndoEntry::Insert { page_id, slot_id, .. } | crate::UndoEntry::Update { page_id, slot_id, .. } = entry {
                        busy.insert((*page_id, *slot_id));
                    }
                });
                rows.retain(|(rid, _)| !busy.contains(&(rid.page_id, rid.slot_id)));
            }
            rows
        };
        let (rows, _) = matching(session, rows)?;
        let mut ordered = Vec::with_capacity(rows.len());
        for (rid, raw, values, _) in rows {
            let context = RowContext { columns: bindings.clone(), values, outer };
            let mut keys = Vec::new();
            if let Some(queue) = queue {
                for order in queue.order_by { keys.push(eval_expr(engine, session, &order.expr, &context, ctes, None)?); }
            }
            ordered.push((keys, rid, raw));
        }
        if let Some(queue) = queue {
            let order = order_dirs(queue.order_by, session.collation);
            ordered.sort_by(|a, b| compare_order_keys(&a.0, &b.0, &order));
        }
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        let mut fetched = Vec::new();
        for (_, rid, _) in ordered {
            if queue.is_some_and(|q| fetched.len() >= q.limit) { break; }
            crate::ensure_not_interrupted(engine, session)?;
            let lock = LockResource::Row(meta.storage_key.clone(), rid.page_id, rid.slot_id);
            match lm.acquire_checked(request.tid, lock.clone(), request.row, 0, &|| crate::ensure_not_interrupted(engine, session)) {
                Err(CasError::Sql { number: 1222, .. }) => continue,
                acquired => acquired?,
            };
            let visible = engine.catalog.lock().unwrap().storage_ref().get_row(rid)?;
            let (current, _) = matching(session, visible.into_iter().map(|raw| (rid, raw)).collect())?;
            if let Some((_, raw, _, _)) = current.into_iter().next() { fetched.push(raw); }
            else { lm.release(request.tid, &lock); }
        }
        fetched
    } else {
        let previous = std::mem::replace(&mut session.isolation_level, level);
        let matches = crate::lock_matches(engine, session, request.tid, &meta.storage_key, None, true, request.row, matching);
        session.isolation_level = previous;
        matches?.into_iter().map(|(_, raw, _, _)| raw).collect()
    };
    if crate::sec::permissions_changed(engine, session, &meta.database) {
        return Err(CasError::Sql { number: crate::STALE_TABLE, message: "As permissões mudaram enquanto a leitura esperava. Repita o comando.".into() });
    }
    build_rel_table_from_raw(engine, session, meta, rows, alias, ctes, outer).map(|rel| (rel, !joined))
}

fn qualified_filter(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Variable(_) | Expr::CompoundIdentifier(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => qualified_filter(expr),
        Expr::Binary { left, right, .. } => qualified_filter(left) && qualified_filter(right),
        _ => false,
    }
}

fn reserve_keys(
    session: &mut SessionState, meta: &TableMeta, bindings: &[ColumnBinding], filters: &[&Expr],
    engine: &Engine, ctes: &CteMap, outer: Option<&RowContext<'_>>,
) -> Vec<LockResource> {
    let index_of = |expr: &Expr| match expr {
        Expr::Identifier(n) => bindings.iter().position(|c| c.column_name.eq_ignore_ascii_case(n)),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => bindings.iter().position(|c|
            c.column_name.eq_ignore_ascii_case(&parts[parts.len() - 1]) && c.table_alias.as_ref()
                .is_some_and(|alias| alias.eq_ignore_ascii_case(&parts[parts.len() - 2]))),
        _ => None,
    };
    let mut equal = HashMap::new();
    for filter in filters {
        let Expr::Binary { left, op: BinOp::Eq, right } = filter else { continue };
        for (column, other) in [(left, right), (right, left)] {
            let Some(i) = index_of(column) else { continue };
            if meta.columns[i].clr_type.is_some() { continue; }
            let value = match other.as_ref() {
                Expr::Literal(lit) => lit.to_sql_value(),
                Expr::Variable(n) if !n.starts_with("@@") => {
                    let Some(value) = session.variables.get(&n.to_ascii_lowercase()) else { continue };
                    value.clone()
                }
                Expr::CompoundIdentifier(_) if index_of(other).is_none() && outer.is_some() => {
                    let ctx = RowContext::with_outer(outer.unwrap());
                    let Ok(value) = eval_expr(engine, session, other, &ctx, ctes, None) else { continue };
                    value
                }
                _ => continue,
            };
            let Ok(value) = cassql_types::implicit_convert(&value, &parse_sql_type_str(&meta.columns[i].type_name)) else { continue };
            if !value.is_null() { equal.insert(i, value); }
        }
    }
    let indexes = engine.catalog.lock().unwrap().storage_ref().list_table_indexes(&meta.storage_key);
    let mut key_columns = Vec::new();
    let standalone = crate::independent_unique_indexes(&engine.catalog.lock().unwrap(), meta);
    for index in indexes {
        if !index.is_unique() || index.filter_predicate.is_some()
            || meta.indexes.iter().any(|i| i.filter_expr.is_some() && index.name.ends_with(&format!("::{}", i.name))) { continue; }
        let standalone_index = standalone.iter().find(|i| i.storage.name == index.name);
        if standalone_index.is_some_and(|index| index.filtered) { continue; }
        let columns = index.column_indices;
        if columns.is_empty() || columns.iter().any(|i| !equal.contains_key(i)) { continue; }
        let collations = if standalone_index.is_some() { crate::index_collations(meta, &columns) } else { Vec::new() };
        key_columns.push((columns, collations));
    }
    key_columns.sort_by(|(a, _), (b, _)| a.cmp(b));
    key_columns.dedup();
    key_columns.into_iter().map(|(columns, collations)| {
        let mut values = vec![SqlValue::Null; meta.columns.len()];
        for &i in &columns { values[i] = equal[&i].clone(); }
        crate::key_lock_resource(&meta.storage_key, &columns, &values, &columns, session.collation, &collations)
    }).collect()
}

fn build_rel_table_from_values(
    meta: &TableMeta,
    rows: Vec<Vec<SqlValue>>,
    table_alias: Option<String>,
) -> RelTable {
    let bindings = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: table_alias.clone(),
            column_name: c.name.clone(),
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        })
        .collect();
    let typed_cols = meta
        .columns
        .iter()
        .map(|c| TypedColumn {
            name: c.name.clone(),
            sql_type: c.sql_type(parse_sql_type_str),
            nullable: c.nullable,
        })
        .collect();
    RelTable {
        bindings,
        typed_cols,
        rows,
        hidden: meta.columns.iter().enumerate().filter_map(|(i, col)| meta.column_hidden(&col.name).then_some(i)).collect(),
    }
}

fn build_rel_table_from_raw(
    engine: &Engine,
    session: &mut SessionState,
    meta: &TableMeta,
    raw_rows: Vec<Vec<u8>>,
    alias: Option<&TableAlias>,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<RelTable> {
    let local = cassql_core::det::is_local_query();
    if local && meta.columns.iter().any(|col| col.clr_type.is_some() || col.computed_expr.is_some() && !col.is_persisted) {
        return Err(CasError::Sql { number: 40510, message: "Coluna calculada ou CLR fora da leitura local Raft.".into() });
    }
    if meta.columns.iter().any(|col| col.clr_type.is_some()) { crate::clr::udt_local_only()?; }
    let table_alias = alias
        .map(|a| a.name.clone())
        .unwrap_or_else(|| meta.name.clone());
    let bindings: Vec<ColumnBinding> = meta
        .columns
        .iter()
        .map(|c| ColumnBinding {
            table_alias: Some(table_alias.clone()),
            column_name: c.name.clone(),
            unicode: unicode_type(&c.type_name), exact: exact_type(&c.type_name), clr_type: c.clr_type.clone().map(Arc::new),
        })
        .collect();
    let typed_cols: Vec<TypedColumn> = meta
        .columns
        .iter()
        .map(|c| TypedColumn {
            name: c.name.clone(),
            sql_type: c.sql_type(parse_sql_type_str),
            nullable: c.nullable,
        })
        .collect();

    // Parse any non-persisted computed column expressions once
    let computed_exprs: Vec<(usize, Expr)> = meta
        .columns
        .iter()
        .enumerate()
        .filter_map(|(idx, col)| {
            if let Some(ref expr_sql) = col.computed_expr {
                if !col.is_persisted {
                    let parsed = parse_sql(&format!("SELECT {}", expr_sql)).ok()?;
                    if let Some(Statement::Query(q)) = parsed.into_iter().next() {
                        if let SetExpr::Select(sel) = q.body {
                            if let Some(SelectItem::Expr { expr, .. }) = sel.projection.into_iter().next() {
                                return Some((idx, expr));
                            }
                        }
                    }
                }
            }
            None
        })
        .collect();

    // Linhas gravadas antes do tipo nativo guardam vector como texto `[..]`.
    let vector_cols: Vec<usize> = typed_cols
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c.sql_type, SqlType::Vector { .. }))
        .map(|(i, _)| i)
        .collect();

    let mut rows = Vec::with_capacity(raw_rows.len());
    for (position, raw) in raw_rows.into_iter().enumerate() {
        if local && position.is_multiple_of(1024) { crate::ensure_not_interrupted(engine, session)?; }
        let mut vals = crate::ledger::decode_row(meta, &raw)?;
        if vals.len() < meta.columns.len() {
            vals.resize(meta.columns.len(), SqlValue::Null);
        }
        for &i in &vector_cols {
            if let Some(SqlValue::String(_)) = vals.get(i) {
                if let Ok(v) = cassql_types::convert::convert_to_vector(&vals[i], None) {
                    vals[i] = v;
                }
            }
        }
        if !computed_exprs.is_empty() {
            for (idx, cexpr) in &computed_exprs {
                let rctx = RowContext {
                    columns: bindings.clone(),
                    values: vals.clone(),
                    outer: outer_row,
                };
                match crate::sec::in_table_db(session, meta, |s| eval_expr(engine, s, cexpr, &rctx, ctes, None)) {
                    Ok(v) => {
                        if let Some(slot) = vals.get_mut(*idx) {
                            *slot = crate::ledger::computed_value(&meta.columns[*idx], v)?;
                        }
                    }
                    Err(e) if crate::is_wait_error(&e) => return Err(e),
                    Err(_) => {}
                }
            }
        }
        rows.push(vals);
    }

    let mut rel = RelTable {
        bindings,
        typed_cols,
        rows,
        hidden: meta.columns.iter().enumerate().filter_map(|(i, col)| meta.column_hidden(&col.name).then_some(i)).collect(),
    };
    if let Some(a) = alias {
        rel.apply_alias(a);
    }
    Ok(rel)
}

/// CAT: o catálogo guarda datas em UTC, mas o SQL Server expõe create_date/login_time na hora local do servidor
/// (a mesma de GETDATE()). Soma o deslocamento local a todo DateTime de uma view de sistema.
fn cat_shift_datetimes_to_local(rows: &mut [Vec<SqlValue>]) {
    let off_us = cassql_core::det::now_local().offset().local_minus_utc() as i64 * cassql_types::datetime::TICKS_PER_SECOND;
    if off_us == 0 {
        return;
    }
    for row in rows.iter_mut() {
        for v in row.iter_mut() {
            if let SqlValue::DateTime(us) = v {
                *us += off_us;
            }
        }
    }
}

fn deterministic_conn_guid(session_id: i32) -> [u8; 16] {
    let sid = session_id as u32;
    let b = sid.to_le_bytes();
    [
        b[0], b[1], b[2], b[3], 0xCA, 0x55, 0x41, 0x00, 0x80, 0x00, 0x00, 0x00, b[0], b[1], b[2],
        b[3],
    ]
}

fn isolation_level_code(level: IsolationLevel) -> i16 {
    match level {
        IsolationLevel::ReadUncommitted => 1,
        IsolationLevel::ReadCommitted | IsolationLevel::ReadCommittedSnapshot => 2,
        IsolationLevel::RepeatableRead => 3,
        IsolationLevel::Serializable => 4,
        IsolationLevel::Snapshot => 5,
    }
}

fn login_sid_bytes(engine: &Engine, login_name: &str) -> Vec<u8> {
    if login_name.eq_ignore_ascii_case("sa") {
        vec![0x01]
    } else {
        engine.auth.sid_of_login(login_name).unwrap_or_else(|| login_name.as_bytes().to_vec())
    }
}

fn resolve_db_id(engine: &Engine, db_name: &str) -> i16 {
    engine
        .catalog
        .lock()
        .ok()
        .and_then(|cat| cat.get_database(db_name).map(|d| d.database_id as i16))
        .unwrap_or(1)
}

fn query_live_dmv_or_security_view(
    engine: &Engine,
    session: &SessionState,
    db: &str,
    view: &str,
) -> Option<ResultSet> {
    let lower = view.to_ascii_lowercase();
    // SEC: vistas de seguranca (principals, permissoes, membros de papeis, tokens) geradas em sec.rs
    if let Some(rs) = crate::sec::view(engine, session, db, &lower) {
        return Some(rs);
    }
    match lower.as_str() {
        "dm_exec_connections" => {
            let mut conns = engine.diag.list_connections();
            let cur_spid = session.session_id as i32;
            if !conns.iter().any(|c| c.session_id == cur_spid) {
                conns.push(ConnectionInfo {
                    session_id: cur_spid,
                    client_net_address: String::new(),
                    client_tcp_port: None,
                    local_net_address: None,
                    local_tcp_port: 0,
                    protocol_version: "7.4".to_string(),
                    encrypt_option: false,
                    connect_time: Utc::now(),
                    num_reads: 0,
                    num_writes: 0,
                    auth_scheme: session.auth_scheme.clone(),
                });
                conns.sort_by_key(|c| c.session_id);
            }
            let columns = vec![
                TypedColumn { name: "session_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "most_recent_session_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "connect_time".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "net_transport".into(), sql_type: SqlType::NVarChar { max: Some(40) }, nullable: false },
                TypedColumn { name: "protocol_type".into(), sql_type: SqlType::NVarChar { max: Some(40) }, nullable: false },
                TypedColumn { name: "protocol_version".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "endpoint_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "encrypt_option".into(), sql_type: SqlType::NVarChar { max: Some(40) }, nullable: false },
                TypedColumn { name: "auth_scheme".into(), sql_type: SqlType::NVarChar { max: Some(40) }, nullable: false },
                TypedColumn { name: "node_affinity".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "num_reads".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "num_writes".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "last_read".into(), sql_type: SqlType::DateTime, nullable: true },
                TypedColumn { name: "last_write".into(), sql_type: SqlType::DateTime, nullable: true },
                TypedColumn { name: "net_packet_size".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "client_net_address".into(), sql_type: SqlType::VarChar { max: Some(48) }, nullable: true },
                TypedColumn { name: "client_tcp_port".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "local_net_address".into(), sql_type: SqlType::VarChar { max: Some(48) }, nullable: true },
                TypedColumn { name: "local_tcp_port".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "connection_id".into(), sql_type: SqlType::UniqueIdentifier, nullable: false },
                TypedColumn { name: "parent_connection_id".into(), sql_type: SqlType::UniqueIdentifier, nullable: true },
                TypedColumn { name: "most_recent_sql_handle".into(), sql_type: SqlType::VarBinary { max: Some(64) }, nullable: true },
            ];
            let rows = conns
                .into_iter()
                .map(|c| {
                    let ts = c.connect_time.timestamp_micros();
                    vec![
                        SqlValue::I32(c.session_id),
                        SqlValue::I32(c.session_id),
                        SqlValue::datetime_micros(ts),
                        SqlValue::String("TCP".into()),
                        SqlValue::String("TSQL".into()),
                        SqlValue::I32(0x7400_0004),
                        SqlValue::I32(4),
                        SqlValue::String(if c.encrypt_option { "TRUE" } else { "FALSE" }.into()),
                        SqlValue::String(c.auth_scheme),
                        SqlValue::I16(0),
                        SqlValue::I32(c.num_reads.min(i32::MAX as u64) as i32),
                        SqlValue::I32(c.num_writes.min(i32::MAX as u64) as i32),
                        SqlValue::datetime_micros(ts),
                        SqlValue::datetime_micros(ts),
                        SqlValue::I32(4096),
                        if c.client_net_address.is_empty() { SqlValue::Null } else { SqlValue::String(c.client_net_address) },
                        c.client_tcp_port.map_or(SqlValue::Null, |p| SqlValue::I32(p.into())),
                        c.local_net_address.map_or(SqlValue::Null, SqlValue::String),
                        if c.local_tcp_port == 0 { SqlValue::Null } else { SqlValue::I32(c.local_tcp_port.into()) },
                        SqlValue::Guid(deterministic_conn_guid(c.session_id)),
                        SqlValue::Null,
                        SqlValue::Null,
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "dm_exec_sessions" => {
            let mut sessions = engine.diag.list_sessions();
            let cur_spid = session.session_id as i32;
            if !sessions.iter().any(|s| s.session_id == cur_spid) {
                let now = Utc::now();
                sessions.push(SessionInfo {
                    session_id: cur_spid,
                    login_name: session.login_name.clone(),
                    host_name: session.host_name.clone(),
                    program_name: session.app_name.clone(),
                    database_name: session.current_db.clone(),
                    status: "running".to_string(),
                    login_time: now,
                    last_request_start: now,
                    reads: 0,
                    writes: 0,
                    cpu_time_ms: 0,
                    client_addr: "127.0.0.1".to_string(),
                });
                sessions.sort_by_key(|s| s.session_id);
            }
            let columns = vec![
                TypedColumn { name: "session_id".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "login_time".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "host_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "program_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "host_process_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "client_version".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "client_interface_name".into(), sql_type: SqlType::NVarChar { max: Some(32) }, nullable: true },
                TypedColumn { name: "security_id".into(), sql_type: SqlType::VarBinary { max: Some(85) }, nullable: false },
                TypedColumn { name: "login_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "nt_domain".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "nt_user_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "status".into(), sql_type: SqlType::NVarChar { max: Some(30) }, nullable: false },
                TypedColumn { name: "context_info".into(), sql_type: SqlType::VarBinary { max: Some(128) }, nullable: true },
                TypedColumn { name: "cpu_time".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "memory_usage".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "total_scheduled_time".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "total_elapsed_time".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "endpoint_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "last_request_start_time".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "last_request_end_time".into(), sql_type: SqlType::DateTime, nullable: true },
                TypedColumn { name: "reads".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "writes".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "logical_reads".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "is_user_process".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "text_size".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "language".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "date_format".into(), sql_type: SqlType::NVarChar { max: Some(3) }, nullable: true },
                TypedColumn { name: "date_first".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "quoted_identifier".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "arithabort".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "ansi_null_dflt_on".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "ansi_defaults".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "ansi_warnings".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "ansi_padding".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "ansi_nulls".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "concat_null_yields_null".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "transaction_isolation_level".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "lock_timeout".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "deadlock_priority".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "row_count".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "prev_error".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "original_security_id".into(), sql_type: SqlType::VarBinary { max: Some(85) }, nullable: false },
                TypedColumn { name: "original_login_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "database_id".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "authenticating_database_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "open_transaction_count".into(), sql_type: SqlType::Int, nullable: false },
            ];
            let pid = std::process::id() as i32;
            let priorities = engine.session_priorities.lock().unwrap().clone();
            let rows = sessions
                .into_iter()
                .map(|s| {
                    let is_cur = s.session_id == cur_spid;
                    let sid = login_sid_bytes(engine, &s.login_name);
                    let db_id = resolve_db_id(engine, &s.database_name);
                    let iso = if is_cur {
                        isolation_level_code(session.isolation_level)
                    } else {
                        2
                    };
                    let cpu = s.cpu_time_ms.min(i32::MAX as u64) as i32;
                    let last_req = s.last_request_start.timestamp_micros();
                    vec![
                        SqlValue::I16(s.session_id as i16),
                        SqlValue::datetime_micros(s.login_time.timestamp_micros()),
                        SqlValue::String(s.host_name),
                        SqlValue::String(s.program_name),
                        SqlValue::I32(pid),
                        SqlValue::I32(6),
                        SqlValue::String("TDS".into()),
                        SqlValue::Bytes(sid.clone()),
                        SqlValue::String(s.login_name.clone()),
                        SqlValue::String(String::new()),
                        SqlValue::String(String::new()),
                        SqlValue::String(s.status),
                        SqlValue::Null,
                        SqlValue::I32(cpu),
                        SqlValue::I32(2),
                        SqlValue::I32(cpu),
                        SqlValue::I32(cpu),
                        SqlValue::I32(4),
                        SqlValue::datetime_micros(last_req),
                        SqlValue::datetime_micros(last_req),
                        SqlValue::I64(s.reads as i64),
                        SqlValue::I64(s.writes as i64),
                        SqlValue::I64(s.reads as i64),
                        SqlValue::Bool(true),
                        SqlValue::I32(2_147_483_647),
                        SqlValue::String("us_english".into()),
                        SqlValue::String("mdy".into()),
                        SqlValue::I16(7),
                        SqlValue::Bool(true),
                        SqlValue::Bool(true),
                        SqlValue::Bool(true),
                        SqlValue::Bool(false),
                        SqlValue::Bool(true),
                        SqlValue::Bool(true),
                        SqlValue::Bool(true),
                        SqlValue::Bool(true),
                        SqlValue::I16(iso),
                        SqlValue::I32(-1),
                        SqlValue::I32(i32::from(if is_cur { session.deadlock_priority } else {
                            priorities.get(&(s.session_id as u16)).copied().unwrap_or(0)
                        })),
                        SqlValue::I64(if is_cur { session.last_rowcount } else { 0 }),
                        SqlValue::I32(if is_cur { session.last_error } else { 0 }),
                        SqlValue::Bytes(sid),
                        SqlValue::String(s.login_name),
                        SqlValue::I16(db_id),
                        SqlValue::I32(1),
                        SqlValue::I32(if is_cur { session.trancount as i32 } else { 0 }),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "dm_exec_requests" => {
            let reqs = engine.diag.list_requests();
            let cur_spid = session.session_id as i32;
            let now = Utc::now();
            let columns = vec![
                TypedColumn { name: "session_id".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "request_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "start_time".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "status".into(), sql_type: SqlType::NVarChar { max: Some(30) }, nullable: false },
                TypedColumn { name: "command".into(), sql_type: SqlType::NVarChar { max: Some(32) }, nullable: false },
                TypedColumn { name: "sql_handle".into(), sql_type: SqlType::VarBinary { max: Some(64) }, nullable: true },
                TypedColumn { name: "database_id".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "user_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "connection_id".into(), sql_type: SqlType::UniqueIdentifier, nullable: true },
                TypedColumn { name: "blocking_session_id".into(), sql_type: SqlType::SmallInt, nullable: true },
                TypedColumn { name: "wait_type".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: true },
                TypedColumn { name: "wait_time".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "cpu_time".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "total_elapsed_time".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "reads".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "writes".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "logical_reads".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "transaction_isolation_level".into(), sql_type: SqlType::SmallInt, nullable: false },
                TypedColumn { name: "lock_timeout".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "deadlock_priority".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "row_count".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "prev_error".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "open_transaction_count".into(), sql_type: SqlType::Int, nullable: false },
                // ADM: assistente de backup/restore consulta percent_complete (ponytail: sempre 0; sem progresso real no diag).
                TypedColumn { name: "percent_complete".into(), sql_type: SqlType::Real, nullable: false },
                TypedColumn { name: "estimated_completion_time".into(), sql_type: SqlType::BigInt, nullable: false },
            ];
            let rows = reqs
                .into_iter()
                .map(|r| {
                    let is_cur = r.session_id == cur_spid;
                    let db_id = resolve_db_id(engine, &r.database_name);
                    let elapsed_ms = (now - r.start_time)
                        .num_milliseconds()
                        .clamp(0, i32::MAX as i64) as i32;
                    let hash = fnv1a_64(r.sql_text.as_bytes());
                    let mut handle = vec![0x02u8, 0x00, 0x00, 0x00];
                    handle.extend_from_slice(&hash.to_le_bytes());
                    handle.extend_from_slice(&r.request_id.to_le_bytes());
                    let iso = if is_cur {
                        isolation_level_code(session.isolation_level)
                    } else {
                        2
                    };
                    vec![
                        SqlValue::I16(r.session_id as i16),
                        SqlValue::I32(r.request_id.min(i32::MAX as u64) as i32),
                        SqlValue::datetime_micros(r.start_time.timestamp_micros()),
                        SqlValue::String(r.status),
                        SqlValue::String(r.command),
                        SqlValue::Bytes(handle),
                        SqlValue::I16(db_id),
                        SqlValue::I32(1),
                        SqlValue::Guid(deterministic_conn_guid(r.session_id)),
                        SqlValue::I16(r.blocking_session_id.unwrap_or(0) as i16),
                        r.wait_type.map(SqlValue::String).unwrap_or(SqlValue::Null),
                        SqlValue::I32(0),
                        SqlValue::I32(elapsed_ms),
                        SqlValue::I32(elapsed_ms),
                        SqlValue::I64(0),
                        SqlValue::I64(0),
                        SqlValue::I64(0),
                        SqlValue::I16(iso),
                        SqlValue::I32(-1),
                        SqlValue::I32(0),
                        SqlValue::I64(if is_cur { session.last_rowcount } else { 0 }),
                        SqlValue::I32(if is_cur { session.last_error } else { 0 }),
                        SqlValue::I32(if is_cur { session.trancount as i32 } else { 0 }),
                        SqlValue::F32(0.0),
                        SqlValue::I64(0),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "dm_exec_query_stats" => {
            let (cols, rows) = engine.diag.query_dmv(&format!("sys.{}", lower))?;
            Some(string_table_to_result_set(cols, rows))
        }
        "dm_tran_locks" => {
            let locks = engine.txn.lock().unwrap().lock_manager().active_locks();
            let columns = vec![
                TypedColumn {
                    name: "resource_type".into(),
                    sql_type: SqlType::NVarChar { max: Some(60) },
                    nullable: false,
                },
                TypedColumn {
                    name: "resource_description".into(),
                    sql_type: SqlType::NVarChar { max: Some(256) },
                    nullable: false,
                },
                TypedColumn {
                    name: "request_mode".into(),
                    sql_type: SqlType::NVarChar { max: Some(60) },
                    nullable: false,
                },
                TypedColumn {
                    name: "request_status".into(),
                    sql_type: SqlType::NVarChar { max: Some(60) },
                    nullable: false,
                },
                TypedColumn {
                    name: "request_owner_id".into(),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                },
                // CAT: colunas que Server.EnumLocks / Activity Monitor consultam.
                TypedColumn { name: "request_session_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "resource_database_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "resource_associated_entity_id".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "resource_subtype".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
                TypedColumn { name: "request_type".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
                TypedColumn { name: "request_reference_count".into(), sql_type: SqlType::Int, nullable: false },
            ];
            // CAT2: mapa transação -> sessão (Engine.txn_spid); poda as transações que já terminaram.
            let spid_map = {
                let live: std::collections::HashSet<u64> =
                    engine.txn.lock().unwrap().active_txns().iter().map(|t| t.0).collect();
                let mut m = engine.txn_spid.lock().unwrap();
                if cassql_core::det::is_local_query() {
                    m.iter().filter(|(id, _)| live.contains(id)).map(|(&id, &spid)| (id, spid)).collect()
                } else {
                    m.retain(|k, _| live.contains(k));
                    m.clone()
                }
            };
            let rows = locks
                .into_iter()
                .map(|l| {
                    vec![
                        SqlValue::String(l.resource.resource_type().to_string()),
                        SqlValue::String(l.resource.to_string()),
                        SqlValue::String(l.mode.short_name().to_string()),
                        SqlValue::String(format!("{:?}", l.status).to_uppercase()),
                        SqlValue::I64(l.txn_id.0 as i64),
                        // ponytail: sem db/entidade no snapshot; db = atual, entidade 0. spid via Engine.txn_spid (CAT2).
                        SqlValue::I32(spid_map.get(&l.txn_id.0).copied().unwrap_or(l.txn_id.0 as i32)),
                        SqlValue::I32(resolve_db_id(engine, &session.current_db) as i32),
                        SqlValue::I64(0),
                        SqlValue::String(String::new()),
                        SqlValue::String("LOCK".into()),
                        SqlValue::I32(l.ref_count as i32),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "server_principals" => {
            let principals = engine.auth.sys_server_principals();
            let columns = vec![
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "sid".into(), sql_type: SqlType::VarBinary { max: Some(85) }, nullable: true },
                TypedColumn { name: "type".into(), sql_type: SqlType::Char { len: 1 }, nullable: false },
                TypedColumn { name: "type_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
                TypedColumn { name: "is_disabled".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "create_date".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "modify_date".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "default_database_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "default_language_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "credential_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "owning_principal_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "is_fixed_role".into(), sql_type: SqlType::Bit, nullable: false },
            ];
            let rows = principals
                .into_iter()
                .map(|p| {
                    let sid = if p.name.eq_ignore_ascii_case("sa") {
                        SqlValue::Bytes(vec![0x01])
                    } else {
                        SqlValue::Bytes(p.name.as_bytes().to_vec())
                    };
                    vec![
                        SqlValue::String(p.name),
                        SqlValue::I32(p.principal_id),
                        sid,
                        SqlValue::String(p.principal_type.clone()),
                        SqlValue::String(p.type_desc),
                        SqlValue::Bool(p.is_disabled),
                        SqlValue::datetime_micros(p.create_date.timestamp_micros()),
                        SqlValue::datetime_micros(p.modify_date.timestamp_micros()),
                        // CAT: login SQL sem banco padrão explícito = master (o SMO lê Login.DefaultDatabase).
                        p.default_database_name
                            .map(SqlValue::String)
                            .unwrap_or_else(|| if p.principal_type == "S" { SqlValue::String("master".into()) } else { SqlValue::Null }),
                        SqlValue::String("us_english".into()),
                        SqlValue::Null,
                        SqlValue::I32(1),
                        SqlValue::Bool(p.principal_type == "R"),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "database_principals" => {
            let principals = engine.auth.sys_database_principals(db);
            let columns = vec![
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "type".into(), sql_type: SqlType::Char { len: 1 }, nullable: false },
                TypedColumn { name: "type_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
                TypedColumn { name: "default_schema_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "create_date".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "modify_date".into(), sql_type: SqlType::DateTime, nullable: false },
                TypedColumn { name: "owning_principal_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "sid".into(), sql_type: SqlType::VarBinary { max: Some(85) }, nullable: true },
                TypedColumn { name: "is_fixed_role".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "authentication_type".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "authentication_type_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: true },
                TypedColumn { name: "default_language_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                TypedColumn { name: "default_language_lcid".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "allow_encrypted_value_modifications".into(), sql_type: SqlType::Bit, nullable: false },
            ];
            let rows = principals
                .into_iter()
                .map(|p| {
                    let is_role = p.principal_type == "R";
                    let sid = if p.name.eq_ignore_ascii_case("dbo") {
                        SqlValue::Bytes(vec![0x01])
                    } else {
                        SqlValue::Bytes(p.name.as_bytes().to_vec())
                    };
                    vec![
                        SqlValue::String(p.name),
                        SqlValue::I32(p.principal_id),
                        SqlValue::String(p.principal_type.clone()),
                        SqlValue::String(p.type_desc),
                        p.default_schema_name.map(SqlValue::String).unwrap_or(SqlValue::Null),
                        SqlValue::datetime_micros(p.create_date.timestamp_micros()),
                        SqlValue::datetime_micros(p.modify_date.timestamp_micros()),
                        SqlValue::I32(1),
                        sid,
                        SqlValue::Bool(is_role),
                        SqlValue::I32(if is_role { 0 } else { 1 }),
                        SqlValue::String(if is_role { "NONE" } else { "INSTANCE" }.into()),
                        if is_role { SqlValue::Null } else { SqlValue::String("us_english".into()) },
                        if is_role { SqlValue::Null } else { SqlValue::I32(1033) },
                        SqlValue::Bool(false),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "configurations" => {
            let admin = engine.admin.lock().unwrap();
            // ADM: sys.configurations lista todas as opções (também as avançadas), como o SQL Server.
            let columns = vec![
                TypedColumn { name: "configuration_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "value".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "minimum".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "maximum".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "value_in_use".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "description".into(), sql_type: SqlType::NVarChar { max: Some(255) }, nullable: false },
                TypedColumn { name: "is_dynamic".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "is_advanced".into(), sql_type: SqlType::Bit, nullable: false },
            ];
            // configuration_id do SQL Server: o SMO (Server.Configuration.*) le cada opcao pelo id.
            let id_of = |name: &str| -> Option<i32> {
                Some(match name.to_ascii_lowercase().as_str() {
                    "recovery interval (min)" => 101,
                    "allow updates" => 102,
                    "user connections" => 103,
                    "locks" => 106,
                    "open objects" => 107,
                    "fill factor (%)" => 109,
                    "disallow results from triggers" => 114,
                    "nested triggers" => 115,
                    "server trigger recursion" => 116,
                    "remote access" => 117,
                    "default language" => 124,
                    "cross db ownership chaining" => 400,
                    "max worker threads" => 503,
                    "network packet size (b)" => 505,
                    "show advanced options" => 518,
                    "remote proc trans" => 542,
                    "c2 audit mode" => 544,
                    "index create memory (kb)" => 1505,
                    "clr strict security" => 1587,
                    "priority boost" => 1517,
                    "remote login timeout (s)" => 1519,
                    "remote query timeout (s)" => 1520,
                    "cursor threshold" => 1531,
                    "set working set size" => 1532,
                    "user options" => 1534,
                    "max text repl size (b)" => 1536,
                    "media retention" => 1537,
                    "cost threshold for parallelism" => 1538,
                    "max degree of parallelism" => 1539,
                    "min memory per query (kb)" => 1540,
                    "query wait (s)" => 1541,
                    "min server memory (mb)" => 1543,
                    "max server memory (mb)" => 1544,
                    "query governor cost limit" => 1545,
                    "lightweight pooling" => 1546,
                    "scan for startup procs" => 1547,
                    "precompute rank" => 1556,
                    "ph timeout (s)" => 1557,
                    "clr enabled" => 1562,
                    "default trace enabled" => 1568,
                    "blocked process threshold (s)" => 1569,
                    "in-doubt xact resolution" => 1570,
                    "remote admin connections" => 1576,
                    "common criteria compliance enabled" => 1577,
                    "backup compression default" => 1579,
                    "filestream access level" => 1580,
                    "optimize for ad hoc workloads" => 1581,
                    "access check cache bucket count" => 1582,
                    "access check cache quota" => 1583,
                    "backup checksum default" => 1584,
                    "contained database authentication" => 16393,
                    "agent xps" => 16384,
                    "database mail xps" => 16386,
                    "ole automation procedures" => 16388,
                    "xp_cmdshell" => 16390,
                    "ad hoc distributed queries" => 16391,
                    "affinity mask" => 1535,
                    "affinity64 mask" => 1549,
                    "affinity i/o mask" => 1550,
                    "affinity64 i/o mask" => 1551,
                    "default full-text language" => 1126,
                    "two digit year cutoff" => 1127,
                    "transform noise words" => 1555,
                    "smo and dmo xps" => 16387,
                    _ => return None,
                })
            };
            let typed_rows: Vec<Vec<SqlValue>> = admin
                .options()
                .iter()
                .enumerate()
                .map(|(idx, o)| {
                    vec![
                        SqlValue::I32(id_of(&o.name).unwrap_or((2000 + idx) as i32)),
                        SqlValue::String(o.name.clone()),
                        SqlValue::I64(o.config_value),
                        SqlValue::I64(o.minimum),
                        SqlValue::I64(o.maximum),
                        SqlValue::I64(o.run_value),
                        SqlValue::String(o.description.clone()),
                        SqlValue::Bool(o.is_dynamic),
                        SqlValue::Bool(o.is_advanced),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows: typed_rows })
        }
        "dm_os_sys_info" => {
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get() as i32)
                .unwrap_or(4);
            let columns = vec![
                TypedColumn { name: "cpu_count".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "hyperthread_ratio".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "physical_memory_kb".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "virtual_memory_kb".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "sqlserver_start_time".into(), sql_type: SqlType::DateTime, nullable: false }, // CAT: datetime (hora local após o deslocamento)
                TypedColumn { name: "cpu_ticks".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "ms_ticks".into(), sql_type: SqlType::BigInt, nullable: false },
                TypedColumn { name: "committed_kb".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "committed_target_kb".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "visible_target_kb".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "scheduler_count".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "max_workers_count".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "affinity_type".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "affinity_type_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
            ];
            let ms = engine.diag.health_snapshot().uptime_secs as i64 * 1000;
            let rows = vec![vec![
                SqlValue::I32(cpus),
                SqlValue::I32(1),
                SqlValue::I64(8 * 1024 * 1024),
                SqlValue::I64(16 * 1024 * 1024),
                SqlValue::datetime_micros(cassql_core::det::now_utc().timestamp_micros() - ms * 1000),
                SqlValue::I64(ms * 2_000_000),
                SqlValue::I64(ms),
                SqlValue::I32(1024 * 1024),
                SqlValue::I32(1024 * 1024),
                SqlValue::I32(1024 * 1024),
                SqlValue::I32(cpus),
                SqlValue::I32(512),
                // SQL Server: 1 = MANUAL, 2 = AUTO (o SMO trata 1 como afinidade manual).
                SqlValue::I32(if engine.process_affinity_manual() { 1 } else { 2 }),
                SqlValue::String(if engine.process_affinity_manual() { "MANUAL" } else { "AUTO" }.into()),
            ]];
            Some(ResultSet { columns, rows })
        }
        // SSMS Propriedades do Servidor > Processadores (SMO AffinityInfo): um no NUMA com todas as CPUs.
        "dm_os_memory_nodes" => {
            let int = |n: &str| TypedColumn { name: n.into(), sql_type: SqlType::Int, nullable: false };
            let big = |n: &str| TypedColumn { name: n.into(), sql_type: SqlType::BigInt, nullable: false };
            let columns = vec![int("memory_node_id"), big("virtual_address_space_reserved_kb"), big("virtual_address_space_committed_kb"), big("locked_page_allocations_kb"), big("pages_kb"), big("shared_memory_reserved_kb"), big("shared_memory_committed_kb"), int("processor_group"), big("foreign_committed_kb"), big("target_kb")];
            let mut row = vec![SqlValue::I32(0)];
            row.extend((0..6).map(|_| SqlValue::I64(0)));
            row.extend([SqlValue::I32(0), SqlValue::I64(0), SqlValue::I64(8 * 1024 * 1024)]);
            Some(ResultSet { columns, rows: vec![row] })
        }
        "dm_os_nodes" => {
            let cpus = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4).min(64);
            let all = if cpus >= 64 { -1i64 } else { ((1u64 << cpus) - 1) as i64 };
            let manual = engine.admin.lock().unwrap().process_affinity_mask() as i64;
            let mask = if manual != 0 { manual & all } else { all };
            let int = |n: &str| TypedColumn { name: n.into(), sql_type: SqlType::Int, nullable: false };
            let big = |n: &str| TypedColumn { name: n.into(), sql_type: SqlType::BigInt, nullable: false };
            let columns = vec![
                int("node_id"),
                TypedColumn { name: "node_state_desc".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: false },
                int("memory_node_id"), big("cpu_affinity_mask"), int("online_scheduler_count"), int("idle_scheduler_count"),
                int("active_worker_count"), int("avg_load_balance"), big("online_scheduler_mask"), int("processor_group"), int("cpu_count"),
            ];
            // cpu_affinity_mask = CPUs do no (SMO "CpuIds"); online_scheduler_mask = CPUs em uso ("CpuAffinityMask")
            let rows = vec![vec![
                SqlValue::I32(0), SqlValue::String("ONLINE".into()), SqlValue::I32(0), SqlValue::I64(all), SqlValue::I32(cpus as i32),
                SqlValue::I32(cpus as i32), SqlValue::I32(1), SqlValue::I32(0), SqlValue::I64(mask), SqlValue::I32(0), SqlValue::I32(cpus as i32),
            ]];
            Some(ResultSet { columns, rows })
        }
        "dm_os_host_info" => {
            let columns = vec![
                TypedColumn { name: "host_platform".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: false },
                TypedColumn { name: "host_distribution".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: false },
                TypedColumn { name: "host_release".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: false },
                TypedColumn { name: "host_service_pack_level".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: false },
                TypedColumn { name: "host_sku".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "os_language_version".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "host_architecture".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: false },
            ];
            let rows = vec![vec![
                SqlValue::String(std::env::consts::OS.to_string()),
                SqlValue::String(format!("casSQL ({})", std::env::consts::OS)),
                SqlValue::String(env!("CARGO_PKG_VERSION").to_string()),
                SqlValue::String(String::new()),
                SqlValue::I32(0),
                SqlValue::I32(1033),
                SqlValue::String(std::env::consts::ARCH.to_string()),
            ]];
            Some(ResultSet { columns, rows })
        }
        "syslogins" => {
            let columns = vec![
                TypedColumn { name: "sid".into(), sql_type: SqlType::VarBinary { max: Some(85) }, nullable: false },
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "dbname".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "language".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "denylogin".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "hasaccess".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "sysadmin".into(), sql_type: SqlType::Int, nullable: false },
            ];
            let rows = engine
                .auth
                .list_logins()
                .into_iter()
                .map(|l| {
                    let is_sa = l.server_roles.iter().any(|r| r.eq_ignore_ascii_case("sysadmin"));
                    vec![
                        SqlValue::Bytes(if l.name.eq_ignore_ascii_case("sa") { vec![0x01] } else { l.name.as_bytes().to_vec() }),
                        SqlValue::String(l.name),
                        SqlValue::String(l.default_database),
                        SqlValue::String("us_english".into()),
                        SqlValue::I32(if l.is_disabled { 1 } else { 0 }),
                        SqlValue::I32(if l.is_disabled { 0 } else { 1 }),
                        SqlValue::I32(if is_sa { 1 } else { 0 }),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "sql_logins" => {
            let columns = vec![
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "sid".into(), sql_type: SqlType::VarBinary { max: Some(85) }, nullable: false },
                TypedColumn { name: "type".into(), sql_type: SqlType::Char { len: 1 }, nullable: false },
                TypedColumn { name: "type_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
                TypedColumn { name: "is_disabled".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "create_date".into(), sql_type: SqlType::NVarChar { max: Some(64) }, nullable: false },
                TypedColumn { name: "modify_date".into(), sql_type: SqlType::NVarChar { max: Some(64) }, nullable: false },
                TypedColumn { name: "default_database_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "default_language_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "is_policy_checked".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "is_expiration_checked".into(), sql_type: SqlType::Bit, nullable: false },
                TypedColumn { name: "password_hash".into(), sql_type: SqlType::VarBinary { max: Some(256) }, nullable: true },
            ];
            let rows = engine
                .auth
                .list_logins()
                .into_iter()
                .filter(|login| !login.entra_login)
                .map(|l| {
                    let sid = if l.name.eq_ignore_ascii_case("sa") {
                        vec![0x01]
                    } else {
                        l.name.as_bytes().to_vec()
                    };
                    vec![
                        SqlValue::String(l.name),
                        SqlValue::I32(l.principal_id),
                        SqlValue::Bytes(sid),
                        SqlValue::String("S".into()),
                        SqlValue::String("SQL_LOGIN".into()),
                        SqlValue::Bool(l.is_disabled),
                        SqlValue::String(l.created_at.format("%Y-%m-%d %H:%M:%S").to_string()),
                        SqlValue::String(l.modified_at.format("%Y-%m-%d %H:%M:%S").to_string()),
                        SqlValue::String(l.default_database),
                        SqlValue::String("us_english".into()),
                        SqlValue::Bool(l.check_policy),
                        SqlValue::Bool(false),
                        SqlValue::Null,
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "server_permissions" | "database_permissions" => {
            let columns = vec![
                TypedColumn { name: "class".into(), sql_type: SqlType::TinyInt, nullable: false },
                TypedColumn { name: "class_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
                TypedColumn { name: "major_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "minor_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "grantee_principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "grantor_principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "type".into(), sql_type: SqlType::Char { len: 4 }, nullable: false },
                TypedColumn { name: "permission_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "state".into(), sql_type: SqlType::Char { len: 1 }, nullable: false },
                TypedColumn { name: "state_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: false },
            ];
            let rows = vec![vec![
                SqlValue::I8(0),
                SqlValue::String(if lower == "server_permissions" { "SERVER" } else { "DATABASE" }.into()),
                SqlValue::I32(0),
                SqlValue::I32(0),
                SqlValue::I32(1),
                SqlValue::I32(1),
                SqlValue::String(if lower == "server_permissions" { "COSQ" } else { "CO  " }.into()),
                SqlValue::String(if lower == "server_permissions" { "CONNECT SQL" } else { "CONNECT" }.into()),
                SqlValue::String("G".into()),
                SqlValue::String("GRANT".into()),
            ]];
            Some(ResultSet { columns, rows })
        }
        "server_role_members" => {
            let columns = vec![
                TypedColumn { name: "role_principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "member_principal_id".into(), sql_type: SqlType::Int, nullable: false },
            ];
            let rows = vec![vec![SqlValue::I32(3), SqlValue::I32(1)]];
            Some(ResultSet { columns, rows })
        }
        "database_role_members" => {
            let columns = vec![
                TypedColumn { name: "role_principal_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "member_principal_id".into(), sql_type: SqlType::Int, nullable: false },
            ];
            let rows = vec![vec![SqlValue::I32(16384), SqlValue::I32(1)]];
            Some(ResultSet { columns, rows })
        }
        "credentials" => Some(ResultSet {
            columns: vec![
                TypedColumn { name: "credential_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "credential_identity".into(), sql_type: SqlType::NVarChar { max: Some(4000) }, nullable: true },
                TypedColumn { name: "create_date".into(), sql_type: SqlType::NVarChar { max: Some(64) }, nullable: false },
                TypedColumn { name: "modify_date".into(), sql_type: SqlType::NVarChar { max: Some(64) }, nullable: false },
            ],
            rows: Vec::new(),
        }),
        "certificates" => Some(ResultSet {
            columns: vec![
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "certificate_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "principal_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "subject".into(), sql_type: SqlType::NVarChar { max: Some(4000) }, nullable: true },
            ],
            rows: Vec::new(),
        }),
        "symmetric_keys" => Some(ResultSet {
            columns: vec![
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "principal_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "symmetric_key_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "key_length".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "algorithm_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: true },
            ],
            rows: Vec::new(),
        }),
        "asymmetric_keys" => Some(ResultSet {
            columns: vec![
                TypedColumn { name: "name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "principal_id".into(), sql_type: SqlType::Int, nullable: true },
                TypedColumn { name: "asymmetric_key_id".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "key_length".into(), sql_type: SqlType::Int, nullable: false },
                TypedColumn { name: "algorithm_desc".into(), sql_type: SqlType::NVarChar { max: Some(60) }, nullable: true },
            ],
            rows: Vec::new(),
        }),
        "sysprocesses" => {
            let sessions = engine.diag.list_sessions();
            let tc = |n: &str, t: SqlType| TypedColumn { name: n.into(), sql_type: t, nullable: true };
            let nv = |n: &str, m: usize| tc(n, SqlType::NVarChar { max: Some(m) });
            let columns = vec![
                tc("spid", SqlType::SmallInt),
                tc("kpid", SqlType::SmallInt),
                tc("blocked", SqlType::SmallInt),
                tc("waittype", SqlType::VarBinary { max: Some(2) }),
                tc("waittime", SqlType::BigInt),
                nv("lastwaittype", 32),
                nv("waitresource", 256),
                tc("dbid", SqlType::SmallInt),
                tc("uid", SqlType::SmallInt),
                tc("cpu", SqlType::Int),
                tc("physical_io", SqlType::BigInt),
                tc("memusage", SqlType::Int),
                tc("login_time", SqlType::DateTime),
                tc("last_batch", SqlType::DateTime),
                tc("ecid", SqlType::SmallInt),
                tc("open_tran", SqlType::SmallInt),
                nv("status", 30),
                tc("sid", SqlType::VarBinary { max: Some(86) }),
                nv("hostname", 128),
                nv("program_name", 128),
                nv("hostprocess", 10),
                nv("cmd", 16),
                nv("nt_domain", 128),
                nv("nt_username", 128),
                nv("net_address", 48),
                nv("net_library", 12),
                nv("loginame", 128),
                tc("context_info", SqlType::VarBinary { max: Some(128) }),
                tc("sql_handle", SqlType::VarBinary { max: Some(64) }),
                tc("stmt_start", SqlType::Int),
                tc("stmt_end", SqlType::Int),
                tc("request_id", SqlType::Int),
            ];
            let cur_spid = session.session_id as i32;
            let mut sessions = sessions;
            if !sessions.iter().any(|s| s.session_id == cur_spid) {
                let now = Utc::now();
                sessions.push(SessionInfo {
                    session_id: cur_spid,
                    login_name: session.login_name.clone(),
                    host_name: session.host_name.clone(),
                    program_name: session.app_name.clone(),
                    database_name: session.current_db.clone(),
                    status: "running".to_string(),
                    login_time: now,
                    last_request_start: now,
                    reads: 0,
                    writes: 0,
                    cpu_time_ms: 0,
                    client_addr: "127.0.0.1".to_string(),
                });
                sessions.sort_by_key(|s| s.session_id);
            }
            let rows = sessions
                .into_iter()
                .map(|s| {
                    let db_id = resolve_db_id(engine, &s.database_name);
                    let is_cur = s.session_id == cur_spid;
                    vec![
                        SqlValue::I16(s.session_id as i16),
                        SqlValue::I16(0),
                        SqlValue::I16(0),
                        SqlValue::Bytes(vec![0, 0]),
                        SqlValue::I64(0),
                        SqlValue::String(String::new()),
                        SqlValue::String(String::new()),
                        SqlValue::I16(db_id),
                        SqlValue::I16(1),
                        SqlValue::I32(s.cpu_time_ms.min(i32::MAX as u64) as i32),
                        SqlValue::I64((s.reads + s.writes) as i64),
                        SqlValue::I32(2),
                        SqlValue::datetime_micros(s.login_time.timestamp_micros()),
                        SqlValue::datetime_micros(s.last_request_start.timestamp_micros()),
                        SqlValue::I16(0),
                        SqlValue::I16(if is_cur { session.trancount as i16 } else { 0 }),
                        SqlValue::String(s.status),
                        SqlValue::Bytes(login_sid_bytes(engine, &s.login_name)),
                        SqlValue::String(s.host_name),
                        SqlValue::String(s.program_name),
                        SqlValue::String(std::process::id().to_string()),
                        SqlValue::String("AWAITING COMMAND".into()),
                        SqlValue::String(String::new()),
                        SqlValue::String(String::new()),
                        engine.diag.connection(s.session_id).map_or(SqlValue::Null, |c| {
                            if c.client_net_address.is_empty() { SqlValue::Null } else { SqlValue::String(c.client_net_address) }
                        }),
                        SqlValue::String("TCP/IP".into()),
                        SqlValue::String(s.login_name),
                        SqlValue::Bytes(vec![0; 128]),
                        SqlValue::Bytes(vec![0; 20]),
                        SqlValue::I32(0),
                        SqlValue::I32(0),
                        SqlValue::I32(0),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        _ => None,
    }
}

pub fn string_table_to_result_set(cols: Vec<String>, rows: Vec<Vec<String>>) -> ResultSet {
    let columns = cols
        .into_iter()
        .map(|name| TypedColumn {
            name,
            sql_type: SqlType::NVarChar { max: None },
            nullable: true,
        })
        .collect();
    let typed_rows = rows
        .into_iter()
        .map(|r| {
            r.into_iter()
                .map(|cell| {
                    if cell == "NULL" {
                        SqlValue::Null
                    } else {
                        SqlValue::String(cell)
                    }
                })
                .collect()
        })
        .collect();
    ResultSet {
        columns,
        rows: typed_rows,
    }
}

// ============================================================================
// Core SELECT pipeline: FROM -> WHERE -> GROUP BY/HAVING -> WINDOW -> PROJECT
//                       -> DISTINCT -> ORDER BY -> TOP / OFFSET-FETCH
// ============================================================================

/// Colunas de uma view simples, sem ler linha nenhuma: a tabela entra vazia. `None`: outra forma de consulta. O FROM é montado
/// antes do WHERE, e a agregação sem GROUP BY gera uma linha: nelas `WHERE 1 = 0` não impede que o corpo seja avaliado.
pub(crate) fn simple_view_columns(engine: &Engine, session: &mut SessionState, q: &Query) -> CasResult<Option<ResultSet>> {
    let Some((sel, base)) = simple_view(q) else { return Ok(None) };
    let known = crate::clr::aggregate_names(engine);
    let aggregate = sel.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. }
        if expr_contains_aggregate(expr, &|name| is_query_aggregate(name, &session.current_db, &known))));
    if aggregate || !q.order_by.is_empty() || q.offset_fetch.is_some() {
        return Ok(None);
    }
    let meta = {
        let cat = engine.catalog.lock().unwrap();
        let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, base);
        cat.get_table_in_db(&db, &schema, &name).cloned()
    };
    let Some(meta) = meta else { return Ok(None) };
    let mut sel = sel.clone();
    sel.where_clause = None;
    if let TableFactor::Table { name, alias, .. } = &mut sel.from[0].relation {
        alias.get_or_insert_with(|| TableAlias { name: name.name().to_string(), columns: Vec::new() });
        *name = ObjectName::single("#~view");
    }
    session.temp_tables.insert("#~view".into(), (meta, Vec::new()));
    let result = execute_select(engine, session, &sel, &CteMap::new(), None, &[], None);
    session.temp_tables.remove("#~view");
    result.map(Some)
}

/// View de uma tabela só, sem DISTINCT, TOP, GROUP BY, HAVING nem CTE: o SELECT e o nome no FROM.
pub(crate) fn simple_view(q: &Query) -> Option<(&Select, &ObjectName)> {
    let SetExpr::Select(sel) = &q.body else { return None };
    let simple = !sel.distinct
        && sel.top.is_none()
        && sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.from.len() == 1
        && sel.from[0].joins.is_empty()
        && q.ctes.is_empty();
    match &sel.from.first()?.relation {
        TableFactor::Table { name, .. } if simple => Some((sel, name)),
        _ => None,
    }
}

fn execute_select(
    engine: &Engine,
    session: &mut SessionState,
    sel: &Select,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
    order_by: &[OrderByExpr],
    offset_fetch: Option<&cassql_sql_parser::OffsetFetch>,
) -> CasResult<ResultSet> {
    let known = crate::clr::aggregate_names(engine);
    let db = session.current_db.clone();
    let is_aggregate = |name: &ObjectName| is_query_aggregate(name, &db, &known);
    let queue = match (&sel.top, sel.from.as_slice()) {
        (Some(top), [from]) if !top.percent && !top.with_ties && from.joins.is_empty()
            && matches!(&from.relation, TableFactor::Table { hints, .. } if has_hint(hints, "READPAST"))
            && offset_fetch.is_none() && !sel.distinct && sel.group_by.is_empty() && sel.having.is_none()
            && !sel.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. } if expr_contains_aggregate(expr, &is_aggregate)))
            && session.current_txn.is_some() && !cassql_core::det::is_active() => {
            crate::eval_top_limit(engine, session, Some(top), ctes)?.map(|limit| QueueRead { order_by, limit })
        }
        _ => None,
    };
    let base = eval_from_with_reservation(
        engine,
        session,
        &sel.from,
        sel.where_clause.as_ref(),
        ctes,
        outer_row,
        queue,
    )?;

    // Determine whether aggregation is required
    let needs_agg = !sel.group_by.is_empty()
        || sel.having.is_some()
        || sel.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => expr_contains_aggregate(expr, &is_aggregate),
            _ => false,
        })
        || order_by.iter().any(|o| expr_contains_aggregate(&o.expr, &is_aggregate));

    if needs_agg && !sel.projection.iter().any(|i| matches!(i, SelectItem::VarAssign { .. })) {
        let mut group_exprs: Vec<&Expr> = Vec::new();
        for g in &sel.group_by {
            match g {
                GroupByExpr::Expr(e) => group_exprs.push(e),
                GroupByExpr::Rollup(v) | GroupByExpr::Cube(v) => group_exprs.extend(v.iter()),
                GroupByExpr::GroupingSets(sets) => group_exprs.extend(sets.iter().flatten()),
            }
        }
        let context = RowContext { columns: base.bindings.clone(), values: Vec::new(), outer: outer_row };
        for expr in &group_exprs {
            crate::eval::check_udt_order(crate::eval::udt_expr_type(engine, session, &context, expr)?.as_ref(), "GROUP BY")?;
        }
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                if let Some(col) = ungrouped_column(expr, &group_exprs, &base.bindings, &is_aggregate) {
                    return Err(CasError::Sql {
                        number: 8120,
                        message: format!(
                            "Column '{}' is invalid in the select list because it is not contained in either an aggregate function or the GROUP BY clause.",
                            col
                        ),
                    });
                }
            }
        }
    }

    // Produce `(row_values, overrides_map)` stream after GROUP BY / HAVING (or pass-through)
    type StageRow = (Vec<SqlValue>, HashMap<String, SqlValue>);
    type StageData = (Vec<ColumnBinding>, Vec<TypedColumn>, Vec<StageRow>);
    let hidden = &base.hidden;
    let (stage_bindings, stage_typed, mut stage_rows): StageData = if needs_agg {
        exec_aggregation(engine, session, sel, &base, ctes, outer_row, order_by, &is_aggregate)?
    } else {
        let rows = base
            .rows
            .into_iter()
            .map(|r| (r, HashMap::new()))
            .collect();
        (base.bindings, base.typed_cols, rows)
    };

    // Compute Window Functions OVER (...) across the post-GROUP/HAVING rows
    let mut window_exprs = Vec::new();
    for item in &sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            collect_window_exprs(expr, &mut window_exprs);
        }
    }
    for ob in order_by {
        collect_window_exprs(&ob.expr, &mut window_exprs);
    }

    if !window_exprs.is_empty() {
        for expr in &window_exprs {
            if let Expr::Function { name, .. } = expr {
                if name.parts.len() >= 2 && is_aggregate(name) { crate::clr::reject_over()?; }
            }
        }
        eval_window_functions(
            engine,
            session,
            &stage_bindings,
            &mut stage_rows,
            &window_exprs,
            ctes,
            outer_row,
        )?;
        // `PRODUCT(money) OVER (..)` dentro de expressão também é `money` (8115 no estouro; R15-B)
        for w in &window_exprs {
            if let Expr::Function { name, over: Some(_), args, .. } = w {
                let money = name.parts.len() == 1
                    && name.name().eq_ignore_ascii_case("PRODUCT")
                    && matches!(args.first(), Some(FunctionArg::Expr(a)) if matches!(infer_known_col_type(a, &stage_bindings, &stage_typed), Some(SqlType::Money | SqlType::SmallMoney)));
                if money {
                    let k = expr_key(w);
                    for (_, ovr) in stage_rows.iter_mut() {
                        if let Some(v) = ovr.get_mut(&k).filter(|v| !v.is_null()) {
                            *v = cassql_types::cast(v, &SqlType::Money)?;
                        }
                    }
                }
            }
        }
        // QRY: sem ORDER BY externo o SQL Server devolve as linhas na ordem da janela (particao, ordem).
        if order_by.is_empty() {
            let spec = window_exprs.iter().find_map(|w| match w {
                Expr::Function { over: Some(s), .. } if !s.order_by.is_empty() => Some(s),
                _ => None,
            });
            if let Some(spec) = spec {
                let mut exprs: Vec<&Expr> = spec.partition_by.iter().collect();
                exprs.extend(spec.order_by.iter().map(|o| &o.expr));
                let mut dirs: Vec<(bool, Collation)> = spec.partition_by.iter().map(|_| (true, session.collation)).collect();
                dirs.extend(order_dirs(&spec.order_by, session.collation));
                let mut keyed: Vec<(Vec<SqlValue>, StageRow)> = Vec::with_capacity(stage_rows.len());
                for (vals, ovr) in std::mem::take(&mut stage_rows) {
                    let rctx = RowContext {
                        columns: stage_bindings.clone(),
                        values: vals.clone(),
                        outer: outer_row,
                    };
                    let mut keys = Vec::with_capacity(exprs.len());
                    for e in &exprs {
                        keys.push(eval_expr(engine, session, e, &rctx, ctes, Some(&ovr))?);
                    }
                    keyed.push((keys, (vals, ovr)));
                }
                keyed.sort_by(|(ka, _), (kb, _)| compare_order_keys(ka, kb, &dirs));
                stage_rows = keyed.into_iter().map(|(_, r)| r).collect();
            }
        }
    }

    // Build projection column definitions & evaluate each row
    let mut proj_names: Vec<String> = Vec::new();
    let mut proj_types: Vec<Option<SqlType>> = Vec::new();
    let mut proj_nullables: Vec<bool> = Vec::new();

    #[derive(Clone)]
    enum ProjSpec {
        DirectCol(usize),
        Expr(Expr),
    }
    let mut proj_specs: Vec<ProjSpec> = Vec::new();

    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => {
                for (i, tc) in stage_typed.iter().enumerate() {
                    if hidden.contains(&i) { continue; }
                    proj_names.push(tc.name.clone());
                    proj_types.push(Some(tc.sql_type.clone()));
                    proj_nullables.push(tc.nullable);
                    proj_specs.push(ProjSpec::DirectCol(i));
                }
            }
            SelectItem::QualifiedWildcard(parts) => {
                let target = parts.last().map(|s| s.as_str()).unwrap_or("");
                let mut found_any = false;
                for (i, b) in stage_bindings.iter().enumerate() {
                    if b.table_alias
                        .as_deref()
                        .map(|a| a.eq_ignore_ascii_case(target))
                        .unwrap_or(false)
                    {
                        found_any = true;
                        if hidden.contains(&i) { continue; }
                        let tc = &stage_typed[i];
                        proj_names.push(tc.name.clone());
                        proj_types.push(Some(tc.sql_type.clone()));
                        proj_nullables.push(tc.nullable);
                        proj_specs.push(ProjSpec::DirectCol(i));
                    }
                }
                if !found_any {
                    return Err(CasError::Sql {
                        number: 4104,
                        message: format!(
                            "The multi-part identifier \"{}.*\" could not be bound.",
                            parts.join(".")
                        ),
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                let col_name = alias
                    .clone()
                    .unwrap_or_else(|| infer_expr_column_name(expr));
                let context = RowContext { columns: stage_bindings.clone(), values: Vec::new(), outer: outer_row };
                let member_type = crate::eval::udt_projection(engine, session, &context, expr)?.map(|(_, op, name, _, ty)| {
                    let member = crate::clr::udt_member(engine, session, &ty, op, name)?;
                    Ok::<_, CasError>(if member.result.1 { SqlType::ClrUdt(Box::new(ty)) } else { crate::clr::member_sql_type(member.result.0) })
                }).transpose()?;
                let result_type = if matches!(expr, Expr::Case { .. } | Expr::Subquery(_))
                    || matches!(expr, Expr::Function { name, .. } if name.parts.len() == 1) {
                    crate::eval::udt_expr_type(engine, session, &context, expr)?.map(|ty| SqlType::ClrUdt(Box::new(ty)))
                } else { None };
                let known_type = member_type.or(result_type).or_else(|| match expr {
                    Expr::Cast { data_type: cassql_sql_parser::DataType::Custom(name), .. }
                    | Expr::Convert { data_type: cassql_sql_parser::DataType::Custom(name), .. } =>
                        crate::clr::find_udt(engine, &session.current_db, name).map(|ty| SqlType::ClrUdt(Box::new(ty))),
                    _ => None,
                }).or_else(|| infer_known_col_type(expr, &stage_bindings, &stage_typed)).or_else(|| match expr {
                    Expr::Function { name, over: None, .. } if name.parts.len() >= 2 => {
                        let db = name.database().unwrap_or(&session.current_db);
                        let schema = name.schema().unwrap_or("dbo");
                        let function = engine.catalog.lock().unwrap().get_function_in_db(db, schema, name.name()).cloned();
                        if let Some(f) = function.filter(|f| f.kind == cassql_catalog::FunctionKind::Scalar) {
                            crate::clr::find_named_udt(engine, db, &f.return_type).map(|ty| SqlType::ClrUdt(Box::new(ty)))
                                .or_else(|| f.external.is_some().then(|| crate::eval::parse_sql_type_str(&f.return_type)))
                        } else {
                            let aggregate = crate::clr::find_aggregate(engine, session, name)?;
                            Some(crate::clr::find_named_udt(engine, db, &aggregate.return_type).map_or_else(
                                || crate::eval::parse_sql_type_str(&aggregate.return_type), |ty| SqlType::ClrUdt(Box::new(ty))))
                        }
                    }
                    Expr::Variable(v) => crate::procedural::declared_var_type(&session.variables, v),
                    _ => None,
                });
                proj_names.push(col_name);
                proj_types.push(known_type);
                proj_nullables.push(true);
                proj_specs.push(ProjSpec::Expr(expr.clone()));
            }
            SelectItem::VarAssign { expr, variable, .. } => {
                proj_names.push(variable.clone());
                proj_types.push(None);
                proj_nullables.push(true);
                proj_specs.push(ProjSpec::Expr(expr.clone()));
            }
        }
    }

    // `ISNULL(x, y)` com `x` decimal/money/inteiro de tipo conhecido: o resultado é convertido ao tipo de `x` (ver abaixo).
    // Só quando o tipo do projetado é o do próprio 1º argumento: o ramo "nvarchar(max) -> tipo do 2º" de catálogo fica fora.
    let isnull_to: Vec<Option<SqlType>> = proj_specs
        .iter()
        .zip(&proj_types)
        .map(|(s, t)| match (s, t) {
            (ProjSpec::Expr(Expr::Function { name, over: None, args, .. }), Some(t))
                if name.parts.len() == 1
                    && name.name().eq_ignore_ascii_case("ISNULL")
                    && matches!(
                        t,
                        SqlType::Decimal { .. }
                            | SqlType::Numeric { .. }
                            | SqlType::Money
                            | SqlType::SmallMoney
                            | SqlType::TinyInt
                            | SqlType::SmallInt
                            | SqlType::Int
                            | SqlType::BigInt
                    )
                    && matches!(args.first(), Some(FunctionArg::Expr(a)) if infer_known_col_type(a, &stage_bindings, &stage_typed).as_ref() == Some(t)) =>
            {
                Some(t.clone())
            }
            // `PRODUCT(money)` é anunciado `money` (documentação), mas o produto sai em decimal: sem a conversão o encoder TDS
            // dava a volta acima de 9,2e14 (`1e20` chegava como `200376420520689.6640`) e o `SELECT INTO` gravava a coluna `money`
            // com um valor fora da faixa. Convertido, o estouro dá 8115, como no SQL Server.
            (ProjSpec::Expr(Expr::Function { name, .. }), Some(t @ (SqlType::Money | SqlType::SmallMoney)))
                if name.parts.len() == 1 && name.name().eq_ignore_ascii_case("PRODUCT") =>
            {
                Some(t.clone())
            }
            _ => None,
        })
        .collect();

    // Evaluate projection for every row, keeping base row + overrides for ORDER BY resolution
    struct ProjectedRow {
        projected: Vec<SqlValue>,
        base_vals: Vec<SqlValue>,
        overrides: HashMap<String, SqlValue>,
    }

    if stage_rows.len() > 1 && sel.projection.iter().all(|item| !matches!(item, SelectItem::VarAssign { .. })) {
        for spec in &proj_specs {
            if let ProjSpec::Expr(expr) = spec {
                for block in stage_rows.chunks_mut(cassql_platform::clr_host::CLR_BLOCK) {
                    crate::eval::batch_udt_projection(engine, session, expr, &stage_bindings, block, ctes, outer_row)?;
                }
            }
        }
        let mut expressions = proj_specs.iter().filter_map(|spec| match spec { ProjSpec::Expr(expr) => Some(expr), _ => None });
        if let Some((expression, call, function)) = expressions.next().filter(|_| expressions.next().is_none())
            .and_then(|expr| crate::clr::projection_batch_function(engine, session, expr).map(|(call, function)| (expr, call, function))) {
            let key = expr_key(call);
            let expression_key = expr_key(expression);
            for block in stage_rows.chunks_mut(cassql_platform::clr_host::CLR_BLOCK) {
                if block.iter().any(|(_, overrides)| overrides.contains_key(&key)) { continue; }
                let (values, error) = crate::clr::batch_values(engine, session, (call, &function), &stage_bindings,
                    block.iter().map(|(row, overrides)| (row, Some(overrides))), ctes, outer_row)?;
                for ((row, overrides), value) in block.iter_mut().zip(values) {
                    overrides.insert(key.clone(), value);
                    if expression_key != key {
                        let ctx = RowContext { columns: stage_bindings.clone(), values: row.clone(), outer: outer_row };
                        let value = eval_expr(engine, session, expression, &ctx, ctes, Some(overrides))?;
                        overrides.insert(expression_key.clone(), value);
                    }
                }
                if let Some(error) = error { return Err(error); }
            }
        }
    }
    let mut projected_rows: Vec<ProjectedRow> = Vec::with_capacity(stage_rows.len());
    let local = cassql_core::det::is_local_query();
    for (position, (row_vals, overrides)) in stage_rows.into_iter().enumerate() {
        if local && position.is_multiple_of(1024) { crate::ensure_not_interrupted(engine, session)?; }
        let rctx = RowContext {
            columns: stage_bindings.clone(),
            values: row_vals.clone(),
            outer: outer_row,
        };
        let mut out_vals = Vec::with_capacity(proj_specs.len());
        for (spec_idx, spec) in proj_specs.iter().enumerate() {
            let v = match spec {
                ProjSpec::DirectCol(idx) => row_vals.get(*idx).cloned().unwrap_or(SqlValue::Null),
                ProjSpec::Expr(e) => {
                    let ev = eval_expr(engine, session, e, &rctx, ctes, Some(&overrides))?;
                    // ISNULL converte o 2º argumento ao tipo do 1º, como o SQL Server: arredonda à escala e dá 8115 se
                    // a parte inteira não couber (antes o encoder TDS cortava a magnitude e o valor chegava errado ao
                    // cliente, ou era gravado errado por SELECT INTO).
                    let ev = match (&isnull_to[spec_idx], &ev) {
                        (
                            Some(t),
                            SqlValue::Decimal { .. }
                            | SqlValue::I8(_)
                            | SqlValue::I16(_)
                            | SqlValue::I32(_)
                            | SqlValue::I64(_)
                            | SqlValue::F32(_)
                            | SqlValue::F64(_)
                            | SqlValue::String(_),
                        ) => cassql_types::cast(&ev, t)?,
                        _ => ev,
                    };
                    // ISNULL(bit_col, 0) is typed bit: coerce the integer fallback so TDS rows match the column type.
                    match (&ev, proj_types.get(spec_idx)) {
                        (SqlValue::I32(n), Some(Some(SqlType::Bit))) => SqlValue::Bool(*n != 0),
                        _ => ev,
                    }
                }
            };
            out_vals.push(v);
        }
        projected_rows.push(ProjectedRow {
            projected: out_vals,
            base_vals: row_vals,
            overrides,
        });
    }

    // DISTINCT
    let collation = session.collation;
    if sel.distinct {
        for ty in proj_types.iter().flatten().filter_map(clr_binding) {
            crate::eval::check_udt_order(Some(&ty), "DISTINCT")?;
        }
        let mut seen = HashSet::new();
        let colls: Vec<Collation> = proj_specs
            .iter()
            .map(|s| match s {
                ProjSpec::Expr(e) => expr_group_collation(e, collation),
                _ => collation,
            })
            .collect();
        projected_rows.retain(|pr| seen.insert(sql_value_group_key_multi(&pr.projected, &colls, collation)));
    }

    // ORDER BY (supports aliases, ordinals, base columns, aggregates, and window exprs)
    let mut sort_keys_for_ties: Vec<Vec<SqlValue>> = Vec::new();
    if !order_by.is_empty() {
        let columns = proj_names.iter().zip(&proj_types).filter(|(name, _)| !name.is_empty())
            .map(|(name, ty)| ColumnBinding { table_alias: None, column_name: name.clone(),
                unicode: ty.as_ref().map_or(UnicodeText::None, unicode_sql_type), exact: ty.as_ref().and_then(exact_sql_type), clr_type: ty.as_ref().and_then(clr_binding) })
            .chain(stage_bindings.iter().cloned()).collect();
        let context = RowContext { columns, values: Vec::new(), outer: outer_row };
        for ob in order_by {
            let ty = if let Expr::Literal(Literal::Int(ordinal)) = ob.expr {
                usize::try_from(ordinal).ok().and_then(|n| n.checked_sub(1)).and_then(|i| proj_types.get(i))
                    .and_then(Option::as_ref).and_then(clr_binding)
            } else { crate::eval::udt_expr_type(engine, session, &context, &ob.expr)?.map(Arc::new) };
            crate::eval::check_udt_order(ty.as_deref(), "ORDER BY")?;
        }
        let mut keyed: Vec<(Vec<SqlValue>, ProjectedRow)> = Vec::with_capacity(projected_rows.len());
        for pr in projected_rows {
            // Build combined RowContext: projected aliases first (unqualified), then base bindings
            let mut order_bindings = Vec::with_capacity(proj_names.len() + stage_bindings.len());
            let mut order_values = Vec::with_capacity(pr.projected.len() + pr.base_vals.len());
            for ((name, val), ty) in proj_names.iter().zip(pr.projected.iter()).zip(&proj_types) {
                if !name.is_empty() {
                    order_bindings.push(ColumnBinding {
                        table_alias: None,
                        column_name: name.clone(),
                        unicode: ty.as_ref().map_or(UnicodeText::None, unicode_sql_type), exact: ty.as_ref().and_then(exact_sql_type), clr_type: ty.as_ref().and_then(clr_binding),
                    });
                    order_values.push(val.clone());
                }
            }
            order_bindings.extend(stage_bindings.iter().cloned());
            order_values.extend(pr.base_vals.iter().cloned());
            let octx = RowContext {
                columns: order_bindings,
                values: order_values,
                outer: outer_row,
            };

            let mut keys = Vec::with_capacity(order_by.len());
            for ob in order_by {
                let kv = if let Expr::Literal(Literal::Int(ord)) = ob.expr {
                    let idx = (ord - 1) as usize;
                    if ord >= 1 && idx < pr.projected.len() {
                        pr.projected[idx].clone()
                    } else {
                        return Err(CasError::Sql {
                            number: 108,
                            message: format!(
                                "The ORDER BY position number {} is out of range of the number of items in the select list.",
                                ord
                            ),
                        });
                    }
                } else {
                    eval_expr(engine, session, &ob.expr, &octx, ctes, Some(&pr.overrides))?
                };
                keys.push(kv);
            }
            keyed.push((keys, pr));
        }

        let dirs: Vec<(bool, Collation)> = order_dirs(order_by, collation);
        keyed.sort_by(|(ka, _), (kb, _)| compare_order_keys(ka, kb, &dirs));

        projected_rows = Vec::with_capacity(keyed.len());
        for (k, pr) in keyed {
            sort_keys_for_ties.push(k);
            projected_rows.push(pr);
        }
    }

    // TOP (n) [PERCENT] [WITH TIES]
    if let Some(ref top) = sel.top {
        let empty_ctx = match outer_row {
            Some(o) => RowContext::with_outer(o),
            None => RowContext::empty(),
        };
        let tv = eval_expr(engine, session, &top.count, &empty_ctx, ctes, None)?;
        let limit = if top.percent {
            let pct = tv.to_f64()?.clamp(0.0, 100.0);
            ((projected_rows.len() as f64) * pct / 100.0).ceil() as usize
        } else {
            let n = tv.to_i64()?;
            if n < 0 {
                return Err(CasError::Sql {
                    number: 1060,
                    message: "The number of rows provided for a TOP clause must be non-negative.".into(),
                });
            }
            n as usize
        };

        if limit < projected_rows.len() {
            let mut cut = limit;
            if top.with_ties && limit > 0 && !sort_keys_for_ties.is_empty() {
                let last_key = &sort_keys_for_ties[limit - 1];
                while cut < projected_rows.len()
                    && sort_keys_for_ties[cut]
                        .iter()
                        .zip(last_key.iter())
                        .all(|(a, b)| sql_value_eq_for_grouping(a, b, collation))
                {
                    cut += 1;
                }
            }
            projected_rows.truncate(cut);
        }
    }

    // OFFSET / FETCH
    let mut final_rows: Vec<Vec<SqlValue>> =
        projected_rows.into_iter().map(|p| p.projected).collect();
    if let Some(of) = offset_fetch {
        let empty_ctx = match outer_row {
            Some(o) => RowContext::with_outer(o),
            None => RowContext::empty(),
        };
        let off = eval_expr(engine, session, &of.offset, &empty_ctx, ctes, None)?
            .to_i64()?
            .max(0) as usize;
        if off >= final_rows.len() {
            final_rows.clear();
        } else {
            final_rows = final_rows.split_off(off);
        }
        if let Some(ref fetch_expr) = of.fetch {
            let f = eval_expr(engine, session, fetch_expr, &empty_ctx, ctes, None)?
                .to_i64()?
                .max(0) as usize;
            final_rows.truncate(f);
        }
    }

    // Infer final TypedColumns from known schema types or widened runtime values across all rows
    let columns: Vec<TypedColumn> = proj_names
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let sql_type = proj_types[i].clone().unwrap_or_else(|| {
                match (infer_column_type_from_rows(&final_rows, i, SqlType::NVarChar { max: None }), &proj_specs[i]) {
                    (SqlType::NVarChar { max }, ProjSpec::Expr(e))
                        if is_ansi_text_expr(session, &stage_bindings, &stage_typed, e) =>
                    {
                        SqlType::VarChar { max }
                    }
                    (t, _) => t,
                }
            });
            // `ISNULL(<tipo desconhecido>, 0)` recebeu o tipo do `0`; o do 1º argumento vale (17.75, não 17; 'abc', não 0).
            let sql_type = match (&proj_specs[i], &sql_type) {
                (
                    ProjSpec::Expr(Expr::Function { name, over: None, args, .. }),
                    SqlType::TinyInt
                    | SqlType::SmallInt
                    | SqlType::Int
                    | SqlType::BigInt
                    | SqlType::VarChar { .. }
                    | SqlType::NVarChar { .. }
                    | SqlType::Char { .. }
                    | SqlType::NChar { .. },
                ) if name.parts.len() == 1
                    && name.name().eq_ignore_ascii_case("ISNULL")
                    && matches!(args.first(), Some(FunctionArg::Expr(a)) if infer_known_col_type(a, &stage_bindings, &stage_typed).is_none()) =>
                {
                    promote_isnull_column(&final_rows, i, sql_type)
                }
                _ => sql_type,
            };
            let sql_type = match &proj_specs[i] {
                ProjSpec::Expr(e) => declared_decimal(&final_rows, i, sql_type, || {
                    let context = RowContext { columns: stage_bindings.clone(), values: Vec::new(), outer: outer_row };
                    crate::eval::operand_type(engine, session, &context, ctes, e)
                }),
                ProjSpec::DirectCol(_) => sql_type,
            };
            TypedColumn {
                name,
                sql_type,
                nullable: proj_nullables[i],
            }
        })
        .collect();

    // Coluna calculada de tipo numérico com texto em alguma linha (`CASE .. THEN 1 ELSE 'abc' END`, `ISNULL(n, 'abc')`,
    // `COALESCE`, `IIF`): converte o texto ou dá 245/8114, como o SQL Server (antes o encoder TDS escrevia 0 sem erro).
    for (i, c) in columns.iter().enumerate() {
        if matches!(proj_specs.get(i), Some(ProjSpec::Expr(_))) {
            coerce_text_in_numeric_column(&mut final_rows, i, &c.sql_type)?;
        }
    }

    Ok(ResultSet {
        columns,
        rows: final_rows,
    })
}

fn apply_order_and_offset(
    engine: &Engine,
    session: &mut SessionState,
    mut rs: ResultSet,
    order_by: &[OrderByExpr],
    offset_fetch: Option<&cassql_sql_parser::OffsetFetch>,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<ResultSet> {
    let collation = session.collation;
    if !order_by.is_empty() {
        let bindings: Vec<ColumnBinding> = rs
            .columns
            .iter()
            .map(|c| ColumnBinding {
                table_alias: None,
                column_name: c.name.clone(),
                unicode: unicode_sql_type(&c.sql_type), exact: exact_sql_type(&c.sql_type), clr_type: clr_binding(&c.sql_type),
            })
            .collect();
        let context = RowContext { columns: bindings.clone(), values: Vec::new(), outer: outer_row };
        for ob in order_by {
            let ty = if let Expr::Literal(Literal::Int(ordinal)) = ob.expr {
                usize::try_from(ordinal).ok().and_then(|n| n.checked_sub(1)).and_then(|i| bindings.get(i))
                    .and_then(|col| col.clr_type.clone())
            } else { crate::eval::udt_expr_type(engine, session, &context, &ob.expr)?.map(Arc::new) };
            crate::eval::check_udt_order(ty.as_deref(), "ORDER BY")?;
        }
        let mut keyed: Vec<(Vec<SqlValue>, Vec<SqlValue>)> = Vec::with_capacity(rs.rows.len());
        for row in rs.rows {
            let rctx = RowContext {
                columns: bindings.clone(),
                values: row.clone(),
                outer: outer_row,
            };
            let mut keys = Vec::with_capacity(order_by.len());
            for ob in order_by {
                let kv = if let Expr::Literal(Literal::Int(ord)) = ob.expr {
                    let idx = (ord - 1) as usize;
                    if ord >= 1 && idx < row.len() {
                        row[idx].clone()
                    } else {
                        return Err(CasError::Sql {
                            number: 108,
                            message: format!("ORDER BY position {} out of range.", ord),
                        });
                    }
                } else {
                    eval_expr(engine, session, &ob.expr, &rctx, ctes, None)?
                };
                keys.push(kv);
            }
            keyed.push((keys, row));
        }
        let dirs: Vec<(bool, Collation)> = order_dirs(order_by, collation);
        keyed.sort_by(|(ka, _), (kb, _)| compare_order_keys(ka, kb, &dirs));
        rs.rows = keyed.into_iter().map(|(_, r)| r).collect();
    }

    if let Some(of) = offset_fetch {
        let empty_ctx = match outer_row {
            Some(o) => RowContext::with_outer(o),
            None => RowContext::empty(),
        };
        let off = eval_expr(engine, session, &of.offset, &empty_ctx, ctes, None)?
            .to_i64()?
            .max(0) as usize;
        if off >= rs.rows.len() {
            rs.rows.clear();
        } else {
            rs.rows = rs.rows.split_off(off);
        }
        if let Some(ref fetch_expr) = of.fetch {
            let f = eval_expr(engine, session, fetch_expr, &empty_ctx, ctes, None)?
                .to_i64()?
                .max(0) as usize;
            rs.rows.truncate(f);
        }
    }

    Ok(rs)
}

/// Per-key (ascending, collation); `expr COLLATE x` overrides the session collation for that key.
fn order_dirs(order_by: &[OrderByExpr], default: Collation) -> Vec<(bool, Collation)> {
    order_by
        .iter()
        .map(|o| {
            let c = match &o.expr {
                Expr::Collate { collation, .. } => Collation::from_name(collation).unwrap_or(default),
                _ => default,
            };
            (o.asc.unwrap_or(true), c)
        })
        .collect()
}

fn compare_order_keys(ka: &[SqlValue], kb: &[SqlValue], asc_flags: &[(bool, Collation)]) -> Ordering {
    for ((a, b), &(is_asc, collation)) in ka.iter().zip(kb.iter()).zip(asc_flags.iter()) {
        let ord = sql_value_cmp(a, b, collation);
        let directed = if is_asc { ord } else { ord.reverse() };
        if directed != Ordering::Equal {
            return directed;
        }
    }
    Ordering::Equal
}

// ============================================================================
// GROUP BY (including ROLLUP, CUBE, GROUPING SETS) & Aggregates
// ============================================================================

fn is_aggregate_func_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT"
            | "COUNT_BIG"
            | "SUM"
            | "AVG"
            | "MIN"
            | "MAX"
            | "STRING_AGG"
            | "STDEV"
            | "STDEVP"
            | "VAR"
            | "VARP"
            | "GROUPING"
            | "PRODUCT"
            | "JSON_OBJECTAGG"
            | "JSON_ARRAYAGG"
    )
}

fn is_query_aggregate(name: &ObjectName, db: &str, clr: &HashSet<(String, String, String)>) -> bool {
    if name.parts.len() == 1 { return is_aggregate_func_name(name.name()); }
    !clr.is_empty() && clr.contains(&(name.database().unwrap_or(db).to_ascii_lowercase(),
        name.schema().unwrap_or("dbo").to_ascii_lowercase(), name.name().to_ascii_lowercase()))
}

/// Returns the first column of `expr` that lives in the FROM scope but is neither inside an aggregate
/// nor covered by a GROUP BY expression (error 8120). ponytail: subqueries and window functions are not
/// inspected; columns that are not in `bindings` (outer references) are ignored.
fn ungrouped_column(expr: &Expr, group: &[&Expr], bindings: &[ColumnBinding], is_aggregate: &dyn Fn(&ObjectName) -> bool) -> Option<String> {
    let same_col = |g: &Expr, name: &str| match g {
        Expr::Identifier(n) => n.eq_ignore_ascii_case(name),
        Expr::CompoundIdentifier(p) => p.last().is_some_and(|n| n.eq_ignore_ascii_case(name)),
        _ => false,
    };
    if group.iter().any(|g| **g == *expr) {
        return None;
    }
    let rec = |e: &Expr| ungrouped_column(e, group, bindings, is_aggregate);
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            let (name, shown) = match expr {
                Expr::Identifier(n) => (n.as_str(), n.clone()),
                Expr::CompoundIdentifier(p) => (p.last().map(|s| s.as_str()).unwrap_or(""), p.join(".")),
                _ => return None,
            };
            if bindings.iter().any(|b| b.column_name.eq_ignore_ascii_case(name))
                && !group.iter().any(|g| same_col(g, name))
            {
                Some(shown)
            } else {
                None
            }
        }
        Expr::Function { name, args, over, .. } => {
            if over.is_some() || is_aggregate(name) {
                return None;
            }
            args.iter().find_map(|a| match a {
                FunctionArg::Expr(e) => rec(e),
                _ => None,
            })
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Collate { expr, .. } => rec(expr),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => rec(left).or_else(|| rec(right)),
        Expr::InList { expr, list, .. } => rec(expr).or_else(|| list.iter().find_map(&rec)),
        Expr::Between { expr, low, high, .. } => rec(expr).or_else(|| rec(low)).or_else(|| rec(high)),
        Expr::Case { operand, when_clauses, else_result } => operand
            .as_ref()
            .and_then(|o| rec(o))
            .or_else(|| when_clauses.iter().find_map(|(w, t)| rec(w).or_else(|| rec(t))))
            .or_else(|| else_result.as_ref().and_then(|e| rec(e))),
        _ => None,
    }
}

fn expr_contains_aggregate(expr: &Expr, is_aggregate: &dyn Fn(&ObjectName) -> bool) -> bool {
    let has = |expr: &Expr| expr_contains_aggregate(expr, is_aggregate);
    match expr {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_none() && is_aggregate(name) {
                return true;
            }
            args.iter().any(|a| match a {
                FunctionArg::Expr(e) => has(e),
                FunctionArg::Star => false,
            })
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Collate { expr, .. } => {
            has(expr)
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            has(left) || has(right)
        }
        Expr::InList { expr, list, .. } => {
            has(expr) || list.iter().any(has)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            has(expr) || has(low) || has(high)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            has(expr) || has(pattern) || escape.as_deref().is_some_and(has)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand.as_deref().is_some_and(has)
                || when_clauses
                    .iter()
                    .any(|(w, t)| has(w) || has(t))
                || else_result
                    .as_deref()
                    .is_some_and(has)
        }
        _ => false,
    }
}

fn collect_aggregate_exprs(expr: &Expr, out: &mut Vec<Expr>, is_aggregate: &dyn Fn(&ObjectName) -> bool) {
    let collect = |expr: &Expr, out: &mut Vec<Expr>| collect_aggregate_exprs(expr, out, is_aggregate);
    match expr {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_none() && is_aggregate(name) {
                let k = expr_key(expr);
                if !out.iter().any(|e| expr_key(e) == k) {
                    out.push(expr.clone());
                }
                return;
            }
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect(e, out);
                }
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. } => collect(expr, out),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect(left, out);
            collect(right, out);
        }
        Expr::InList { expr, list, .. } => {
            collect(expr, out);
            for l in list {
                collect(l, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect(expr, out);
            collect(low, out);
            collect(high, out);
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect(expr, out);
            collect(pattern, out);
            if let Some(e) = escape {
                collect(e, out);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                collect(op, out);
            }
            for (w, t) in when_clauses {
                collect(w, out);
                collect(t, out);
            }
            if let Some(el) = else_result {
                collect(el, out);
            }
        }
        _ => {}
    }
}

fn expand_grouping_sets(group_by: &[GroupByExpr]) -> (Vec<Expr>, Vec<Vec<usize>>) {
    // Collect unique base grouping expressions and build the Cartesian product of grouping sets
    let mut all_exprs: Vec<Expr> = Vec::new();
    let mut add_expr = |e: &Expr| -> usize {
        let k = expr_key(e);
        if let Some(pos) = all_exprs.iter().position(|x| expr_key(x) == k) {
            pos
        } else {
            all_exprs.push(e.clone());
            all_exprs.len() - 1
        }
    };

    let mut sets: Vec<Vec<usize>> = vec![Vec::new()];

    for gb in group_by {
        let local_sets: Vec<Vec<usize>> = match gb {
            GroupByExpr::Expr(e) => {
                let idx = add_expr(e);
                vec![vec![idx]]
            }
            GroupByExpr::Rollup(exprs) => {
                let idxs: Vec<usize> = exprs.iter().map(&mut add_expr).collect();
                let mut rs = Vec::new();
                for len in (0..=idxs.len()).rev() {
                    rs.push(idxs[..len].to_vec());
                }
                rs
            }
            GroupByExpr::Cube(exprs) => {
                let idxs: Vec<usize> = exprs.iter().map(&mut add_expr).collect();
                let mut cs = Vec::new();
                let total = 1usize << idxs.len().min(12);
                for mask in (0..total).rev() {
                    let mut subset = Vec::new();
                    for (bit, &idx) in idxs.iter().enumerate() {
                        if (mask & (1 << (idxs.len() - 1 - bit))) != 0 {
                            subset.push(idx);
                        }
                    }
                    cs.push(subset);
                }
                cs
            }
            GroupByExpr::GroupingSets(gsets) => gsets
                .iter()
                .map(|g| g.iter().map(&mut add_expr).collect())
                .collect(),
        };

        let mut next_sets = Vec::new();
        for existing in &sets {
            for local in &local_sets {
                let mut merged = existing.clone();
                for &idx in local {
                    if !merged.contains(&idx) {
                        merged.push(idx);
                    }
                }
                next_sets.push(merged);
            }
        }
        sets = next_sets;
    }

    (all_exprs, sets)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
fn exec_aggregation(
    engine: &Engine,
    session: &mut SessionState,
    sel: &Select,
    base: &RelTable,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
    order_by: &[OrderByExpr],
    is_aggregate: &dyn Fn(&ObjectName) -> bool,
) -> CasResult<(
    Vec<ColumnBinding>,
    Vec<TypedColumn>,
    Vec<(Vec<SqlValue>, HashMap<String, SqlValue>)>,
)> {
    let mut agg_exprs: Vec<Expr> = Vec::new();
    for item in &sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            collect_aggregate_exprs(expr, &mut agg_exprs, is_aggregate);
        }
    }
    if let Some(ref h) = sel.having {
        collect_aggregate_exprs(h, &mut agg_exprs, is_aggregate);
    }
    for ob in order_by {
        collect_aggregate_exprs(&ob.expr, &mut agg_exprs, is_aggregate);
    }

    let collation = session.collation;
    let mut out_rows: Vec<(Vec<SqlValue>, HashMap<String, SqlValue>)> = Vec::new();

    let batch_args = agg_exprs.iter().map(|ae| {
        let Expr::Function { name, args, .. } = ae else { return Ok(None); };
        let [FunctionArg::Expr(arg)] = args.as_slice() else { return Ok(None); };
        if base.rows.len() <= 1 || name.parts.len() >= 2 || matches!(
            name.name().to_ascii_uppercase().as_str(),
            "GROUPING" | "STRING_AGG" | "JSON_ARRAYAGG" | "JSON_OBJECTAGG"
        ) {
            return Ok(None);
        }
        let Some((call, function)) = crate::clr::projection_batch_function(engine, session, arg) else {
            return Ok(None);
        };
        let key = expr_key(call);
        let wrapped = expr_key(arg) != key;
        let mut values = Vec::with_capacity(base.rows.len());
        let mut overrides = HashMap::new();
        for block in base.rows.chunks(cassql_platform::clr_host::CLR_BLOCK) {
            let (block_values, error) = crate::clr::batch_values(engine, session, (call, &function),
                &base.bindings, block.iter().map(|row| (row, None)), ctes, outer_row)?;
            if wrapped {
                for (row, value) in block.iter().zip(block_values) {
                    overrides.insert(key.clone(), value);
                    let ctx = RowContext { columns: base.bindings.clone(), values: row.clone(), outer: outer_row };
                    values.push(eval_expr(engine, session, arg, &ctx, ctes, Some(&overrides))?);
                }
            } else {
                values.extend(block_values);
            }
            if let Some(error) = error { return Err(error); }
        }
        Ok(Some(values))
    }).collect::<CasResult<Vec<_>>>()?;

    if sel.group_by.is_empty() {
        // Grand aggregate over entire input (always yields 1 row before HAVING, even if input is empty!)
        let mut overrides = HashMap::new();
        for (ae, values) in agg_exprs.iter().zip(&batch_args) {
            let v = compute_aggregate_over_rows(
                engine,
                session,
                ae,
                &base.bindings,
                &base.rows,
                values.as_ref().map(|values| values.iter()),
                &HashSet::new(),
                ctes,
                outer_row,
            )?;
            let v = product_as_money(ae, &base.bindings, &base.typed_cols, v)?;
            overrides.insert(expr_key(ae), v);
        }
        let sample_row = base
            .rows
            .first()
            .cloned()
            .unwrap_or_else(|| vec![SqlValue::Null; base.bindings.len()]);
        let keep = match &sel.having {
            Some(h) => {
                let rctx = RowContext {
                    columns: base.bindings.clone(),
                    values: sample_row.clone(),
                    outer: outer_row,
                };
                eval_bool(engine, session, h, &rctx, ctes, Some(&overrides))?
            }
            None => true,
        };
        if keep {
            out_rows.push((sample_row, overrides));
        }
        return Ok((base.bindings.clone(), base.typed_cols.clone(), out_rows));
    }

    let (all_group_exprs, grouping_sets) = expand_grouping_sets(&sel.group_by);

    // Pre-evaluate all grouping expressions for every input row
    let mut row_group_vals: Vec<Vec<SqlValue>> = Vec::with_capacity(base.rows.len());
    for row in &base.rows {
        let rctx = RowContext {
            columns: base.bindings.clone(),
            values: row.clone(),
            outer: outer_row,
        };
        let mut gvals = Vec::with_capacity(all_group_exprs.len());
        for ge in &all_group_exprs {
            gvals.push(eval_expr(engine, session, ge, &rctx, ctes, None)?);
        }
        row_group_vals.push(gvals);
    }

    for active_set in grouping_sets {
        let active_lookup: HashSet<usize> = active_set.iter().copied().collect();
        let set_colls: Vec<Collation> = active_set
            .iter()
            .map(|&i| expr_group_collation(&all_group_exprs[i], collation))
            .collect();
        let active_expr_keys: HashSet<String> = active_set
            .iter()
            .map(|&idx| expr_key(&all_group_exprs[idx]))
            .collect();

        // Partition input rows into groups preserving insertion order
        let mut group_order: Vec<Vec<u8>> = Vec::new();
        let mut groups: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();

        for (row_idx, gvals) in row_group_vals.iter().enumerate() {
            let key_vals: Vec<SqlValue> = active_set.iter().map(|&i| gvals[i].clone()).collect();
            let hkey = sql_value_group_key_multi(&key_vals, &set_colls, collation);
            if !groups.contains_key(&hkey) {
                group_order.push(hkey.clone());
            }
            groups.entry(hkey).or_default().push(row_idx);
        }

        if group_order.is_empty() && active_set.is_empty() && agg_exprs.iter().any(|expr| {
            matches!(expr, Expr::Function { name, .. } if name.parts.len() >= 2 && is_aggregate(name))
        }) {
            group_order.push(Vec::new());
            groups.insert(Vec::new(), Vec::new());
        }
        for hkey in group_order {
            let member_idxs = &groups[&hkey];
            let member_rows: Vec<Vec<SqlValue>> =
                member_idxs.iter().map(|&i| base.rows[i].clone()).collect();

            let mut overrides = HashMap::new();
            // For rolled-up / cubed-out grouping expressions, override their value to NULL!
            for (g_idx, ge) in all_group_exprs.iter().enumerate() {
                if !active_lookup.contains(&g_idx) {
                    overrides.insert(expr_key(ge), SqlValue::Null);
                }
            }
            // Compute aggregates for this group
            for (ae, values) in agg_exprs.iter().zip(&batch_args) {
                let v = compute_aggregate_over_rows(
                    engine,
                    session,
                    ae,
                    &base.bindings,
                    &member_rows,
                    values.as_ref().map(|values| member_idxs.iter().map(|&i| &values[i])),
                    &active_expr_keys,
                    ctes,
                    outer_row,
                )?;
                let v = product_as_money(ae, &base.bindings, &base.typed_cols, v)?;
                overrides.insert(expr_key(ae), v);
            }

            // Build representative row with rolled-up columns nulled out
            let mut rep_row = member_rows.first().cloned().unwrap_or_else(|| vec![SqlValue::Null; base.bindings.len()]);
            for (g_idx, ge) in all_group_exprs.iter().enumerate() {
                if !active_lookup.contains(&g_idx) {
                    if let Some(col_name) = extract_col_name(ge) {
                        for (ci, b) in base.bindings.iter().enumerate() {
                            if b.column_name.eq_ignore_ascii_case(&col_name) {
                                rep_row[ci] = SqlValue::Null;
                            }
                        }
                    }
                }
            }

            let keep = match &sel.having {
                Some(h) => {
                    let rctx = RowContext {
                        columns: base.bindings.clone(),
                        values: rep_row.clone(),
                        outer: outer_row,
                    };
                    eval_bool(engine, session, h, &rctx, ctes, Some(&overrides))?
                }
                None => true,
            };
            if keep {
                out_rows.push((rep_row, overrides));
            }
        }
    }

    Ok((base.bindings.clone(), base.typed_cols.clone(), out_rows))
}

#[allow(clippy::too_many_arguments)]
fn compute_aggregate_over_rows<'a>(
    engine: &Engine,
    session: &mut SessionState,
    agg_expr: &Expr,
    bindings: &[ColumnBinding],
    rows: &[Vec<SqlValue>],
    mut arg_values: Option<impl Iterator<Item = &'a SqlValue>>,
    active_group_keys: &HashSet<String>,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<SqlValue> {
    let Expr::Function {
        name,
        distinct,
        args,
        within_group,
        ..
    } = agg_expr
    else {
        return Ok(SqlValue::Null);
    };
    if name.parts.len() >= 2 {
        let meta = crate::clr::find_aggregate(engine, session, name).ok_or_else(|| CasError::Sql {
            number: 4121, message: format!("Agregado '{}' não encontrado.", name.full_name()),
        })?;
        return crate::clr::aggregate(engine, session, name, &meta, args, *distinct, bindings, rows, ctes, outer_row);
    }
    let upper = name.name().to_ascii_uppercase();
    let collation = session.collation;
    let context = RowContext { columns: bindings.to_vec(), values: Vec::new(), outer: outer_row };
    for order in within_group {
        crate::eval::check_udt_order(crate::eval::udt_expr_type(engine, session, &context, &order.expr)?.as_ref(), "ORDER BY")?;
    }

    // QRY: STRING_AGG(...) WITHIN GROUP (ORDER BY ...) ordena as linhas do grupo antes de concatenar.
    let sorted_rows: Vec<Vec<SqlValue>>;
    let rows: &[Vec<SqlValue>] = if (upper == "STRING_AGG" || upper == "JSON_ARRAYAGG") && !within_group.is_empty() {
        let mut keyed: Vec<(Vec<SqlValue>, &Vec<SqlValue>)> = Vec::with_capacity(rows.len());
        for row in rows {
            let rctx = RowContext {
                columns: bindings.to_vec(),
                values: row.clone(),
                outer: outer_row,
            };
            let mut keys = Vec::with_capacity(within_group.len());
            for ob in within_group {
                keys.push(eval_expr(engine, session, &ob.expr, &rctx, ctes, None)?);
            }
            keyed.push((keys, row));
        }
        let dirs = order_dirs(within_group, collation);
        keyed.sort_by(|(ka, _), (kb, _)| compare_order_keys(ka, kb, &dirs));
        sorted_rows = keyed.into_iter().map(|(_, r)| r.clone()).collect();
        &sorted_rows
    } else {
        rows
    };

    if upper == "GROUPING" {
        if let Some(FunctionArg::Expr(e)) = args.first() {
            let is_active = active_group_keys.contains(&expr_key(e));
            return Ok(SqlValue::I8(if is_active { 0 } else { 1 }));
        }
        return Ok(SqlValue::I8(0));
    }

    if (upper == "COUNT" || upper == "COUNT_BIG") && matches!(args.first(), Some(FunctionArg::Star))
    {
        return if upper == "COUNT_BIG" {
            Ok(SqlValue::I64(rows.len() as i64))
        } else {
            Ok(SqlValue::I32(rows.len() as i32))
        };
    }

    if upper == "STRING_AGG" {
        if args.len() < 2 {
            return Err(CasError::Sql {
                number: 174,
                message: "STRING_AGG requires 2 arguments.".into(),
            });
        }
        let (FunctionArg::Expr(val_e), FunctionArg::Expr(sep_e)) = (&args[0], &args[1]) else {
            return Err(CasError::Invalid("Invalid STRING_AGG arguments".into()));
        };
        let mut parts: Vec<String> = Vec::new();
        let mut sep_str = String::new();
        for row in rows {
            let rctx = RowContext {
                columns: bindings.to_vec(),
                values: row.clone(),
                outer: outer_row,
            };
            let v = eval_expr(engine, session, val_e, &rctx, ctes, None)?;
            if !v.is_null() {
                if sep_str.is_empty() {
                    let sv = eval_expr(engine, session, sep_e, &rctx, ctes, None)?;
                    if !sv.is_null() {
                        sep_str = sv.to_string_repr();
                    }
                }
                parts.push(v.to_string_repr());
            }
        }
        if parts.is_empty() {
            return Ok(SqlValue::Null);
        }
        return Ok(SqlValue::String(parts.join(&sep_str)));
    }

    // SQL Server 2025: JSON_OBJECTAGG(k:v) / JSON_ARRAYAGG(v) reaproveitam JSON_OBJECT / JSON_ARRAY (mesma serialização).
    // Args do parser: `k, v` / `v` + texto opcional da cláusula de NULL. Padrão: objeto NULL ON NULL, array ABSENT ON NULL.
    // ponytail: grupo sem linhas devolve NULL (a documentação não define o caso).
    if upper == "JSON_OBJECTAGG" || upper == "JSON_ARRAYAGG" {
        let is_obj = upper == "JSON_OBJECTAGG";
        let n_vals = if is_obj { 2 } else { 1 };
        let exprs: Vec<&Expr> = args
            .iter()
            .filter_map(|a| if let FunctionArg::Expr(e) = a { Some(e) } else { None })
            .collect();
        let absent = match exprs.get(n_vals) {
            Some(Expr::Literal(Literal::String(c))) => c.eq_ignore_ascii_case("ABSENT ON NULL"),
            _ => !is_obj,
        };
        if rows.is_empty() {
            return Ok(SqlValue::Null);
        }
        // O valor que vem de uma função que devolve JSON (`JSON_OBJECT`, `JSON_ARRAY`, `JSON_QUERY`, `JSON_MODIFY` ou um
        // agregado JSON) entra como JSON, não como texto com aspas escapadas: `JSON_ARRAYAGG(JSON_OBJECT('n':x))` dava
        // `["{\"n\":1}"]` onde o SQL Server dá `[{"n":1}]` (exemplo 5 da página do JSON_ARRAY).
        let val_expr = exprs.get(n_vals - 1).copied();
        let val_json = matches!(val_expr, Some(Expr::Function { name, .. }) if matches!(
            name.name().to_ascii_uppercase().as_str(),
            "JSON_OBJECT" | "JSON_ARRAY" | "JSON_QUERY" | "JSON_MODIFY" | "JSON_OBJECTAGG" | "JSON_ARRAYAGG"
        )) || matches!(val_expr, Some(Expr::Cast { data_type, .. } | Expr::Convert { data_type, .. })
            if crate::eval::cast_target_type(data_type) == SqlType::Json);
        let mut chave: Option<String> = None;
        let mut partes: Vec<String> = Vec::new();
        // a serialização escalar não usa o contexto: um padrão só, criado uma vez (não o do banco, que clonava as tabelas)
        let fctx = cassql_funcs::FuncContext::default();
        for row in rows {
            let rctx = RowContext {
                columns: bindings.to_vec(),
                values: row.clone(),
                outer: outer_row,
            };
            let mut vals = Vec::with_capacity(n_vals);
            for e in &exprs[..n_vals.min(exprs.len())] {
                vals.push(eval_expr(engine, session, e, &rctx, ctes, None)?);
            }
            let v = vals.pop().unwrap_or(SqlValue::Null);
            if is_obj {
                let k = vals.pop().unwrap_or(SqlValue::Null);
                // ponytail: a documentação não traz o texto do erro de chave NULL; segue o do JSON_OBJECT com o nome trocado.
                if k.is_null() {
                    return Err(CasError::Sql {
                        number: 13611,
                        message: "JSON_OBJECTAGG key cannot be NULL.".into(),
                    });
                }
                chave = Some(serde_json::to_string(&k.to_string_repr()).map_err(|e| CasError::Invalid(e.to_string()))?);
            }
            if absent && v.is_null() {
                continue;
            }
            let json = match &v {
                // só valida e embute o texto original: reserializar pelo `serde_json` reordenava as chaves (Neo r14)
                SqlValue::String(s) if val_json => match serde_json::from_str::<serde::de::IgnoredAny>(s) {
                    Ok(_) => Ok(s.trim().to_string()),
                    Err(_) => serde_json::to_string(s),
                },
                // decimal com todos os dígitos e a escala do tipo, como o `FOR JSON` do SQL Server (`100.00`, não `100`): pelo
                // `JSON_ARRAY` passava por f64 (`1234567890123456.78` virava `...456.8`) (R15-B, NEO2B r16)
                SqlValue::Decimal { value, scale } => Ok(cassql_types::format_decimal(*value, *scale)),
                _ => {
                    // mesma serialização escalar do JSON_ARRAY (números, bit, data como texto, NULL)
                    let um = cassql_funcs::eval_function("JSON_ARRAY", std::slice::from_ref(&v), &fctx)?;
                    let t = um.to_string_repr();
                    Ok(t.get(1..t.len().saturating_sub(1)).unwrap_or("null").to_string())
                }
            }
            .map_err(|e| CasError::Invalid(e.to_string()))?;
            partes.push(match chave.take() {
                Some(k) => format!("{k}:{json}"),
                None => json,
            });
        }
        return Ok(SqlValue::String(if is_obj {
            format!("{{{}}}", partes.join(","))
        } else {
            format!("[{}]", partes.join(","))
        }));
    }

    // Collect non-null evaluated values for single-arg aggregates
    let arg_expr = match args.first() {
        Some(FunctionArg::Expr(e)) => e,
        _ => return Ok(SqlValue::Null),
    };
    if let Some(ty) = crate::eval::udt_expr_type(engine, session, &context, arg_expr)? {
        check_udt_aggregate(&ty, &upper, *distinct)?;
    }
    let mut vals: Vec<SqlValue> = Vec::new();
    let mut seen_distinct: HashSet<Vec<u8>> = HashSet::new();
    for row in rows {
        let v = if let Some(values) = &mut arg_values {
            values.next().expect("valor em lote para cada linha do grupo").clone()
        } else {
            let rctx = RowContext {
                columns: bindings.to_vec(),
                values: row.clone(),
                outer: outer_row,
            };
            eval_expr(engine, session, arg_expr, &rctx, ctes, None)?
        };
        if v.is_null() {
            continue;
        }
        if *distinct {
            let k = sql_value_group_key(std::slice::from_ref(&v), collation);
            if !seen_distinct.insert(k) {
                continue;
            }
        }
        vals.push(v);
    }

    match upper.as_str() {
        "COUNT" => Ok(SqlValue::I32(vals.len() as i32)),
        "COUNT_BIG" => Ok(SqlValue::I64(vals.len() as i64)),
        "SUM" => {
            if vals.is_empty() {
                return Ok(SqlValue::Null);
            }
            // SUM de tinyint/smallint é int no SQL Server (`SUM(tinyint)` de 200 + 200 = 400, não 8115 de tinyint).
            let widen = |v: &SqlValue| match v {
                SqlValue::I8(_) | SqlValue::I16(_) => SqlValue::I32(v.to_i64().unwrap_or(0) as i32),
                other => other.clone(),
            };
            let mut acc = widen(&vals[0]);
            for v in &vals[1..] {
                acc = acc.add(&widen(v))?;
            }
            Ok(acc)
        }
        "AVG" => {
            if vals.is_empty() {
                return Ok(SqlValue::Null);
            }
            let all_int = vals.iter().all(|v| {
                matches!(
                    v,
                    SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_)
                )
            });
            let any_dec = vals.iter().any(|v| matches!(v, SqlValue::Decimal { .. }));
            if all_int {
                let mut sum: i128 = 0;
                for v in &vals {
                    sum += v.to_i64()? as i128;
                }
                let avg = sum / vals.len() as i128;
                // QRY: AVG(int/smallint/tinyint) e int; so AVG(bigint) e bigint.
                if vals.iter().any(|v| matches!(v, SqlValue::I64(_))) {
                    Ok(SqlValue::I64(avg as i64))
                } else {
                    Ok(SqlValue::I32(avg as i32))
                }
            } else if any_dec {
                // Soma exata no maior escala. `checked_add` por linha cresce 1 dígito de precisão a cada soma e,
                // ao passar de 38, corta a escala (2.28 virava 2.000000 a partir de ~40 linhas).
                let ds = vals.iter().map(|v| v.to_decimal()).collect::<CasResult<Vec<_>>>()?;
                let sum_scale = ds.iter().map(|d| d.scale).max().unwrap_or(0);
                let mut sum: i128 = 0;
                for d in &ds {
                    sum = 10i128
                        .checked_pow(u32::from(sum_scale - d.scale))
                        .and_then(|f| d.value.checked_mul(f))
                        .and_then(|x| sum.checked_add(x))
                        .ok_or_else(|| cassql_types::overflow_error("numeric"))?;
                }
                let acc = cassql_types::SqlDecimal::from_value_scale(sum, sum_scale)?;
                let denom = cassql_types::SqlDecimal::from_i64(vals.len() as i64);
                // QRY: AVG(decimal) devolve escala max(escala dos valores, 6) (checked_div sai com ~22 casas).
                let max_scale = vals
                    .iter()
                    .filter_map(|v| if let SqlValue::Decimal { scale, .. } = v { Some(*scale) } else { None })
                    .max()
                    .unwrap_or(0);
                let q = acc.checked_div(&denom)?;
                Ok(q.rescale(38, max_scale.max(6)).unwrap_or(q).to_sql_value())
            } else {
                let mut sum = 0.0f64;
                for v in &vals {
                    sum += v.to_f64()?;
                }
                Ok(SqlValue::F64(sum / vals.len() as f64))
            }
        }
        "MIN" => {
            let mut best: Option<SqlValue> = None;
            for v in vals {
                best = match best {
                    None => Some(v),
                    Some(cur) => {
                        if sql_value_cmp(&v, &cur, collation) == Ordering::Less {
                            Some(v)
                        } else {
                            Some(cur)
                        }
                    }
                };
            }
            Ok(best.unwrap_or(SqlValue::Null))
        }
        "MAX" => {
            let mut best: Option<SqlValue> = None;
            for v in vals {
                best = match best {
                    None => Some(v),
                    Some(cur) => {
                        if sql_value_cmp(&v, &cur, collation) == Ordering::Greater {
                            Some(v)
                        } else {
                            Some(cur)
                        }
                    }
                };
            }
            Ok(best.unwrap_or(SqlValue::Null))
        }
        "PRODUCT" => product_of(&vals),
        "VAR" | "VARP" | "STDEV" | "STDEVP" => {
            let is_pop = upper.ends_with('P');
            let n = vals.len();
            if n == 0 || (!is_pop && n < 2) {
                return Ok(SqlValue::Null);
            }
            let nums: Vec<f64> = vals.iter().map(|v| v.to_f64()).collect::<CasResult<_>>()?;
            let mean = nums.iter().sum::<f64>() / (n as f64);
            let ss: f64 = nums.iter().map(|x| (x - mean).powi(2)).sum();
            let denom = if is_pop { n as f64 } else { (n - 1) as f64 };
            let var = ss / denom;
            if upper.starts_with("STDEV") {
                Ok(SqlValue::F64(var.sqrt()))
            } else {
                Ok(SqlValue::F64(var))
            }
        }
        _ => Ok(SqlValue::Null),
    }
}

fn check_udt_aggregate(ty: &cassql_types::ClrUdtType, name: &str, distinct: bool) -> CasResult<()> {
    if matches!(name, "MIN" | "MAX") {
        return crate::eval::check_udt_order(Some(ty), name);
    }
    if !matches!(name, "COUNT" | "COUNT_BIG") {
        return Err(CasError::Sql { number: 8117, message: format!("O tipo CLR '{}' é inválido para {name}.", ty.name) });
    }
    if distinct { crate::eval::check_udt_order(Some(ty), "DISTINCT")?; }
    Ok(())
}

/// `PRODUCT(money)` é `money` também dentro de expressão (`PRODUCT(m) + 0`, `CAST(PRODUCT(m) AS ..)`): converte já no
/// agregado, com 8115 no estouro (antes só a coluna projetada `PRODUCT(m)` era convertida e o resto via `decimal(38,6)`; R15-B).
fn product_as_money(ae: &Expr, bindings: &[ColumnBinding], typed: &[TypedColumn], v: SqlValue) -> CasResult<SqlValue> {
    match (ae, infer_known_col_type(ae, bindings, typed)) {
        (Expr::Function { name, over: None, .. }, Some(t @ (SqlType::Money | SqlType::SmallMoney)))
            if !v.is_null() && name.parts.len() == 1 && name.name().eq_ignore_ascii_case("PRODUCT") =>
        {
            cassql_types::cast(&v, &t)
        }
        _ => Ok(v),
    }
}

/// SQL Server 2025 `PRODUCT` sobre valores não-NULL (vazio = NULL). Retorno pela tabela da documentação:
/// tinyint/smallint/int = int, bigint = bigint, float/real = float, decimal = decimal(38,0) se escala 0, senão
/// decimal(38,6), com o acumulador nessa escala a cada multiplicação (como o SQL Server: 1.1626*0.8056*1.2423 = 1.163527).
/// Money chega como decimal de escala 4 (o valor não carrega o tipo) e o produto sai decimal(38,6); a projeção converte para
/// `money` (o tipo anunciado), com 8115 no estouro (`isnull_to` em `execute_select`).
fn product_of(vals: &[SqlValue]) -> CasResult<SqlValue> {
    if vals.is_empty() {
        return Ok(SqlValue::Null);
    }
    if let Some(bad) = vals.iter().find(|v| {
        !matches!(
            v,
            SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_)
                | SqlValue::F32(_) | SqlValue::F64(_) | SqlValue::Decimal { .. }
        )
    }) {
        return Err(CasError::Sql {
            number: 8117,
            message: format!(
                "Operand data type {} is invalid for product operator.",
                sql_type_to_string(&bad.sql_type()).split('(').next().unwrap_or_default()
            ),
        });
    }
    if vals.iter().any(|v| matches!(v, SqlValue::F32(_) | SqlValue::F64(_))) {
        let mut acc = 1.0f64;
        for v in vals {
            acc *= v.to_f64()?;
        }
        if !acc.is_finite() {
            return Err(cassql_types::overflow_error("float"));
        }
        return Ok(SqlValue::F64(acc));
    }
    if let Some(s) = vals.iter().filter_map(|v| if let SqlValue::Decimal { scale, .. } = v { Some(*scale) } else { None }).max() {
        let target = if s == 0 { 0 } else { 6 };
        let mut acc = cassql_types::SqlDecimal::from_i64(1);
        for v in vals {
            // precisão mínima nos dois lados: o checked_mul não corta escala antes do arredondamento para `target`
            let a = cassql_types::SqlDecimal::from_value_scale(acc.value, acc.scale)?;
            let d = v.to_decimal()?;
            let b = cassql_types::SqlDecimal::from_value_scale(d.value, d.scale)?;
            acc = a.checked_mul(&b)?.rescale(38, target)?;
        }
        return Ok(acc.to_sql_value());
    }
    let wide = vals.iter().any(|v| matches!(v, SqlValue::I64(_)));
    let mut acc: i64 = 1;
    for v in vals {
        acc = acc
            .checked_mul(v.to_i64()?)
            .filter(|p| wide || i32::try_from(*p).is_ok())
            .ok_or_else(|| cassql_types::overflow_error(if wide { "bigint" } else { "int" }))?;
    }
    Ok(if wide { SqlValue::I64(acc) } else { SqlValue::I32(acc as i32) })
}

// ============================================================================
// Window Functions: ROW_NUMBER, RANK, DENSE_RANK, NTILE, LAG, LEAD,
//                   FIRST_VALUE, LAST_VALUE, PERCENT_RANK, CUME_DIST,
//                   and windowed SUM/AVG/COUNT/COUNT_BIG/MIN/MAX
// ============================================================================

fn collect_window_exprs(expr: &Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::Function { over: Some(_), .. } => {
            let k = expr_key(expr);
            if !out.iter().any(|e| expr_key(e) == k) {
                out.push(expr.clone());
            }
        }
        Expr::Function { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_window_exprs(e, out);
                }
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::Collate { expr, .. } => collect_window_exprs(expr, out),
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_window_exprs(left, out);
            collect_window_exprs(right, out);
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                collect_window_exprs(op, out);
            }
            for (w, t) in when_clauses {
                collect_window_exprs(w, out);
                collect_window_exprs(t, out);
            }
            if let Some(el) = else_result {
                collect_window_exprs(el, out);
            }
        }
        _ => {}
    }
}

fn eval_window_functions(
    engine: &Engine,
    session: &mut SessionState,
    bindings: &[ColumnBinding],
    rows: &mut [(Vec<SqlValue>, HashMap<String, SqlValue>)],
    window_exprs: &[Expr],
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<()> {
    let collation = session.collation;

    for wexpr in window_exprs {
        let Expr::Function {
            name,
            args,
            over: Some(spec),
            ..
        } = wexpr
        else {
            continue;
        };
        let wkey = expr_key(wexpr);
        let upper = name.name().to_ascii_uppercase();
        let context = RowContext { columns: bindings.to_vec(), values: Vec::new(), outer: outer_row };
        for expr in &spec.partition_by { crate::eval::check_udt_order(crate::eval::udt_expr_type(engine, session, &context, expr)?.as_ref(), "PARTITION BY")?; }
        for order in &spec.order_by { crate::eval::check_udt_order(crate::eval::udt_expr_type(engine, session, &context, &order.expr)?.as_ref(), "ORDER BY")?; }
        if matches!(upper.as_str(), "MIN" | "MAX") {
            if let Some(FunctionArg::Expr(expr)) = args.first() {
                if let Some(ty) = crate::eval::udt_expr_type(engine, session, &context, expr)? { check_udt_aggregate(&ty, &upper, false)?; }
            }
        }

        // 1. Partition row indices
        let mut part_order: Vec<Vec<u8>> = Vec::new();
        let mut partitions: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        for (ri, (rvals, rovr)) in rows.iter().enumerate() {
            let rctx = RowContext {
                columns: bindings.to_vec(),
                values: rvals.clone(),
                outer: outer_row,
            };
            let mut pvals = Vec::with_capacity(spec.partition_by.len());
            for pe in &spec.partition_by {
                pvals.push(eval_expr(engine, session, pe, &rctx, ctes, Some(rovr))?);
            }
            let pkey = sql_value_group_key(&pvals, collation);
            if !partitions.contains_key(&pkey) {
                part_order.push(pkey.clone());
            }
            partitions.entry(pkey).or_default().push(ri);
        }

        // 2. For each partition, sort by ORDER BY and compute per-row window values
        let dirs: Vec<(bool, Collation)> = order_dirs(&spec.order_by, collation);
        for pkey in part_order {
            let mut idxs = partitions.remove(&pkey).unwrap_or_default();
            let mut ord_keys: Vec<(usize, Vec<SqlValue>)> = Vec::with_capacity(idxs.len());
            for &ri in &idxs {
                let rctx = RowContext {
                    columns: bindings.to_vec(),
                    values: rows[ri].0.clone(),
                    outer: outer_row,
                };
                let mut ok = Vec::with_capacity(spec.order_by.len());
                for ob in &spec.order_by {
                    ok.push(eval_expr(
                        engine,
                        session,
                        &ob.expr,
                        &rctx,
                        ctes,
                        Some(&rows[ri].1),
                    )?);
                }
                ord_keys.push((ri, ok));
            }
            if !spec.order_by.is_empty() {
                ord_keys.sort_by(|(_, ka), (_, kb)| compare_order_keys(ka, kb, &dirs));
            }
            idxs = ord_keys.iter().map(|(ri, _)| *ri).collect();
            let sorted_keys: Vec<Vec<SqlValue>> = ord_keys.into_iter().map(|(_, k)| k).collect();
            let plen = idxs.len();

            // Pre-evaluate first argument expression for each row in partition if applicable
            let arg0_vals: Option<Vec<SqlValue>> = match args.first() {
                Some(FunctionArg::Expr(e)) => {
                    let mut vs = Vec::with_capacity(plen);
                    for &ri in &idxs {
                        let rctx = RowContext {
                            columns: bindings.to_vec(),
                            values: rows[ri].0.clone(),
                            outer: outer_row,
                        };
                        vs.push(eval_expr(engine, session, e, &rctx, ctes, Some(&rows[ri].1))?);
                    }
                    Some(vs)
                }
                _ => None,
            };

            let mut current_rank = 1i64;
            let mut current_dense_rank = 1i64;

            for pos in 0..plen {
                let ri = idxs[pos];
                let is_tie_with_prev = pos > 0
                    && !spec.order_by.is_empty()
                    && sorted_keys[pos]
                        .iter()
                        .zip(sorted_keys[pos - 1].iter())
                        .all(|(a, b)| sql_value_eq_for_grouping(a, b, collation));

                if pos > 0 && !is_tie_with_prev {
                    current_rank = (pos + 1) as i64;
                    current_dense_rank += 1;
                }

                let val = match upper.as_str() {
                    "ROW_NUMBER" => SqlValue::I64((pos + 1) as i64),
                    "RANK" => SqlValue::I64(current_rank),
                    "DENSE_RANK" => SqlValue::I64(current_dense_rank),
                    "PERCENT_RANK" => {
                        if plen <= 1 {
                            SqlValue::F64(0.0)
                        } else {
                            SqlValue::F64((current_rank - 1) as f64 / (plen - 1) as f64)
                        }
                    }
                    "CUME_DIST" => {
                        let mut last_peer = pos;
                        while last_peer + 1 < plen
                            && !spec.order_by.is_empty()
                            && sorted_keys[last_peer + 1]
                                .iter()
                                .zip(sorted_keys[pos].iter())
                                .all(|(a, b)| sql_value_eq_for_grouping(a, b, collation))
                        {
                            if last_peer.is_multiple_of(1024) && cassql_core::det::is_local_query() {
                                crate::ensure_not_interrupted(engine, session)?;
                            }
                            last_peer += 1;
                        }
                        SqlValue::F64((last_peer + 1) as f64 / (plen as f64))
                    }
                    "NTILE" => {
                        let n_buckets = arg0_vals
                            .as_ref()
                            .and_then(|vs| vs.get(pos))
                            .and_then(|v| v.to_i64().ok())
                            .unwrap_or(1)
                            .max(1) as usize;
                        let base_size = plen / n_buckets;
                        let rem = plen % n_buckets;
                        let cutoff = rem * (base_size + 1);
                        let bucket = if pos < cutoff {
                            pos / (base_size + 1) + 1
                        } else if let Some(q) = (pos - cutoff).checked_div(base_size) {
                            rem + q + 1
                        } else {
                            pos + 1
                        };
                        SqlValue::I64(bucket as i64)
                    }
                    "LAG" | "LEAD" => {
                        let offset = match args.get(1) {
                            Some(FunctionArg::Expr(oe)) => {
                                let rctx = RowContext {
                                    columns: bindings.to_vec(),
                                    values: rows[ri].0.clone(),
                                    outer: outer_row,
                                };
                                eval_expr(engine, session, oe, &rctx, ctes, Some(&rows[ri].1))?
                                    .to_i64()?
                                    .max(0) as usize
                            }
                            _ => 1usize,
                        };
                        let default_val = match args.get(2) {
                            Some(FunctionArg::Expr(de)) => {
                                let rctx = RowContext {
                                    columns: bindings.to_vec(),
                                    values: rows[ri].0.clone(),
                                    outer: outer_row,
                                };
                                eval_expr(engine, session, de, &rctx, ctes, Some(&rows[ri].1))?
                            }
                            _ => SqlValue::Null,
                        };
                        let target_pos = if upper == "LAG" {
                            pos.checked_sub(offset)
                        } else {
                            let p = pos + offset;
                            if p < plen {
                                Some(p)
                            } else {
                                None
                            }
                        };
                        match (target_pos, &arg0_vals) {
                            (Some(tp), Some(vs)) => vs[tp].clone(),
                            _ => default_val,
                        }
                    }
                    "FIRST_VALUE" | "LAST_VALUE" | "SUM" | "AVG" | "COUNT" | "COUNT_BIG"
                    | "MIN" | "MAX" | "PRODUCT" => {
                        let (frame_start, frame_end) = compute_window_frame_bounds(
                            engine,
                            session,
                            spec,
                            pos,
                            plen,
                            &sorted_keys,
                            collation,
                            ctes,
                            outer_row,
                        )?;
                        if frame_start > frame_end || frame_start >= plen {
                            if upper == "COUNT" {
                                SqlValue::I32(0)
                            } else if upper == "COUNT_BIG" {
                                SqlValue::I64(0)
                            } else {
                                SqlValue::Null
                            }
                        } else {
                            let slice_end = frame_end.min(plen - 1);
                            match upper.as_str() {
                                "FIRST_VALUE" => arg0_vals
                                    .as_ref()
                                    .map(|vs| vs[frame_start].clone())
                                    .unwrap_or(SqlValue::Null),
                                "LAST_VALUE" => arg0_vals
                                    .as_ref()
                                    .map(|vs| vs[slice_end].clone())
                                    .unwrap_or(SqlValue::Null),
                                "COUNT" => {
                                    if matches!(args.first(), Some(FunctionArg::Star)) {
                                        SqlValue::I32((slice_end - frame_start + 1) as i32)
                                    } else {
                                        let c = arg0_vals.as_ref().map(|vs| {
                                            vs[frame_start..=slice_end]
                                                .iter()
                                                .filter(|v| !v.is_null())
                                                .count()
                                        }).unwrap_or(0);
                                        SqlValue::I32(c as i32)
                                    }
                                }
                                "COUNT_BIG" => {
                                    if matches!(args.first(), Some(FunctionArg::Star)) {
                                        SqlValue::I64((slice_end - frame_start + 1) as i64)
                                    } else {
                                        let c = arg0_vals.as_ref().map(|vs| {
                                            vs[frame_start..=slice_end]
                                                .iter()
                                                .filter(|v| !v.is_null())
                                                .count()
                                        }).unwrap_or(0);
                                        SqlValue::I64(c as i64)
                                    }
                                }
                                "SUM" => {
                                    let mut acc: Option<SqlValue> = None;
                                    // SUM de tinyint/smallint é int no SQL Server.
                                    let widen = |v: &SqlValue| match v {
                                        SqlValue::I8(_) | SqlValue::I16(_) => SqlValue::I32(v.to_i64().unwrap_or(0) as i32),
                                        other => other.clone(),
                                    };
                                    if let Some(vs) = &arg0_vals {
                                        for v in &vs[frame_start..=slice_end] {
                                            if !v.is_null() {
                                                acc = match acc {
                                                    None => Some(widen(v)),
                                                    Some(cur) => Some(cur.add(&widen(v))?),
                                                };
                                            }
                                        }
                                    }
                                    acc.unwrap_or(SqlValue::Null)
                                }
                                "AVG" => {
                                    let mut sum = 0.0f64;
                                    let mut cnt = 0usize;
                                    if let Some(vs) = &arg0_vals {
                                        for v in &vs[frame_start..=slice_end] {
                                            if !v.is_null() {
                                                sum += v.to_f64()?;
                                                cnt += 1;
                                            }
                                        }
                                    }
                                    if cnt == 0 {
                                        SqlValue::Null
                                    } else {
                                        SqlValue::F64(sum / cnt as f64)
                                    }
                                }
                                "MIN" => {
                                    let mut best: Option<SqlValue> = None;
                                    if let Some(vs) = &arg0_vals {
                                        for v in &vs[frame_start..=slice_end] {
                                            if !v.is_null() {
                                                best = match best {
                                                    None => Some(v.clone()),
                                                    Some(cur) => {
                                                        if sql_value_cmp(v, &cur, collation)
                                                            == Ordering::Less
                                                        {
                                                            Some(v.clone())
                                                        } else {
                                                            Some(cur)
                                                        }
                                                    }
                                                };
                                            }
                                        }
                                    }
                                    best.unwrap_or(SqlValue::Null)
                                }
                                "MAX" => {
                                    let mut best: Option<SqlValue> = None;
                                    if let Some(vs) = &arg0_vals {
                                        for v in &vs[frame_start..=slice_end] {
                                            if !v.is_null() {
                                                best = match best {
                                                    None => Some(v.clone()),
                                                    Some(cur) => {
                                                        if sql_value_cmp(v, &cur, collation)
                                                            == Ordering::Greater
                                                        {
                                                            Some(v.clone())
                                                        } else {
                                                            Some(cur)
                                                        }
                                                    }
                                                };
                                            }
                                        }
                                    }
                                    best.unwrap_or(SqlValue::Null)
                                }
                                "PRODUCT" => {
                                    let vs: Vec<SqlValue> = arg0_vals
                                        .as_ref()
                                        .map(|vs| vs[frame_start..=slice_end].iter().filter(|v| !v.is_null()).cloned().collect())
                                        .unwrap_or_default();
                                    product_of(&vs)?
                                }
                                _ => SqlValue::Null,
                            }
                        }
                    }
                    _ => {
                        return Err(CasError::Sql {
                            number: 195,
                            message: format!(
                                "'{}' is not a recognized window function.",
                                name.full_name()
                            ),
                        });
                    }
                };

                rows[ri].1.insert(wkey.clone(), val);
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compute_window_frame_bounds(
    engine: &Engine,
    session: &mut SessionState,
    spec: &WindowSpec,
    pos: usize,
    plen: usize,
    sorted_keys: &[Vec<SqlValue>],
    collation: Collation,
    ctes: &CteMap,
    outer_row: Option<&RowContext<'_>>,
) -> CasResult<(usize, usize)> {
    let empty_ctx = match outer_row {
        Some(o) => RowContext::with_outer(o),
        None => RowContext::empty(),
    };

    if let Some(ref frame) = spec.frame {
        let start = resolve_frame_bound(
            engine,
            session,
            &frame.start,
            frame.units,
            true,
            pos,
            plen,
            sorted_keys,
            collation,
            &empty_ctx,
            ctes,
        )?;
        let end = match &frame.end {
            Some(b) => resolve_frame_bound(
                engine,
                session,
                b,
                frame.units,
                false,
                pos,
                plen,
                sorted_keys,
                collation,
                &empty_ctx,
                ctes,
            )?,
            None => pos,
        };
        return Ok((start, end));
    }

    // SQL Server default frame:
    // - If ORDER BY is specified: RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW (peers included!)
    // - If no ORDER BY: entire partition (0..plen-1)
    if spec.order_by.is_empty() {
        Ok((0, plen.saturating_sub(1)))
    } else {
        let mut peer_end = pos;
        while peer_end + 1 < plen
            && sorted_keys[peer_end + 1]
                .iter()
                .zip(sorted_keys[pos].iter())
                .all(|(a, b)| sql_value_eq_for_grouping(a, b, collation))
        {
            peer_end += 1;
        }
        Ok((0, peer_end))
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_frame_bound(
    engine: &Engine,
    session: &mut SessionState,
    bound: &WindowFrameBound,
    units: WindowFrameUnits,
    is_start: bool,
    pos: usize,
    plen: usize,
    sorted_keys: &[Vec<SqlValue>],
    collation: Collation,
    empty_ctx: &RowContext<'_>,
    ctes: &CteMap,
) -> CasResult<usize> {
    match bound {
        WindowFrameBound::UnboundedPreceding => Ok(0),
        WindowFrameBound::UnboundedFollowing => Ok(plen.saturating_sub(1)),
        WindowFrameBound::CurrentRow => {
            if units == WindowFrameUnits::Range && !sorted_keys[pos].is_empty() {
                if is_start {
                    let mut p = pos;
                    while p > 0
                        && sorted_keys[p - 1]
                            .iter()
                            .zip(sorted_keys[pos].iter())
                            .all(|(a, b)| sql_value_eq_for_grouping(a, b, collation))
                    {
                        p -= 1;
                    }
                    Ok(p)
                } else {
                    let mut p = pos;
                    while p + 1 < plen
                        && sorted_keys[p + 1]
                            .iter()
                            .zip(sorted_keys[pos].iter())
                            .all(|(a, b)| sql_value_eq_for_grouping(a, b, collation))
                    {
                        p += 1;
                    }
                    Ok(p)
                }
            } else {
                Ok(pos)
            }
        }
        WindowFrameBound::Preceding(e) => {
            let n = eval_expr(engine, session, e, empty_ctx, ctes, None)?
                .to_i64()?
                .max(0) as usize;
            Ok(pos.saturating_sub(n))
        }
        WindowFrameBound::Following(e) => {
            let n = eval_expr(engine, session, e, empty_ctx, ctes, None)?
                .to_i64()?
                .max(0) as usize;
            Ok((pos + n).min(plen.saturating_sub(1)))
        }
    }
}

// ============================================================================
// SELECT ... INTO
// ============================================================================

fn materialize_select_into(
    engine: &Engine,
    session: &mut SessionState,
    target: &ObjectName,
    rs: &ResultSet,
) -> CasResult<usize> {
    let raw_name = target.name();
    let cols_meta: Vec<ColumnMeta> = rs
        .columns
        .iter()
        .enumerate()
        .map(|(i, tc)| {
            let name = if tc.name.is_empty() {
                format!("col{}", i + 1)
            } else {
                tc.name.clone()
            };
            if let SqlType::ClrUdt(ty) = &tc.sql_type {
                let physical = SqlType::VarBinary { max: usize::try_from(ty.maximum).ok() };
                let mut col = ColumnMeta::new(name, sql_type_to_string(&physical), tc.nullable, false);
                col.clr_type = Some((**ty).clone());
                col
            } else {
                ColumnMeta::new(name, sql_type_to_string(&tc.sql_type), tc.nullable, false)
            }
        })
        .collect();
    if !raw_name.starts_with('#') {
        let db = target.database().unwrap_or(&session.current_db);
        let cat = engine.catalog.lock().unwrap();
        if crate::ledger::database_enabled(&cat, db) {
            for column in cols_meta.iter().filter(|col| col.clr_type.is_some()) { crate::ledger::reject_type(column)?; }
        }
    }
    let mut checked_rows = None;
    for (index, col) in cols_meta.iter().enumerate() {
        let Some(ty) = &col.clr_type else { continue };
        crate::clr::authorize_type(engine, session, ty)?;
        let rows = checked_rows.get_or_insert_with(|| rs.rows.clone());
        for block in rows.chunks_mut(cassql_platform::clr_host::CLR_BLOCK) {
            use cassql_platform::clr_host::{ClrType, ClrUdtCall, ClrUdtOp};
            let mut args = Vec::new();
            for row in block.iter() {
                match row.get(index) {
                    Some(value @ (SqlValue::Bytes(_) | SqlValue::Null)) => args.push(vec![value.clone()]),
                    _ => return Err(crate::clr::udt_value_unavailable()),
                }
            }
            if args.iter().all(|row| row[0].is_null()) { continue; }
            let validated = crate::clr::udt_rows(engine, session, ty, ClrUdtCall {
                op: ClrUdtOp::Validate, member: "", arguments: &[ClrType::Binary], result: ClrType::Binary, udt_result: true,
            }, &args)?;
            for (row, value) in block.iter_mut().zip(validated) { row[index] = value; }
        }
    }

    if raw_name.starts_with('#') {
        let key = raw_name.to_ascii_lowercase();
        let meta = TableMeta {
            object_id: 0,
            database: "tempdb".into(),
            schema: "dbo".into(),
            name: raw_name.to_string(),
            columns: cols_meta,
            constraints: Vec::new(),
            indexes: Vec::new(),
            storage_key: key.clone(),
            created_at_ms: 0,
            modified_at_ms: 0,
            partition_map: None,
            queue: None,
            ledger: None,
            internal: false,
        };
        let count = rs.rows.len();
        session.create_temp_table(key, meta, checked_rows.unwrap_or_else(|| rs.rows.clone()));
        return Ok(count);
    }

    let db = target.database().unwrap_or(&session.current_db).to_string();
    let schema = target.schema().unwrap_or("dbo").to_string();
    for ty in cols_meta.iter().filter_map(|col| col.clr_type.as_ref()) {
        if !ty.database.eq_ignore_ascii_case(&db) { return Err(crate::clr::udt_value_unavailable()); }
        crate::clr::authorize_type(engine, session, ty)?;
    }
    let mut cat = engine.catalog.lock().unwrap();
    if crate::ledger::database_enabled(&cat, &db) {
        drop(cat);
        return crate::ledger::select_into(engine, session, (&db, &schema, raw_name), cols_meta, &rs.rows);
    }
    let meta = cat.create_table_in_db(&db, &schema, raw_name, cols_meta)?;
    let sk = meta.storage_key.clone();
    if let Some(tid) = session.current_txn {
        crate::log_new_table(engine, tid, &cat, &meta)?;
    }
    let mut inserted = 0usize;
    for row in checked_rows.as_ref().unwrap_or(&rs.rows) {
        let bytes = serde_json::to_vec(row)?;
        cat.storage().insert_row_returning_id(&sk, bytes)?;
        inserted += 1;
    }
    // PERF: um unico flush/fsync para o lote inteiro (antes: fsync de dados + catalogo por linha).
    cat.storage().commit_flush()?;
    Ok(inserted)
}

// ============================================================================
// FOR JSON PATH/AUTO & FOR XML PATH/RAW/AUTO
// ============================================================================

fn apply_for_clause(rs: ResultSet, fc: &ForClause) -> CasResult<ResultSet> {
    match fc {
        ForClause::Json { mode, options } => {
            let include_nulls = options
                .iter()
                .any(|o| o.eq_ignore_ascii_case("INCLUDE_NULL_VALUES"));
            let without_wrapper = options
                .iter()
                .any(|o| o.eq_ignore_ascii_case("WITHOUT_ARRAY_WRAPPER"));
            let root_name = options.iter().find_map(|o| {
                let u = o.to_ascii_uppercase();
                if u.starts_with("ROOT") {
                    if let Some(start) = o.find('(') {
                        let inner = o[start + 1..].trim_end_matches(')').trim().trim_matches('\'');
                        if !inner.is_empty() {
                            return Some(inner.to_string());
                        }
                    }
                    Some("root".to_string())
                } else {
                    None
                }
            });

            let mut arr: Vec<OJson> = Vec::with_capacity(rs.rows.len());
            for row in &rs.rows {
                let mut obj: Vec<(String, OJson)> = Vec::new();
                for (i, col) in rs.columns.iter().enumerate() {
                    let val = row.get(i).cloned().unwrap_or(SqlValue::Null);
                    if val.is_null() && !include_nulls {
                        continue;
                    }
                    let jv = OJson::Val(sql_value_to_json(&val));
                    let cname = if col.name.is_empty() {
                        format!("col{}", i + 1)
                    } else {
                        col.name.clone()
                    };
                    if *mode == ForJsonMode::Path && cname.contains('.') {
                        insert_nested_ojson(&mut obj, &cname, jv);
                    } else {
                        obj.push((cname, jv));
                    }
                }
                arr.push(OJson::Obj(obj));
            }

            let json_str = if let Some(root) = root_name {
                format!(
                    "{{{}:{}}}",
                    serde_json::to_string(&root)?,
                    ojson_to_string(&OJson::Arr(arr))
                )
            } else if without_wrapper {
                arr.iter().map(ojson_to_string).collect::<Vec<_>>().join(",")
            } else {
                ojson_to_string(&OJson::Arr(arr))
            };

            Ok(ResultSet {
                columns: vec![TypedColumn {
                    name: "JSON_F52E2B61-18A1-11d1-B105-00805F49916B".into(),
                    sql_type: SqlType::NVarChar { max: None },
                    nullable: true,
                }],
                rows: vec![vec![SqlValue::String(json_str)]],
            })
        }
        ForClause::Xml {
            mode,
            element_name,
            options,
        } => {
            let elements_mode = *mode == ForXmlMode::Path
                || options.iter().any(|o| o.eq_ignore_ascii_case("ELEMENTS"));
            let root_name = options.iter().find_map(|o| {
                let u = o.to_ascii_uppercase();
                if u.starts_with("ROOT") {
                    if let Some(start) = o.find('(') {
                        let inner = o[start + 1..].trim_end_matches(')').trim().trim_matches('\'');
                        if !inner.is_empty() {
                            return Some(inner.to_string());
                        }
                    }
                    Some("root".to_string())
                } else {
                    None
                }
            });

            let tag = match element_name {
                Some(n) => n.clone(),
                None => "row".to_string(),
            };

            let mut xml = String::new();
            if let Some(ref r) = root_name {
                xml.push('<');
                xml.push_str(r);
                xml.push('>');
            }

            for row in &rs.rows {
                if elements_mode {
                    if !tag.is_empty() {
                        xml.push('<');
                        xml.push_str(&tag);
                        // FOR XML PATH: columns aliased '@name' become attributes of the row element
                        if *mode == ForXmlMode::Path {
                            for (i, col) in rs.columns.iter().enumerate() {
                                if let Some(an) = col.name.strip_prefix('@') {
                                    let val = row.get(i).cloned().unwrap_or(SqlValue::Null);
                                    if !val.is_null() {
                                        xml.push(' ');
                                        xml.push_str(an);
                                        xml.push_str("=\"");
                                        xml.push_str(&xml_escape(&val.to_string_repr()));
                                        xml.push('"');
                                    }
                                }
                            }
                        }
                        xml.push('>');
                    }
                    for (i, col) in rs.columns.iter().enumerate() {
                        let val = row.get(i).cloned().unwrap_or(SqlValue::Null);
                        if val.is_null() {
                            continue;
                        }
                        if *mode == ForXmlMode::Path && !tag.is_empty() && col.name.starts_with('@') {
                            continue;
                        }
                        let escaped = xml_escape(&val.to_string_repr());
                        if col.name.is_empty() {
                            xml.push_str(&escaped);
                        } else {
                            xml.push('<');
                            xml.push_str(&col.name);
                            xml.push('>');
                            xml.push_str(&escaped);
                            xml.push_str("</");
                            xml.push_str(&col.name);
                            xml.push('>');
                        }
                    }
                    if !tag.is_empty() {
                        xml.push_str("</");
                        xml.push_str(&tag);
                        xml.push('>');
                    }
                } else {
                    // RAW / AUTO attribute-centric default
                    let elem = if tag.is_empty() { "row" } else { tag.as_str() };
                    xml.push('<');
                    xml.push_str(elem);
                    for (i, col) in rs.columns.iter().enumerate() {
                        let val = row.get(i).cloned().unwrap_or(SqlValue::Null);
                        if val.is_null() {
                            continue;
                        }
                        let cname = if col.name.is_empty() {
                            format!("col{}", i + 1)
                        } else {
                            col.name.clone()
                        };
                        xml.push(' ');
                        xml.push_str(&cname);
                        xml.push_str("=\"");
                        xml.push_str(&xml_escape(&val.to_string_repr()));
                        xml.push('"');
                    }
                    xml.push_str("/>");
                }
            }

            if let Some(ref r) = root_name {
                xml.push_str("</");
                xml.push_str(r);
                xml.push('>');
            }

            Ok(ResultSet {
                columns: vec![TypedColumn {
                    name: "XML_F52E2B61-18A1-11d1-B105-00805F49916B".into(),
                    sql_type: SqlType::Xml,
                    nullable: true,
                }],
                rows: vec![vec![SqlValue::String(xml)]],
            })
        }
    }
}

fn sql_value_to_json(v: &SqlValue) -> serde_json::Value {
    match v {
        SqlValue::Null => serde_json::Value::Null,
        SqlValue::Bool(b) => serde_json::Value::Bool(*b),
        SqlValue::I8(n) => serde_json::json!(*n as u8),
        SqlValue::I16(n) => serde_json::json!(*n),
        SqlValue::I32(n) => serde_json::json!(*n),
        SqlValue::I64(n) => serde_json::json!(*n),
        SqlValue::F32(f) => serde_json::json!(*f),
        SqlValue::F64(f) => serde_json::json!(*f),
        SqlValue::Decimal { .. } => {
            if let Ok(f) = v.to_f64() {
                serde_json::json!(f)
            } else {
                serde_json::Value::String(v.to_string_repr())
            }
        }
        other => serde_json::Value::String(other.to_string_repr()),
    }
}

/// JSON tree that keeps object keys in insertion order (serde_json::Map here sorts alphabetically).
enum OJson {
    Val(serde_json::Value),
    Arr(Vec<OJson>),
    Obj(Vec<(String, OJson)>),
}

fn ojson_to_string(j: &OJson) -> String {
    match j {
        OJson::Val(v) => serde_json::to_string(v).unwrap_or_default(),
        OJson::Arr(a) => format!("[{}]", a.iter().map(ojson_to_string).collect::<Vec<_>>().join(",")),
        OJson::Obj(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap_or_default(), ojson_to_string(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

fn insert_nested_ojson(map: &mut Vec<(String, OJson)>, path: &str, val: OJson) {
    if let Some((head, tail)) = path.split_once('.') {
        let pos = match map.iter().position(|(k, _)| k == head) {
            Some(p) => p,
            None => {
                map.push((head.to_string(), OJson::Obj(Vec::new())));
                map.len() - 1
            }
        };
        if let OJson::Obj(child) = &mut map[pos].1 {
            insert_nested_ojson(child, tail, val);
        }
    } else {
        map.push((path.to_string(), val));
    }
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

pub(crate) fn infer_expr_column_name(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(s) => s.clone(),
        Expr::CompoundIdentifier(parts) => parts.last().cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

/// Verdadeiro só quando dá para provar que o texto é `varchar`/`char`; qualquer dúvida é falso.
fn is_ansi_text_expr(session: &SessionState, bindings: &[ColumnBinding], typed: &[TypedColumn], expr: &Expr) -> bool {
    let ansi_type = |t: &SqlType| matches!(t, SqlType::VarChar { .. } | SqlType::Char { .. });
    let check = |e: &Expr| is_ansi_text_expr(session, bindings, typed, e);
    let is_null = |e: &Expr| matches!(e, Expr::Literal(Literal::Null));
    // Há pelo menos um texto, e todos os que não são NULL literal são varchar.
    let all = |list: Vec<&Expr>| {
        let mut texts = list.into_iter().filter(|e| !is_null(e)).peekable();
        texts.peek().is_some() && texts.all(check)
    };
    match expr {
        Expr::Literal(Literal::String(_)) => true,
        Expr::Cast { data_type, .. } | Expr::Convert { data_type, .. } => ansi_type(&crate::eval::cast_target_type(data_type)),
        Expr::Variable(v) => crate::procedural::exact_var_type(&session.variables, v).is_some_and(|t| ansi_type(&t)),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            infer_known_col_type(expr, bindings, typed).is_some_and(|t| ansi_type(&t))
        }
        Expr::Binary { left, op: BinOp::Add, right } => check(left) && check(right),
        Expr::Case { when_clauses, else_result, .. } => {
            all(when_clauses.iter().map(|(_, r)| r).chain(else_result.as_deref()).collect())
        }
        Expr::Collate { expr, .. } => check(expr),
        Expr::Function { name, args, .. } if name.parts.len() == 1 => {
            let args: Vec<Option<&Expr>> = args
                .iter()
                .map(|a| match a {
                    FunctionArg::Expr(e) => Some(e),
                    _ => None,
                })
                .collect();
            let Some(args) = args.into_iter().collect::<Option<Vec<_>>>() else { return false };
            let pick = |idx: &[usize]| all(idx.iter().filter_map(|&i| args.get(i).copied()).collect());
            match name.name().to_ascii_uppercase().as_str() {
                "UPPER" | "LOWER" | "LTRIM" | "RTRIM" | "REVERSE" | "SUBSTRING" | "LEFT" | "RIGHT" | "REPLICATE" | "MAX"
                | "MIN" | "NULLIF" | "FIRST_VALUE" | "LAST_VALUE" => pick(&[0]),
                "LAG" | "LEAD" => pick(&[0, 2]),
                "STRING_AGG" => pick(&[0, 1]),
                "STUFF" => pick(&[0, 3]),
                "ISNULL" => pick(&[usize::from(args.first().is_some_and(|e| is_null(e)))]),
                "TRIM" | "REPLACE" | "TRANSLATE" | "COALESCE" | "CONCAT" | "CONCAT_WS" => all(args.clone()),
                "IIF" | "CHOOSE" => all(args.iter().skip(1).copied().collect()),
                _ => false,
            }
        }
        _ => false,
    }
}

pub(crate) fn infer_known_col_type(
    expr: &Expr,
    bindings: &[ColumnBinding],
    typed: &[TypedColumn],
) -> Option<SqlType> {
    match expr {
        Expr::Identifier(name) => bindings
            .iter()
            .position(|b| b.column_name.eq_ignore_ascii_case(name))
            .and_then(|i| typed.get(i))
            .map(|c| c.sql_type.clone()),
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let col = &parts[parts.len() - 1];
            let tbl = &parts[parts.len() - 2];
            bindings
                .iter()
                .position(|b| {
                    b.column_name.eq_ignore_ascii_case(col)
                        && b.table_alias
                            .as_deref()
                            .map(|a| a.eq_ignore_ascii_case(tbl))
                            .unwrap_or(false)
                })
                .and_then(|i| typed.get(i))
                .map(|c| c.sql_type.clone())
        }
        // CAST/CONVERT sem tamanho: char/varchar/nchar/nvarchar/binary/varbinary valem 30 (no DECLARE valem 1); o tipo
        // anunciado com 1 fazia `CONVERT(varchar, data, 120)` chegar com 19 bytes numa coluna `varchar(1)`, e `SELECT INTO`
        // criava a tabela com `varchar(1)`.
        Expr::Cast { data_type, .. }
        | Expr::Convert { data_type, .. } => Some(crate::eval::cast_target_type(data_type)),
        Expr::Literal(Literal::Int(v)) => {
            if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
                Some(SqlType::Int)
            } else {
                Some(SqlType::BigInt)
            }
        }
        // ponytail: literais string = varchar / N'..' = nvarchar; NULL literal = int (como o SQL Server).
        Expr::Literal(Literal::String(s)) => Some(SqlType::VarChar {
            max: if s.len() <= 8000 { Some(s.chars().count().max(1)) } else { None },
        }),
        Expr::Literal(Literal::NString(s)) => Some(SqlType::NVarChar {
            max: Some(cassql_types::convert::utf16_len(s).max(1)).filter(|&len| len <= 4000),
        }),
        Expr::Literal(Literal::Null) => Some(SqlType::Int),
        // CAT: `CASE .. THEN -1 ELSE max_size * CONVERT(float,8) END` é float no SQL Server; o SMO faz cast para double
        // e quebra se o primeiro valor (-1) anunciar int.
        Expr::Binary { left, op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div, right } => {
            let is_f = |e: &Expr| matches!(infer_known_col_type(e, bindings, typed), Some(SqlType::Float { .. } | SqlType::Real));
            if is_f(left) || is_f(right) { Some(SqlType::Float { n: 53 }) } else { None }
        }
        Expr::Case { when_clauses, else_result, .. } => {
            let branch_f = |e: &Expr| matches!(infer_known_col_type(e, bindings, typed), Some(SqlType::Float { .. } | SqlType::Real));
            if when_clauses.iter().any(|(_, t)| branch_f(t)) || else_result.as_deref().is_some_and(branch_f) {
                Some(SqlType::Float { n: 53 })
            } else {
                // QRY: demais ramos pela precedencia de tipos do SQL Server (int x decimal -> decimal)
                promote_types_of(
                    when_clauses.iter().map(|(_, t)| t).chain(else_result.iter().map(|e| e.as_ref())),
                    bindings,
                    typed,
                )
            }
        }
        // SQL Server 2025: PRODUCT (com ou sem OVER) tem o tipo da tabela da documentação, o mesmo do binder;
        // sem isso a coluna era inferida da 1ª linha e um decimal maior era truncado no TDS.
        Expr::Function { name, args, .. } if name.parts.len() == 1 && name.name().eq_ignore_ascii_case("PRODUCT") => {
            let arg = match args.first() {
                Some(FunctionArg::Expr(e)) => infer_known_col_type(e, bindings, typed)?,
                _ => return None,
            };
            match arg {
                SqlType::TinyInt | SqlType::SmallInt | SqlType::Int => Some(SqlType::Int),
                SqlType::BigInt => Some(SqlType::BigInt),
                SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } => {
                    Some(SqlType::Decimal { precision: 38, scale: if scale == 0 { 0 } else { 6 } })
                }
                SqlType::Money | SqlType::SmallMoney => Some(SqlType::Money),
                SqlType::Float { .. } | SqlType::Real => Some(SqlType::Float { n: 53 }),
                _ => None,
            }
        }
        // SQL Server 2025: JSON_OBJECTAGG / JSON_ARRAYAGG devolvem nvarchar(max) (RETURNING JSON: ver binder).
        Expr::Function { name, .. }
            if name.parts.len() == 1
                && (name.name().eq_ignore_ascii_case("JSON_OBJECTAGG") || name.name().eq_ignore_ascii_case("JSON_ARRAYAGG")) =>
        {
            Some(SqlType::NVarChar { max: None })
        }
        Expr::Function { name, over: None, args, .. } if name.parts.len() == 1 => {
            match name.name().to_ascii_uppercase().as_str() {
                // ISNULL takes the type of its first argument (SMO reads `ISNULL(bit_col, 0)` as bit).
                // ponytail: coluna de view de catálogo vazia chega como nvarchar(max) (tipo "desconhecido");
                // ISNULL(col, 0) então assume o tipo do fallback, senão o SMO falha ao converter enum.
                "ISNULL" => {
                    let tipo = |i: usize| match args.get(i) {
                        Some(FunctionArg::Expr(e)) => infer_known_col_type(e, bindings, typed),
                        _ => None,
                    };
                    // ISNULL(NULL, x): o NULL literal assume o tipo de x (senão `ISNULL(NULL,'z')` vira int e devolve 0).
                    let first_is_null = matches!(
                        args.first(),
                        Some(FunctionArg::Expr(Expr::Literal(Literal::Null)))
                    );
                    if first_is_null {
                        return tipo(1);
                    }
                    match (tipo(0), tipo(1)) {
                        (Some(SqlType::NVarChar { max: None }), Some(t))
                            if !matches!(t, SqlType::NVarChar { .. } | SqlType::VarChar { .. }) =>
                        {
                            Some(t)
                        }
                        (None, t) => t,
                        (t, _) => t,
                    }
                }
                "GETDATE" | "GETUTCDATE" | "CURRENT_TIMESTAMP" | "DATETIMEFROMPARTS" => Some(SqlType::DateTime),
                f @ ("LEN" | "DATALENGTH" | "CHARINDEX" | "PATINDEX")
                    if !(cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2()) => {
                    let ty = match args.get(usize::from(matches!(f, "CHARINDEX" | "PATINDEX"))) {
                        Some(FunctionArg::Expr(e)) => infer_known_col_type(e, bindings, typed),
                        _ => None,
                    };
                    match ty {
                        Some(SqlType::VarChar { max: None } | SqlType::NVarChar { max: None }) => Some(SqlType::BigInt),
                        Some(SqlType::VarBinary { max: None }) if f != "PATINDEX" => Some(SqlType::BigInt),
                        _ if f != "DATALENGTH" => Some(SqlType::Int),
                        _ => None,
                    }
                }
                "LEN" | "CHARINDEX" | "PATINDEX" => Some(SqlType::Int),
                // QRY: tipos anunciados ao driver.
                "SCOPE_IDENTITY" | "IDENT_CURRENT" => Some(SqlType::Numeric { precision: 38, scale: 0 }),
                "DB_ID" | "SCHEMA_ID" => Some(SqlType::Int),
                // SQL Server 2025
                "EDIT_DISTANCE" | "EDIT_DISTANCE_SIMILARITY" | "JARO_WINKLER_SIMILARITY" => Some(SqlType::Int),
                "JARO_WINKLER_DISTANCE" | "VECTOR_NORM" => Some(SqlType::Float { n: 53 }),
                "UNISTR" => Some(SqlType::NVarChar { max: None }),
                // (max) quando a entrada é varbinary(max)/varbinary(n > 6000) ou varchar(max), como na documentação.
                f @ ("BASE64_ENCODE" | "BASE64_DECODE") => {
                    let arg = match args.first() {
                        Some(FunctionArg::Expr(Expr::Literal(Literal::Hex(b)))) => Some(SqlType::VarBinary { max: Some(b.len().max(1)) }),
                        Some(FunctionArg::Expr(e)) => infer_known_col_type(e, bindings, typed),
                        _ => None,
                    };
                    // só um tamanho CONHECIDO e pequeno dá 8000; tipo desconhecido (variável) ou `binary(n > 6000)` dá `max`, senão o
                    // encoder cortava o valor em 8000 sem erro e o `SELECT INTO` criava a coluna menor que o dado
                    let pequeno = match (f, &arg) {
                        ("BASE64_ENCODE", Some(SqlType::VarBinary { max: Some(n) } | SqlType::Binary { len: n })) => *n <= 6000,
                        ("BASE64_DECODE", Some(SqlType::VarChar { max: Some(_) } | SqlType::NVarChar { max: Some(_) } | SqlType::Char { .. } | SqlType::NChar { .. })) => true,
                        _ => false,
                    };
                    let max = if pequeno { Some(8000) } else { None };
                    Some(if f == "BASE64_ENCODE" { SqlType::VarChar { max } } else { SqlType::VarBinary { max } })
                }
                // só herda o tipo de um argumento `vector`: com texto (`'[3,4]'`) o resultado é `vector` e anunciar o tipo do
                // texto quebrava a leitura do cliente e o `SELECT INTO` criava `varchar(10)` com 31 caracteres (R15-D2)
                "VECTOR_NORMALIZE" => match args.first() {
                    Some(FunctionArg::Expr(e)) => match infer_known_col_type(e, bindings, typed) {
                        Some(t @ SqlType::Vector { .. }) => Some(t),
                        _ => None,
                    },
                    _ => None,
                },
                "VECTORPROPERTY" => match args.get(1) {
                    Some(FunctionArg::Expr(Expr::Literal(Literal::String(p) | Literal::NString(p)))) => {
                        Some(if p.eq_ignore_ascii_case("Dimensions") { SqlType::Int } else { SqlType::NVarChar { max: Some(128) } })
                    }
                    _ => None,
                },
                "SERVERPROPERTY" | "DATABASEPROPERTYEX" | "SESSIONPROPERTY" | "CONNECTIONPROPERTY" => {
                    Some(SqlType::SqlVariant)
                }
                "COALESCE" => promote_types_of(
                    args.iter().filter_map(|a| match a {
                        FunctionArg::Expr(e) => Some(e),
                        _ => None,
                    }),
                    bindings,
                    typed,
                ),
                "IIF" => promote_types_of(
                    args.iter().skip(1).filter_map(|a| match a {
                        FunctionArg::Expr(e) => Some(e),
                        _ => None,
                    }),
                    bindings,
                    typed,
                ),
                _ => None,
            }
        }
        Expr::Variable(v) if v.eq_ignore_ascii_case("@@IDENTITY") => Some(SqlType::Numeric { precision: 38, scale: 0 }),
        Expr::Variable(v) if v.eq_ignore_ascii_case("@@ROWCOUNT") => Some(SqlType::Int),
        Expr::Collate { expr, .. } => infer_known_col_type(expr, bindings, typed),
        _ => None,
    }
}

/// QRY: tipo resultante de ramos CASE/COALESCE/IIF pela precedencia de tipos do SQL Server.
/// Devolve None se algum ramo (que nao seja NULL literal) tem tipo desconhecido.
fn promote_types_of<'a>(
    branches: impl Iterator<Item = &'a Expr>,
    bindings: &[ColumnBinding],
    typed: &[TypedColumn],
) -> Option<SqlType> {
    let mut best: Option<SqlType> = None;
    for b in branches {
        if matches!(b, Expr::Literal(Literal::Null)) {
            continue;
        }
        let t = infer_known_col_type(b, bindings, typed)?;
        best = Some(match best {
            None => t,
            Some(cur) => promote_pair(&cur, &t)?,
        });
    }
    best
}

fn promote_pair(a: &SqlType, b: &SqlType) -> Option<SqlType> {
    let is_text = |t: &SqlType| matches!(t, SqlType::Char { .. } | SqlType::VarChar { .. } | SqlType::NChar { .. } | SqlType::NVarChar { .. });
    if a == b {
        return Some(a.clone());
    }
    // texto x numero / tipos opacos: deixa a inferencia por linhas decidir
    let is_num = |t: &SqlType| matches!(t, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Float { .. } | SqlType::Real | SqlType::Money | SqlType::SmallMoney);
    if !((is_text(a) && is_text(b)) || (is_num(a) && is_num(b))) {
        return None;
    }
    if is_text(a) && is_text(b) {
        let len = |t: &SqlType| match t {
            SqlType::Char { len } | SqlType::NChar { len } => Some(*len),
            SqlType::VarChar { max } | SqlType::NVarChar { max } => *max,
            _ => None,
        };
        let n = matches!(a, SqlType::NChar { .. } | SqlType::NVarChar { .. }) || matches!(b, SqlType::NChar { .. } | SqlType::NVarChar { .. });
        let max = match (len(a), len(b)) {
            (Some(x), Some(y)) => Some(x.max(y)),
            _ => None,
        };
        return Some(if n { SqlType::NVarChar { max } } else { SqlType::VarChar { max } });
    }
    let hp = cassql_types::higher_precedence(a, b);
    if matches!(hp, SqlType::Decimal { .. } | SqlType::Numeric { .. }) {
        let sc = |t: &SqlType| match t {
            SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } => *scale,
            _ => 0,
        };
        return Some(SqlType::Decimal { precision: 38, scale: sc(a).max(sc(b)) });
    }
    Some(hp)
}

#[cfg(test)]
mod qry_tests {
    use crate::Engine;
    use cassql_types::SqlValue;

    fn engine(tag: &str) -> (Engine, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cassql_qry_{}_{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Engine::open(dir.clone()).unwrap(), dir)
    }

    /// Erros de statement chegam como `ExecEvent::Error` (lote nao aborta); devolve a mensagem, se houver.
    fn err_of(e: &mut Engine, sql: &str) -> Option<String> {
        match e.execute(sql) {
            Err(x) => Some(x.to_string()),
            Ok(r) => r.events.iter().find_map(|ev| match ev {
                crate::ExecEvent::Error(x) => Some(x.message.clone()),
                _ => None,
            }),
        }
    }

    #[test]
    fn qry_hadr_so_na_leitura_local_com_permissao() {
        use cassql_catalog::system_views::{HaReplica, HaStatus};
        use cassql_types::SqlType;
        use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

        let (mut e, dir) = engine("hadr");
        let property = "SELECT CAST(SERVERPROPERTY('IsHadrEnabled') AS INT)";
        let sql = "SELECT s.raft_term, d.raft_entries_behind FROM sys.dm_hadr_availability_replica_states s \
            JOIN sys.dm_hadr_database_replica_states d ON s.replica_id = d.replica_id WHERE d.database_id = 1";
        let views = [
            ("SELECT failure_condition_level, automated_backup_preference, version, resource_id, basic_features, cluster_type, cluster_type_desc FROM sys.availability_groups",
                vec![SqlType::Int, SqlType::TinyInt, SqlType::SmallInt, SqlType::NVarChar { max: Some(40) }, SqlType::Bit, SqlType::TinyInt, SqlType::NVarChar { max: Some(60) }],
                vec![SqlValue::Null, SqlValue::Null, SqlValue::Null, SqlValue::Null, SqlValue::Bool(false), SqlValue::I8(2), SqlValue::String("EXTERNAL".into())]),
            ("SELECT owner_sid FROM sys.availability_replicas", vec![SqlType::VarBinary { max: Some(85) }], vec![SqlValue::Null]),
            ("SELECT primary_replica FROM sys.dm_hadr_availability_group_states", vec![SqlType::VarChar { max: Some(128) }], vec![SqlValue::Null]),
            ("SELECT recovery_health, current_configuration_commit_start_time_utc, raft_is_voter FROM sys.dm_hadr_availability_replica_states",
                vec![SqlType::TinyInt, SqlType::DateTime, SqlType::Bit], vec![SqlValue::Null, SqlValue::Null, SqlValue::Bool(true)]),
            ("SELECT last_hardened_lsn, last_redone_lsn, redo_queue_size FROM sys.dm_hadr_database_replica_states WHERE database_id = 1",
                vec![SqlType::Numeric { precision: 25, scale: 0 }, SqlType::Numeric { precision: 25, scale: 0 }, SqlType::BigInt],
                vec![SqlValue::Null, SqlValue::Decimal { value: 0, scale: 0 }, SqlValue::Null]),
            ("SELECT quorum_type_desc FROM sys.dm_hadr_cluster", vec![SqlType::VarChar { max: Some(50) }], vec![SqlValue::String("NODE_MAJORITY".into())]),
            ("SELECT member_name FROM sys.dm_hadr_cluster_members", vec![SqlType::NVarChar { max: Some(256) }], vec![SqlValue::Null]),
        ];
        let types = |out: &crate::ExecResult| out.typed_columns.iter().map(|col| col.sql_type.clone()).collect::<Vec<_>>();
        assert_eq!(e.execute(property).unwrap().typed_rows, [[SqlValue::I32(0)]]);
        assert!(e.execute(sql).unwrap().typed_rows.is_empty());
        for (view, expected_types, _) in &views {
            let out = e.execute(view).unwrap();
            assert!(out.typed_rows.is_empty(), "{view}");
            assert_eq!(&types(&out), expected_types, "{view}");
        }

        let samples = Arc::new(AtomicU64::new(0));
        let source: crate::HaStatusSource = Arc::new({ let samples = samples.clone(); move || {
            let term = samples.fetch_add(1, Ordering::Relaxed) + 1;
            Some(HaStatus { group_id: [1; 16], node_id: 1, leader: Some(1), term, committed: Some(term),
                quorum_committed: Some(term), applied: Some(0), quorum_recent: Some(true), replicas: vec![HaReplica {
                    id: 1, server_name: None, raft_addr: "127.0.0.1:17601".into(), voter: true, connected: Some(true),
                    replicated: None, entries_behind: Some(term), log_lost: None,
                }] })
        }});
        e.attach_ha_status(&source);
        assert_eq!(e.execute(property).unwrap().typed_rows, [[SqlValue::I32(1)]]);
        for term in [1, 2] {
            assert_eq!(e.execute(sql).unwrap().typed_rows, [[SqlValue::I64(term), SqlValue::I64(term)]]);
        }

        let mut reader = crate::SessionState { login_name: "leitor".into(), auth_disabled: false, ..Default::default() };
        e.execute("CREATE LOGIN leitor WITH PASSWORD = 'Abc12345', CHECK_POLICY = OFF; CREATE USER leitor FOR LOGIN leitor").unwrap();
        assert!(matches!(e.execute_in_session_strict(&mut reader, sql), Err(cassql_core::CasError::Sql { number: 300, .. })));
        e.execute("GRANT VIEW SERVER STATE TO leitor").unwrap();
        assert_eq!(e.execute_in_session_strict(&mut reader, sql).unwrap().typed_rows.len(), 1);
        assert_eq!(samples.load(Ordering::Relaxed), 3);

        cassql_core::det::scope(cassql_core::det::DetSeed::fresh(), || {
            assert_eq!(e.execute(property).unwrap().typed_rows, [[SqlValue::I32(0)]]);
            assert!(e.execute(sql).unwrap().typed_rows.is_empty());
        });
        assert_eq!(samples.load(Ordering::Relaxed), 3);

        for (view, expected_types, expected_row) in &views {
            let out = e.execute(view).unwrap();
            assert_eq!(out.typed_rows.as_slice(), std::slice::from_ref(expected_row), "{view}");
            assert_eq!(&types(&out), expected_types, "{view}");
            let empty = e.execute(&format!("SELECT TOP (0) * FROM ({view}) AS v")).unwrap();
            assert!(empty.typed_rows.is_empty(), "{view}");
            assert_eq!(&types(&empty), expected_types, "{view}");
        }
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn qry_builtin_permissions() {
        use cassql_types::SqlType;

        let (mut e, dir) = engine("builtin_permissions");
        for (class, count) in [("DEFAULT", 301), ("NULL", 301), ("''", 301), ("'sErVeR'", 51), ("'NAOHA'", 0)] {
            let result = e.execute(&format!("SELECT * FROM sys.fn_builtin_permissions({class})")).unwrap();
            assert_eq!(result.typed_rows.len(), count, "{class}");
            assert_eq!(result.columns, ["class_desc", "permission_name", "type", "covering_permission_name",
                "parent_class_desc", "parent_covering_permission_name"]);
            for column in &result.typed_columns {
                let ty = if column.name == "type" { SqlType::VarChar { max: Some(4) } } else { SqlType::NVarChar { max: Some(60) } };
                assert_eq!(column.sql_type, ty);
            }
        }
        let result = e.execute("SELECT p.type, p.covering_permission_name, p.parent_class_desc, p.parent_covering_permission_name FROM sys.fn_builtin_permissions('assembly') p WHERE p.permission_name = 'VIEW DEFINITION'").unwrap();
        assert_eq!(result.rows, [["VW  ", "CONTROL", "DATABASE", "VIEW PERFORMANCE DEFINITION"]]);
        let result = e.execute("SELECT COUNT(*) FROM sys.fn_builtin_permissions('SERVER') WHERE covering_permission_name IS NULL AND parent_class_desc IS NULL").unwrap();
        assert_eq!(result.typed_rows, [[SqlValue::I32(1)]]);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn qry_recursive_cte_limits_and_var_assign_and_collate() {
        let (mut e, dir) = engine("a");
        let cte = |n: u32, opt: &str| {
            format!("WITH r AS (SELECT 1 AS i UNION ALL SELECT i+1 FROM r WHERE i<{}) SELECT COUNT(*) FROM r {}", n, opt)
        };
        // 101 linhas = 100 niveis: passa; 102 linhas falha (530)
        assert_eq!(e.execute(&cte(101, "")).unwrap().typed_rows[0][0], SqlValue::I32(101));
        assert!(err_of(&mut e, &cte(102, "")).unwrap().contains("maximum recursion 100"));
        assert!(err_of(&mut e, &cte(10, "OPTION (MAXRECURSION 5)")).unwrap().contains("maximum recursion 5"));
        assert_eq!(e.execute(&cte(10000, "OPTION (MAXRECURSION 0)")).unwrap().typed_rows[0][0], SqlValue::I32(10000));

        e.execute("CREATE TABLE p (id INT PRIMARY KEY, v NVARCHAR(20), q INT)").unwrap();
        e.execute("INSERT INTO p VALUES (1, N'Álvaro', 3), (2, N'alvaro', 5), (3, N'Ana', 7)").unwrap();
        let r = e.execute("DECLARE @m INT, @c INT; SELECT @m = MAX(q), @c = COUNT(*) FROM p; SELECT @m, @c").unwrap();
        assert_eq!(r.typed_rows[0], vec![SqlValue::I32(7), SqlValue::I32(3)]);
        let r = e.execute("SELECT COUNT(*) FROM p WHERE v = N'alvaro' COLLATE Latin1_General_CI_AI").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(2));
        let r = e.execute("SELECT COUNT(*) FROM (SELECT DISTINCT v COLLATE Latin1_General_CI_AI AS x FROM p) t").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(2));
        let r = e.execute("SELECT STRING_AGG(CAST(id AS VARCHAR(5)), '-') WITHIN GROUP (ORDER BY id DESC) FROM p").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::String("3-2-1".into()));
        // coluna ambigua = 209
        let err = err_of(&mut e, "SELECT id FROM p a, p b").unwrap();
        assert!(err.contains("Ambiguous column name"), "{err}");
        // janela sem ORDER BY externo sai na ordem da janela
        let r = e.execute("SELECT id, ROW_NUMBER() OVER (ORDER BY q DESC) FROM p").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(3));
        // CASE/COALESCE promovem para decimal
        let r = e.execute("SELECT CASE WHEN 1=1 THEN 1 ELSE 2.5 END, COALESCE(1, 2.5)").unwrap();
        assert!(matches!(r.result_sets[0].columns[0].sql_type, cassql_types::SqlType::Decimal { scale: 1, .. }));
        // AVG(int) e int, AVG(decimal) tem escala 6
        let r = e.execute("SELECT AVG(q), AVG(q * 1.0) FROM p").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qry_big_in_subquery_and_expression_join_are_fast() {
        let (mut e, dir) = engine("b");
                e.execute("WITH r AS (SELECT 1 AS i UNION ALL SELECT i+1 FROM r WHERE i<3000) SELECT i INTO n2 FROM r OPTION (MAXRECURSION 0)").unwrap();
        let t = std::time::Instant::now();
        let r = e.execute("SELECT COUNT(*) FROM n2 WHERE i IN (SELECT i FROM n2 WHERE i % 2 = 0)").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(1500));
        let r = e.execute("SELECT COUNT(*) FROM n2 a JOIN n2 b ON a.i = b.i + 1").unwrap();
        assert_eq!(r.typed_rows[0][0], SqlValue::I32(2999));
        assert!(t.elapsed().as_secs() < 20, "lento: {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod join_key_tests {
    use super::*;
    use cassql_types::{datetime::TICKS_PER_DAY, sql_eq, SqlBool};

    const SEED: u64 = 0x0C05_5015_2026_1224;
    const PER_PAIR: usize = 20_000;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
        fn pick<T: Clone>(&mut self, from: &[T]) -> T {
            from[self.below(from.len() as u64) as usize].clone()
        }
    }

    /// Valor pequeno, para haver muitas igualdades, ou de borda.
    fn value(kind: &str, r: &mut Rng) -> SqlValue {
        let small = r.below(13) as i64 - 6;
        let border = r.below(6) == 0;
        let day = 20_000 + r.below(6) as i64;
        let ticks = day * TICKS_PER_DAY + r.pick(&[0, 0, 0, 1, 33_333, TICKS_PER_DAY / 2, TICKS_PER_DAY - 1]);
        match kind {
            "bit" => SqlValue::Bool(small > 0),
            "tinyint" => SqlValue::I8(if border { r.pick(&[127, -128, -1]) } else { small.unsigned_abs() as i8 }),
            "smallint" => SqlValue::I16(if border { r.pick(&[i16::MAX, i16::MIN, 255, 128]) } else { small as i16 }),
            "int" => SqlValue::I32(if border { r.pick(&[i32::MAX, i32::MIN, 100, 16_777_217]) } else { small as i32 }),
            "bigint" => SqlValue::I64(if border { r.pick(&[i64::MAX, i64::MIN, 1 << 53, (1 << 53) + 1, 100]) } else { small }),
            "decimal" => {
                let scale = r.below(7) as u8;
                let extra = if r.below(3) == 0 { r.below(10) as i128 } else { 0 };
                if border {
                    let (value, scale) = r.pick(&[(i64::MAX as i128, 0), (1 << 53, 0), (((1 << 53) + 1) * 100, 2), (25, 2), (1, 1), (10_i128.pow(37), 0), (10_i128.pow(37), 37)]);
                    SqlValue::Decimal { value, scale }
                } else {
                    SqlValue::Decimal { value: small as i128 * 10_i128.pow(scale as u32) + extra, scale }
                }
            }
            "float" => SqlValue::F64(if border { r.pick(&[-0.0, 0.1, 0.25, 9_007_199_254_740_992.0, 9.223_372_036_854_776e18, 1e300, 1e-9, f64::INFINITY]) } else { small as f64 / r.pick(&[1.0, 1.0, 2.0]) }),
            "real" => SqlValue::F32(if border { r.pick(&[-0.0, 0.1, 0.25, 16_777_216.0, 3.0e38]) } else { small as f32 }),
            "date" => SqlValue::Date(day as _),
            "datetime" => SqlValue::DateTime(ticks as _),
            "time" => SqlValue::Time((ticks - day * TICKS_PER_DAY) as _),
            "datetimeoffset" => SqlValue::DateTimeOffset(ticks as _, r.pick(&[0, 60, -180])),
            "guid" => SqlValue::Guid([r.below(5) as u8 * 0x3A; 16]),
            // texto de um valor do outro tipo, escrito de várias formas
            text => {
                let from = text.strip_prefix("texto de ").unwrap();
                let mut s = value(from, r).to_string_repr();
                match r.below(9) {
                    0 => s = format!(" {s} "),
                    1 => s = s.to_uppercase(),
                    2 => s = s.to_lowercase(),
                    3 if !s.starts_with('-') => s = format!("+{s}"),
                    4 if !s.starts_with('-') => s = format!("000{s}"),
                    5 if s.contains('.') => s.push_str("00"),
                    5 => s.push_str(".0"),
                    6 => s = r.pick(&["", "  ", "1e0", "1E2", "-0", "-0.0", ".5", "5.", "x", "$1", "1,000", "2024-10-04", "20241004"]).to_string(),
                    _ => {}
                }
                SqlValue::String(s)
            }
        }
    }

    /// Tipos com o mesmo primeiro byte na chave: entre eles, o JOIN usa `pair_key` direto, sem converter.
    fn family(kind: &str) -> &str {
        match kind {
            "bit" | "tinyint" | "smallint" | "int" | "bigint" => "inteiro",
            "float" | "real" => "float",
            other => other,
        }
    }

    /// Toda igualdade do `=` tem de dar a mesma chave, a convertida e, entre tipos da mesma família, a direta; e todo erro do `=` tem de
    /// levar ao par a par.
    #[test]
    fn chave_convertida_concorda_com_o_igual() {
        let numbers = ["bit", "tinyint", "smallint", "int", "bigint", "decimal", "float", "real"];
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (i, a) in numbers.iter().enumerate() {
            pairs.extend(numbers[i + 1..].iter().map(|b| (a.to_string(), b.to_string())));
            pairs.extend([a.to_string(), "int".into(), "decimal".into()].map(|from| (a.to_string(), format!("texto de {from}"))));
        }
        pairs.push(("date".into(), "datetime".into()));
        for a in ["date", "datetime", "time", "datetimeoffset", "guid"] {
            pairs.push((a.into(), format!("texto de {a}")));
        }
        pairs.push(("datetime".into(), "texto de date".into()));
        pairs.push(("date".into(), "texto de datetime".into()));
        pairs.push(("decimal".into(), "decimal".into()));
        let mut r = Rng(SEED);
        let (mut total, mut wrong) = (0, Vec::new());
        for (ka, kb) in &pairs {
            let (mut equal, mut errors, mut extra, mut direct_equal) = (0, 0, 0, 0);
            for _ in 0..PER_PAIR {
                let (a, b) = (value(ka, &mut r), value(kb, &mut r));
                let (a, b) = if r.below(2) == 0 { (a, b) } else { (b, a) };
                let key = |v: &SqlValue, other: &SqlValue| comparable(v, other).ok().flatten().map(|v| pair_key(v, Collation::default()));
                let keys = (key(&a, &b), key(&b, &a));
                let same = keys.0.is_some() && keys.0 == keys.1;
                let direct = [&a, &b].map(|v| pair_key(v.clone(), Collation::default()));
                let is_direct = direct[0][0] == direct[1][0];
                let bad = match sql_eq(&a, &b, Collation::default()) {
                    // sem chave num dos lados, o JOIN volta ao par a par, e não perde nada
                    Ok(SqlBool::True) => {
                        equal += 1;
                        direct_equal += is_direct as usize;
                        (is_direct && direct[0] != direct[1]) || (!same && keys.0.is_some() && keys.1.is_some())
                    }
                    Ok(_) => {
                        extra += same as usize;
                        false
                    }
                    Err(_) => {
                        errors += 1;
                        keys.0.is_some() && keys.1.is_some()
                    }
                };
                total += 1;
                if bad && wrong.len() < 40 {
                    wrong.push(format!("{ka} e {kb}, chave direta {is_direct}: {a:?} {b:?}"));
                }
            }
            println!("SORTEIO {ka} e {kb}: {PER_PAIR} pares, iguais {equal}, erro do `=` {errors}, chave igual sem o `=` {extra}, iguais pela chave direta {direct_equal}");
            assert_eq!(direct_equal, if family(ka) == family(kb) { equal } else { 0 }, "{ka} e {kb}: o sorteio não passou pela chave que o JOIN usa");
            assert!(equal > 200, "{ka} e {kb}: só {equal} igualdades, o sorteio não prova nada");
        }
        println!("SORTEIO semente {SEED:#x}, {} pares de tipos, {total} comparações", pairs.len());
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }
}
