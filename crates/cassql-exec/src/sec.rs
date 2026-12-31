//! SEC: seguranca do executor — autorizacao antes de cada statement, DDL de principals/permissoes,
//! EXECUTE AS, funcoes de seguranca, catalogos (`sys.*_permissions`, `*_role_members`...) e
//! procedures de sistema (`sp_addsrvrolemember`, `sp_password`...). A logica de dados mora em `cassql-auth`.

use crate::eval::resolve_object_with_synonym;
use crate::query::RelTable;
use crate::{Engine, ExecResult, ResultSet, SessionState, TypedColumn};
use cassql_auth::{
    Caller, LoginOpts, PermClass, PermSpec, PermVerb, Permission, PermissionState, Verdict,
};
use cassql_catalog::TableMeta;
use cassql_core::{CasError, CasResult};
use cassql_sql_parser::{
    AlterRoleAction, AlterTableAction, AssignOp, ColumnConstraint, ColumnDef, Cte, ExecuteAsKind, Expr, FunctionArg, GroupByExpr,
    InsertSource, Literal, MergeClause, MergeMatchedAction, ObjectName, OutputClause, PermissionAction, Query, Select, SelectItem, SetExpr,
    Statement, TableConstraint, TableFactor, TableWithJoins, WindowFrameBound,
};
use cassql_types::{SqlType, SqlValue};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::str::FromStr;

fn sql_err(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql {
        number,
        message: message.into(),
    }
}

pub(crate) fn caller(engine: &Engine, s: &SessionState) -> Caller {
    if let Some(identity) = &s.broker_identity { return identity.caller(); }
    if s.cluster_principal_id.is_some() {
        Caller::login(&s.login_name)
    } else {
        engine.auth.caller(s.session_id, &s.login_name)
    }
}

/// Sem conferência só com autenticação desligada (`--no-auth`) ou sysadmin. Login removido ou renomeado durante a sessão não
/// vira login interno: passa pelas permissões como qualquer outro.
fn unchecked(engine: &Engine, s: &SessionState, c: &Caller) -> bool {
    s.auth_disabled || engine.auth.is_sysadmin_caller(c)
}

/// DROP LOGIN com sessão aberta desse login: 15434, como o SQL Server.
fn ensure_not_logged_in(engine: &Engine, name: &str) -> CasResult<()> {
    let name = clean(name);
    if engine.diag.list_sessions().iter().any(|s| s.login_name.eq_ignore_ascii_case(&name)) {
        return Err(sql_err(15434, format!("Could not drop login '{}' as the user is currently logged in.", name)));
    }
    Ok(())
}

/// O login é o da própria sessão? Sob EXECUTE AS USER não: o dbo assumido alterava o login do dono do banco, em geral o sa.
fn is_own_login(c: &Caller, login: &str) -> bool {
    c.as_user.is_none() && login.eq_ignore_ascii_case(&c.login)
}

fn no_perm() -> CasError {
    sql_err(15247, "User does not have permission to perform this action.")
}

fn cannot_find(kind: &str, name: &str, verb: &str) -> String {
    format!(
        "Cannot {} the {} '{}', because it does not exist or you do not have permission.",
        verb, kind, name
    )
}

fn obj_not_found(name: &str) -> String {
    format!(
        "Cannot find the object \"{}\" because it does not exist or you do not have permission.",
        name
    )
}

// ============================================================================
// Resolucao de objetos
// ============================================================================

#[derive(Clone)]
struct Resolved {
    db: String,
    schema: String,
    name: String,
    cols: Vec<String>,
    udt_cols: Vec<String>,
}

fn is_special(name: &str) -> bool {
    name.starts_with('#') || name.starts_with('@')
}

fn resolve_table_or_view(engine: &Engine, session: &SessionState, name: &ObjectName) -> Option<Resolved> {
    if is_special(name.name()) {
        return None;
    }
    let cat = engine.catalog.lock().unwrap();
    let (db, schema, obj) = resolve_object_with_synonym(&cat, &session.current_db, name);
    if schema.eq_ignore_ascii_case("sys") || schema.eq_ignore_ascii_case("information_schema") {
        return None;
    }
    if let Some(t) = cat.get_table_in_db(&db, &schema, &obj) {
        return Some(Resolved {
            db,
            schema: t.schema.clone(),
            name: t.name.clone(),
            cols: t.columns.iter().map(|c| c.name.to_ascii_lowercase()).collect(),
            udt_cols: t.columns.iter().filter(|c| c.clr_type.is_some()).map(|c| c.name.to_ascii_lowercase()).collect(),
        });
    }
    if let Some(v) = cat.get_view_in_db(&db, &schema, &obj) {
        return Some(Resolved {
            db,
            schema: v.schema.clone(),
            name: v.name.clone(),
            cols: Vec::new(),
            udt_cols: v.columns.iter().filter(|c| c.clr_type.is_some()).map(|c| c.name.to_ascii_lowercase()).collect(),
        });
    }
    None
}

/// Colunas de uma consulta pelo texto dela, sem executá-la. Vazio: não deu para saber.
fn query_columns(cat: &cassql_catalog::CatalogManager, db: &str, q: &Query, depth: u8) -> Vec<String> {
    let mut body = &q.body;
    let sel = loop {
        match body {
            SetExpr::Select(sel) => break sel,
            SetExpr::Query(q) => body = &q.body,
            SetExpr::SetOperation { left, .. } => body = left,
            SetExpr::Values(_) => return Vec::new(),
        }
    };
    let mut items = Vec::new();
    crate::from_items(&sel.from, &mut items);
    let of_item = |item: &TableFactor| match item {
        TableFactor::Table { name, .. } => {
            let (db, schema, name) = resolve_object_with_synonym(cat, db, name);
            match (cat.get_table_in_db(&db, &schema, &name), cat.get_view_in_db(&db, &schema, &name)) {
                (Some(t), _) => t.columns.iter().map(|c| c.name.to_ascii_lowercase()).collect(),
                (None, Some(v)) if depth > 0 => view_columns(cat, &db, &v.definition_sql, depth - 1),
                _ => Vec::new(),
            }
        }
        TableFactor::Derived { subquery, .. } if depth > 0 => query_columns(cat, db, subquery, depth - 1),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => out.extend(items.iter().flat_map(|i| of_item(i))),
            SelectItem::QualifiedWildcard(p) => {
                let q = p.last().map_or("", String::as_str);
                out.extend(items.iter().filter(|i| crate::exposed_name(i).is_some_and(|(n, _)| n.eq_ignore_ascii_case(q))).flat_map(|i| of_item(i)));
            }
            SelectItem::Expr { alias: Some(name), .. } | SelectItem::Expr { expr: Expr::Identifier(name), .. } => out.push(name.to_ascii_lowercase()),
            SelectItem::Expr { expr: Expr::CompoundIdentifier(p), .. } => out.extend(p.last().map(|n| n.to_ascii_lowercase())),
            SelectItem::Expr { .. } | SelectItem::VarAssign { .. } => {}
        }
    }
    out
}

fn view_columns(cat: &cassql_catalog::CatalogManager, db: &str, definition: &str, depth: u8) -> Vec<String> {
    match cassql_sql_parser::parse_sql(definition).ok().and_then(|s| s.into_iter().next()) {
        Some(Statement::Query(q)) => query_columns(cat, db, &q, depth),
        _ => Vec::new(),
    }
}

/// Alvo de INSERT, UPDATE ou DELETE com as colunas também quando é view, e se é view.
fn resolve_dml(engine: &Engine, session: &SessionState, name: &ObjectName) -> Option<(Resolved, bool)> {
    let mut r = resolve_table_or_view(engine, session, name)?;
    let cat = engine.catalog.lock().unwrap();
    let view = cat.get_table_in_db(&r.db, &r.schema, &r.name).is_none();
    if view {
        r.cols = cat.get_view_in_db(&r.db, &r.schema, &r.name).map(|v| view_columns(&cat, &r.db, &v.definition_sql, 8)).unwrap_or_default();
    }
    drop(cat);
    Some((r, view))
}

fn db_schema_of(session: &SessionState, name: &ObjectName) -> (String, String) {
    (
        name.database().unwrap_or(&session.current_db).to_string(),
        name.schema()
            .filter(|s| !s.is_empty())
            .unwrap_or("dbo")
            .to_string(),
    )
}

/// Objeto do banco do módulo em execução: vale a cadeia de propriedade (todo objeto é do dbo). Em outro banco conta quem chama,
/// porque não há DB_CHAINING. DDL não encadeia e não passa por aqui.
fn authorize(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    (db, schema, name): (&str, &str, &str),
    perm: Permission,
    cols: &[String],
) -> CasResult<()> {
    session.permission_databases.lock().unwrap().insert(db.to_string());
    if session.broker_identity.is_none() && session.chain_db.as_deref().is_some_and(|d| d.eq_ignore_ascii_case(db)) {
        return Ok(());
    }
    engine.auth.authorize_object(c, db, schema, name, perm, cols)
}

/// `DECLARE @t schema.tipo_tabela` pede EXECUTE no tipo; no módulo vale a cadeia de propriedade, como em `authorize`.
pub(crate) fn check_table_type(engine: &Engine, session: &SessionState, ty: &cassql_catalog::UserTypeMeta) -> CasResult<()> {
    if caller_to_check(engine, session).is_none() {
        return Ok(());
    }
    session.permission_databases.lock().unwrap().insert(ty.database.clone());
    if session.broker_identity.is_none() && session.chain_db.as_deref().is_some_and(|d| d.eq_ignore_ascii_case(&ty.database)) {
        return Ok(());
    }
    crate::clr::authorize_type_name(engine, session, &engine.catalog.lock().unwrap(), (&ty.database, &ty.schema, &ty.name))
}

/// SELECT/INSERT/... sobre tabela ou view; `cols` vazio = objeto inteiro, `[""]` = "alguma coluna". `custom` é o erro do DDL.
fn check_obj(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    name: &ObjectName,
    perm: Permission,
    cols: &[String],
    custom: Option<(i32, String)>,
) -> CasResult<()> {
    let Some(r) = resolve_table_or_view(engine, session, name) else {
        return Ok(());
    };
    match custom {
        None => c_authorize(engine, session, c, &r, perm, cols),
        Some((number, message)) => {
            if engine.auth.can(c, &r.db, Some(&r.schema), Some(&r.name), perm, cols) == Verdict::Allowed {
                Ok(())
            } else {
                Err(sql_err(number, message.replace("{}", &r.name)))
            }
        }
    }
}

// ============================================================================
// Coleta de tabelas/colunas referenciadas por uma consulta
// ============================================================================

#[derive(Default)]
struct Refs<'a> {
    /// `(qualificador, coluna)`; qualificador vazio = coluna sem prefixo.
    cols: Vec<(String, String)>,
    udt_cols: Vec<(String, String)>,
    star: bool,
    qstars: Vec<String>,
    subs: Vec<&'a Query>,
    /// funções chamadas nas expressões (`dbo.f(..)`): as de usuário exigem EXECUTE (as embutidas não estão no catálogo)
    funcs: Vec<&'a ObjectName>,
    /// funções de tabela no FROM (`FROM dbo.f(..)`, `CROSS APPLY dbo.f(..)`): as de usuário exigem SELECT
    tvfs: Vec<&'a ObjectName>,
    /// sequências de `NEXT VALUE FOR` no texto: exigem UPDATE nelas (no DEFAULT da tabela, não)
    seqs: Vec<&'a str>,
}

/// Tabela já resolvida de um SELECT, com o alias: serve de escopo externo para a subconsulta correlata.
#[derive(Clone)]
struct OuterTable {
    r: Resolved,
    alias: Option<String>,
    /// Anota a coluna lida em vez de conferi-la.
    read: Option<Rc<RefCell<BTreeSet<String>>>>,
}

impl OuterTable {
    fn qual_ok(&self, q: &str) -> bool {
        q == self.r.name.to_ascii_lowercase() || self.alias.as_deref() == Some(q)
    }
}

/// Coleta colunas, subconsultas e funções de uma expressão. O `match` lista TODAS as variantes de `Expr` (sem `_ => {}`): uma
/// variante nova passa a não compilar até alguém decidir se ela esconde uma subconsulta (cada variante esquecida aqui já foi um
/// caminho para ler tabela sem SELECT: NEO2A e NEO3A, r16 e r17).
fn expr_refs<'a>(e: &'a Expr, r: &mut Refs<'a>) {
    match e {
        Expr::Identifier(n) => r.cols.push((String::new(), n.to_ascii_lowercase())),
        Expr::CompoundIdentifier(p) if p.len() >= 2 => {
            r.cols.push((p[p.len() - 2].to_ascii_lowercase(), p[p.len() - 1].to_ascii_lowercase()));
            udt_receiver_refs(&p[..p.len() - 1], r);
        }
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::IsNull { expr, .. } => expr_refs(expr, r),
        Expr::Cast { expr, .. } => expr_refs(expr, r),
        // o estilo do CONVERT também é avaliado: `CONVERT(t, x, (SELECT ..))` devolvia o valor na mensagem do erro 245
        Expr::Convert { expr, style, .. } => {
            expr_refs(expr, r);
            if let Some(s) = style {
                expr_refs(s, r);
            }
        }
        Expr::Binary { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_refs(left, r);
            expr_refs(right, r);
        }
        Expr::QuantifiedCompare { left, subquery, .. } => {
            expr_refs(left, r);
            r.subs.push(subquery);
        }
        Expr::InList { expr, list, .. } => {
            expr_refs(expr, r);
            list.iter().for_each(|x| expr_refs(x, r));
        }
        Expr::InSubquery { expr, subquery, .. } => {
            expr_refs(expr, r);
            r.subs.push(subquery);
        }
        Expr::Between { expr, low, high, .. } => {
            expr_refs(expr, r);
            expr_refs(low, r);
            expr_refs(high, r);
        }
        Expr::Like { expr, pattern, escape, .. } => {
            expr_refs(expr, r);
            expr_refs(pattern, r);
            if let Some(x) = escape {
                expr_refs(x, r);
            }
        }
        Expr::Exists { subquery, .. } => r.subs.push(subquery),
        Expr::Subquery(subquery) => r.subs.push(subquery),
        Expr::Case { operand, when_clauses, else_result } => {
            if let Some(o) = operand {
                expr_refs(o, r);
            }
            for (w, t) in when_clauses {
                expr_refs(w, r);
                expr_refs(t, r);
            }
            if let Some(x) = else_result {
                expr_refs(x, r);
            }
        }
        Expr::Function { name, args, over, within_group, .. } => {
            r.funcs.push(name);
            if name.parts.len() >= 2 && !name.parts[0].starts_with('\u{1}') {
                udt_receiver_refs(&name.parts[..name.parts.len() - 1], r);
            }
            if let (true, [FunctionArg::Expr(Expr::Literal(Literal::String(seq)))]) = (name.name().eq_ignore_ascii_case("NEXT_VALUE_FOR"), &args[..]) {
                r.seqs.push(seq);
            }
            for a in args {
                match a {
                    FunctionArg::Expr(x) => expr_refs(x, r),
                    // `CHECKSUM(*)` e `BINARY_CHECKSUM(*)` leem TODAS as colunas (o `COUNT(*)` não lê nenhuma): NEO4A r18
                    FunctionArg::Star => {
                        let f = name.name();
                        if f.eq_ignore_ascii_case("checksum") || f.eq_ignore_ascii_case("binary_checksum") {
                            r.star = true;
                        }
                    }
                }
            }
            if let Some(w) = over {
                w.partition_by.iter().for_each(|x| expr_refs(x, r));
                w.order_by.iter().for_each(|o| expr_refs(&o.expr, r));
                // limite do frame: `ROWS BETWEEN (SELECT ..) PRECEDING AND CURRENT ROW`
                if let Some(f) = &w.frame {
                    for b in std::iter::once(&f.start).chain(f.end.as_ref()) {
                        if let WindowFrameBound::Preceding(x) | WindowFrameBound::Following(x) = b {
                            expr_refs(x, r);
                        }
                    }
                }
            }
            // `STRING_AGG(..) WITHIN GROUP (ORDER BY ..)`
            within_group.iter().for_each(|o| expr_refs(&o.expr, r));
        }
        // sem coluna, subconsulta nem função dentro: listadas uma a uma de propósito
        Expr::CompoundIdentifier(_) | Expr::Literal(_) | Expr::Variable(_) | Expr::Star | Expr::QualifiedStar(_) | Expr::Default => {}
    }
}

pub(super) fn expr_columns(expr: &Expr) -> impl Iterator<Item = String> {
    let mut refs = Refs::default();
    expr_refs(expr, &mut refs);
    refs.cols.into_iter().map(|(_, name)| name)
}

pub(crate) fn check_ledger_constraint_expr(table: &TableMeta, expr: &Expr, default: bool) -> CasResult<()> {
    let mut refs = Refs::default();
    expr_refs(expr, &mut refs);
    if refs.star || default && !refs.cols.is_empty() {
        return Err(sql_err(128, "A expressão da restrição Ledger não pode referenciar essas colunas."));
    }
    for (qualifier, name) in refs.cols {
        if !qualifier.is_empty() {
            return Err(sql_err(37532, "Uma restrição CHECK de tabela Ledger não aceita identificadores de coluna com várias partes."));
        }
        if !table.columns.iter().any(|col| col.name.eq_ignore_ascii_case(&name)) || table.ledger_column_dropped(&name) {
            return Err(sql_err(207, format!("Coluna inválida: '{name}'.")));
        }
        if table.ledger_generated(&name).is_some() {
            return Err(sql_err(37512, format!("A restrição não pode referenciar a coluna gerada '{name}'.")));
        }
    }
    Ok(())
}

fn udt_receiver_refs(parts: &[String], refs: &mut Refs<'_>) {
    for (index, column) in parts.iter().enumerate() {
        if !column.starts_with('@') {
            let table = index.checked_sub(1).map_or_else(String::new, |index| parts[index].to_ascii_lowercase());
            refs.udt_cols.push((table, column.to_ascii_lowercase()));
        }
    }
}

fn flatten_from<'a>(
    twj: &'a TableWithJoins,
    out: &mut Vec<(&'a ObjectName, Option<String>)>,
    on: &mut Vec<&'a Expr>,
    subs: &mut Vec<&'a Query>,
    tvfs: &mut Vec<&'a ObjectName>,
) {
    fn factor<'a>(
        f: &'a TableFactor,
        out: &mut Vec<(&'a ObjectName, Option<String>)>,
        on: &mut Vec<&'a Expr>,
        subs: &mut Vec<&'a Query>,
        tvfs: &mut Vec<&'a ObjectName>,
    ) {
        match f {
            TableFactor::Table { name, alias, .. } => out.push((name, alias.as_ref().map(|a| a.name.to_ascii_lowercase()))),
            TableFactor::Derived { subquery, .. } => subs.push(subquery),
            TableFactor::NestedJoin(n) => flatten_from(n, out, on, subs, tvfs),
            // `STRING_SPLIT((SELECT ..), ',')`, `OPENJSON((SELECT ..))`: os argumentos são conferidos como o ON (NEO2A r16); a
            // função de tabela do usuário exige SELECT nela (NEO3A r17)
            TableFactor::TableFunction { name, args, .. } => {
                tvfs.push(name);
                on.extend(args.iter());
            }
        }
    }
    factor(&twj.relation, out, on, subs, tvfs);
    for j in &twj.joins {
        factor(&j.relation, out, on, subs, tvfs);
        if let Some(e) = &j.on {
            on.push(e);
        }
    }
}

/// Confere o corpo de uma CTE e só então registra o nome dela em `ctes`, como a execução faz (`eval_ctes` insere a CTE depois de
/// calcular o corpo). Numa CTE comum o nome de dentro do corpo é a TABELA (`WITH seg AS (SELECT * FROM seg)` lê a tabela `seg`):
/// registrar o nome antes pulava o SELECT e deixava ler a tabela sem permissão, em SELECT, INSERT ... SELECT e UPDATE. Numa CTE
/// recursiva (a regra da execução, `detect_recursive_cte`) a âncora também lê as tabelas de verdade e só o ramo recursivo vê a CTE.
fn check_cte_body(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    cte: &Cte,
    ctes: &mut Vec<String>,
    outer: &[OuterTable],
) -> CasResult<()> {
    let nome = cte.name.to_ascii_lowercase();
    match crate::query::detect_recursive_cte(cte) {
        Some((_, ancora, recursivo)) => {
            check_set_expr(engine, session, c, ancora, ctes, &[], outer)?;
            ctes.push(nome);
            check_set_expr(engine, session, c, recursivo, ctes, &[], outer)
        }
        None => {
            check_query(engine, session, c, &cte.query, ctes, outer)?;
            ctes.push(nome);
            Ok(())
        }
    }
}

/// Verifica SELECT em todas as tabelas/views de uma consulta (nao entra em definicoes de views: cadeia de propriedade).
fn check_query(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    q: &Query,
    ctes: &mut Vec<String>,
    outer: &[OuterTable],
) -> CasResult<()> {
    let base = ctes.len();
    for cte in &q.ctes {
        check_cte_body(engine, session, c, cte, ctes, outer)?;
    }
    check_set_expr(engine, session, c, &q.body, ctes, &q.order_by, outer)?;
    // `OFFSET (SELECT ..) ROWS FETCH NEXT (SELECT ..) ROWS ONLY`: a contagem de linhas puladas lia a tabela sem SELECT (NEO3A r17)
    if let Some(of) = &q.offset_fetch {
        check_exprs(engine, session, c, std::iter::once(&of.offset).chain(of.fetch.as_ref()), ctes, outer)?;
    }
    ctes.truncate(base);
    Ok(())
}

/// Subconsultas e funções de usuário das expressões `exprs`, dentro do escopo `ctes`/`outer`.
fn check_exprs<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    exprs: impl IntoIterator<Item = &'a Expr>,
    ctes: &mut Vec<String>,
    outer: &[OuterTable],
) -> CasResult<()> {
    let mut refs = Refs::default();
    exprs.into_iter().for_each(|e| expr_refs(e, &mut refs));
    check_user_funcs(engine, session, c, &refs)?;
    for q in refs.subs {
        check_query(engine, session, c, q, ctes, outer)?;
    }
    Ok(())
}

/// Função de usuário chamada NO TEXTO do statement: a escalar exige EXECUTE e a de tabela exige SELECT (como no SQL Server). A
/// chamada dentro de DEFAULT, CHECK, coluna computada, view ou procedure não passa por aqui (cadeia de propriedade), e as funções
/// embutidas não estão no catálogo. Antes um login sem permissão (inclusive com DENY) lia a tabela pelo corpo da função (NEO3A r17).
fn check_user_funcs(engine: &Engine, session: &SessionState, c: &Caller, refs: &Refs) -> CasResult<()> {
    if refs.funcs.is_empty() && refs.tvfs.is_empty() {
        return Ok(());
    }
    let achadas: Vec<((String, String, String), Permission)> = {
        let cat = engine.catalog.lock().unwrap();
        let busca = |n: &ObjectName| {
            cat.get_function_in_db(n.database().unwrap_or(&session.current_db), n.schema().unwrap_or("dbo"), n.name())
                .map(|f| (f.database.clone(), f.schema.clone(), f.name.clone()))
        };
        let sequencia = |raw: &str| {
            let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, raw);
            cat.get_sequence_in_db(&db, &schema, &name).is_some().then_some((db, schema, name))
        };
        refs.funcs
            .iter()
            .filter_map(|n| {
                let db = n.database().unwrap_or(&session.current_db);
                let schema = n.schema().unwrap_or("dbo");
                busca(n).or_else(|| cat.get_clr_aggregate(db, schema, n.name()).map(|a| (db.into(), a.schema.clone(), a.name.clone())))
                    .map(|f| (f, Permission::Execute))
            })
            .chain(refs.tvfs.iter().filter_map(|n| busca(n).map(|f| (f, Permission::Select))))
            .chain(refs.seqs.iter().filter_map(|n| sequencia(n).map(|s| (s, Permission::Update))))
            .collect()
    };
    for ((db, schema, name), perm) in achadas {
        authorize(engine, session, c, (&db, &schema, &name), perm, &[])?;
    }
    Ok(())
}

fn check_set_expr<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    se: &'a SetExpr,
    ctes: &mut Vec<String>,
    order_by: &'a [cassql_sql_parser::OrderByExpr],
    outer: &[OuterTable],
) -> CasResult<()> {
    match se {
        SetExpr::Query(q) => check_query(engine, session, c, q, ctes, outer),
        SetExpr::SetOperation { left, right, .. } => {
            // o ORDER BY da união ordena as colunas do RESULTADO: um nome solto é coluna da saída (já conferida na projeção), não
            // coluna da tabela de cada ramo. Antes `SELECT id AS seg .. UNION SELECT id .. ORDER BY seg` dava 230 falso no 2º ramo,
            // onde `seg` não é apelido (NEO5A/NEO5B r19). O resto do ORDER BY (subconsulta, expressão) segue conferido.
            let resto: Vec<cassql_sql_parser::OrderByExpr> =
                order_by.iter().filter(|o| !matches!(o.expr, Expr::Identifier(_))).cloned().collect();
            check_set_expr(engine, session, c, left, ctes, &resto, outer)?;
            check_set_expr(engine, session, c, right, ctes, &resto, outer)
        }
        SetExpr::Values(rows) => check_exprs(engine, session, c, rows.iter().flatten(), ctes, outer),
        SetExpr::Select(sel) => {
            let mut refs = Refs::default();
            for item in &sel.projection {
                match item {
                    SelectItem::Wildcard => refs.star = true,
                    SelectItem::QualifiedWildcard(p) => {
                        refs.qstars.push(p.last().cloned().unwrap_or_default().to_ascii_lowercase())
                    }
                    SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => expr_refs(expr, &mut refs),
                }
            }
            if let Some(t) = &sel.top {
                expr_refs(&t.count, &mut refs);
            }
            if let Some(w) = &sel.where_clause {
                expr_refs(w, &mut refs);
            }
            if let Some(h) = &sel.having {
                expr_refs(h, &mut refs);
            }
            for g in &sel.group_by {
                match g {
                    GroupByExpr::Expr(e) => expr_refs(e, &mut refs),
                    GroupByExpr::Rollup(v) | GroupByExpr::Cube(v) => v.iter().for_each(|e| expr_refs(e, &mut refs)),
                    GroupByExpr::GroupingSets(vv) => vv.iter().flatten().for_each(|e| expr_refs(e, &mut refs)),
                }
            }
            // `ORDER BY seg` onde `seg` é APELIDO da projeção ordena pelo apelido e não lê a coluna `seg` da tabela: coletar o nome
            // como coluna dava 230 falso (`SELECT id AS seg FROM t ORDER BY seg`; NEO4B r18)
            let apelidos: Vec<String> = sel
                .projection
                .iter()
                .filter_map(|i| match i {
                    SelectItem::Expr { alias: Some(a), .. } => Some(a.to_ascii_lowercase()),
                    _ => None,
                })
                .collect();
            order_by
                .iter()
                .filter(|o| !matches!(&o.expr, Expr::Identifier(n) if apelidos.contains(&n.to_ascii_lowercase())))
                .for_each(|o| expr_refs(&o.expr, &mut refs));
            let mut tables = Vec::new();
            let mut on = Vec::new();
            let antes = refs.subs.len();
            for twj in &sel.from {
                flatten_from(twj, &mut tables, &mut on, &mut refs.subs, &mut refs.tvfs);
            }
            // tabelas derivadas do FROM entram em `refs.subs` depois das subconsultas das expressões
            let derivadas = refs.subs.len() - antes;
            on.iter().for_each(|e| expr_refs(e, &mut refs));
            check_user_funcs(engine, session, c, &refs)?;
            let mut scope: Vec<OuterTable> = Vec::new();
            for (name, alias) in &tables {
                if name.parts.len() == 1 && ctes.contains(&name.name().to_ascii_lowercase()) {
                    continue;
                }
                let Some(r) = resolve_table_or_view(engine, session, name) else {
                    continue;
                };
                let tname = r.name.to_ascii_lowercase();
                let qual_ok = |q: &str| q == tname || alias.as_deref() == Some(q);
                let mut cols: BTreeSet<String> = BTreeSet::new();
                if refs.star || refs.qstars.iter().any(|q| qual_ok(q)) {
                    cols.extend(r.cols.iter().cloned());
                }
                for (q, col) in &refs.cols {
                    let applies = if q.is_empty() {
                        r.cols.contains(col) && (tables.len() == 1 || r.cols.contains(col))
                    } else {
                        qual_ok(q) && r.cols.contains(col)
                    };
                    if applies {
                        cols.insert(col.clone());
                    }
                }
                cols.extend(refs.udt_cols.iter().filter(|(q, col)| (q.is_empty() || qual_ok(q)) && r.udt_cols.contains(col))
                    .map(|(_, col)| col.clone()));
                let cols: Vec<String> = if cols.is_empty() {
                    if r.cols.is_empty() { Vec::new() } else { vec![String::new()] }
                } else {
                    cols.into_iter().collect()
                };
                c_authorize(engine, session, c, &r, Permission::Select, &cols)?;
                scope.push(OuterTable { r, alias: alias.clone(), read: None });
            }
            // Coluna que nenhuma tabela DESTE select tem vem do escopo de fora (subconsulta correlata): `SELECT nome,
            // (SELECT t.seg) FROM dbo.seg t` lia `seg` sem SELECT na coluna, porque a subconsulta sem FROM não tem tabela a
            // conferir e a referência `t.seg` sumia (NEO3A r17). Confere na tabela de fora, a mais próxima primeiro.
            for (q, col) in &refs.cols {
                if scope.iter().any(|t| (q.is_empty() || t.qual_ok(q)) && t.r.cols.contains(col)) {
                    continue;
                }
                // sem prefixo e com FROM aqui, o nome pode ser de uma fonte que não resolvemos (CTE, tabela derivada, função de
                // tabela, #temp): não adivinha. Com todas as fontes resolvidas, o nome só pode vir de fora.
                let opaco = derivadas > 0 || !refs.tvfs.is_empty() || scope.len() != tables.len();
                if q.is_empty() && !sel.from.is_empty() && opaco {
                    continue;
                }
                if let Some(t) = outer.iter().rev().find(|t| (q.is_empty() || t.qual_ok(q)) && t.r.cols.contains(col)) {
                    match &t.read {
                        Some(read) => drop(read.borrow_mut().insert(col.clone())),
                        None => c_authorize(engine, session, c, &t.r, Permission::Select, std::slice::from_ref(col))?,
                    }
                }
            }
            for (q, col) in &refs.udt_cols {
                if scope.iter().any(|t| (q.is_empty() || t.qual_ok(q)) && t.r.udt_cols.contains(col)) { continue; }
                if let Some(t) = outer.iter().rev().find(|t| (q.is_empty() || t.qual_ok(q)) && t.r.udt_cols.contains(col)) {
                    match &t.read {
                        Some(read) => drop(read.borrow_mut().insert(col.clone())),
                        None => c_authorize(engine, session, c, &t.r, Permission::Select, std::slice::from_ref(col))?,
                    }
                }
            }
            let mut dentro = outer.to_vec();
            dentro.extend(scope);
            for q in refs.subs {
                check_query(engine, session, c, q, ctes, &dentro)?;
            }
            Ok(())
        }
    }
}

/// `OUTPUT`: SELECT nas colunas devolvidas (`inserted.c`, `deleted.c`, `*`) e nas subconsultas, e INSERT na tabela do `INTO`
/// (Learn, "OUTPUT clause", Permissions). Antes `DELETE t OUTPUT deleted.c` devolvia a coluna sem SELECT e
/// `OUTPUT .. INTO t2` gravava sem INSERT (NEO3A r17).
fn check_output(engine: &Engine, session: &SessionState, c: &Caller, target: &ObjectName, out: &Option<OutputClause>) -> CasResult<()> {
    let Some(o) = out else { return Ok(()) };
    let mut refs = Refs::default();
    for it in &o.items {
        match it {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => refs.star = true,
            SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => expr_refs(expr, &mut refs),
        }
    }
    if let Some((r, _)) = resolve_dml(engine, session, target) {
        // só as colunas da tabela alvo (`inserted.c`, `deleted.c`); as das outras tabelas do FROM são de `check_from`
        let cols: BTreeSet<String> = refs
            .cols
            .iter()
            .filter(|(q, col)| (q.is_empty() || q == "inserted" || q == "deleted") && r.cols.contains(col))
            .chain(refs.udt_cols.iter().filter(|(q, col)| (q.is_empty() || q == "inserted" || q == "deleted") && r.udt_cols.contains(col)))
            .map(|(_, col)| col.clone())
            .collect();
        if refs.star {
            c_authorize(engine, session, c, &r, Permission::Select, &[])?;
        } else if !cols.is_empty() {
            c_authorize(engine, session, c, &r, Permission::Select, &cols.into_iter().collect::<Vec<_>>())?;
        }
    }
    check_user_funcs(engine, session, c, &refs)?;
    for q in refs.subs {
        check_query(engine, session, c, q, &mut Vec::new(), &[])?;
    }
    if let Some(t) = &o.into_table {
        check_obj(engine, session, c, t, Permission::Insert, &[], None)?;
    }
    Ok(())
}

fn c_authorize(engine: &Engine, session: &SessionState, c: &Caller, r: &Resolved, perm: Permission, cols: &[String]) -> CasResult<()> {
    authorize(engine, session, c, (&r.db, &r.schema, &r.name), perm, cols)
}

// ============================================================================
// Autorizacao por statement
// ============================================================================

fn db_owner_or_sysadmin(engine: &Engine, c: &Caller, db: &str) -> bool {
    engine.auth.is_sysadmin_caller(c)
        || (c.as_user.is_none() && engine.auth.database_owner(db).eq_ignore_ascii_case(&c.login))
}

/// Quem precisa ser conferido; `None` = passa direto: autenticação desligada, ou sysadmin sem EXECUTE AS USER. Dentro de módulo
/// também se confere: a cadeia de propriedade é decidida por objeto, em `authorize`.
pub(crate) fn caller_to_check(engine: &Engine, session: &SessionState) -> Option<Caller> {
    let c = caller(engine, session);
    (!unchecked(engine, session, &c)).then_some(c)
}

/// Alguma permissão que alcança o comando em execução mudou desde que ele conferiu as dele? Nunca para quem não é conferido.
pub(crate) fn permissions_changed(engine: &Engine, session: &SessionState, table_db: &str) -> bool {
    caller_to_check(engine, session).is_some() && engine.auth.permissions_changed(&session.permissions_seen,
        [session.current_db.as_str(), table_db].into_iter().chain(session.permission_databases.lock().unwrap().iter().map(String::as_str)))
}

/// O DDL esperou uma trava: algo mudou nas permissões desde que ele as conferiu? Sem mudança, não há o que conferir de novo.
pub(crate) fn permissions_outdated(engine: &Engine, session: &SessionState) -> bool {
    // No Raft nada espera, e a recusa não pode depender do nó.
    !cassql_core::det::is_active() && !std::sync::Arc::ptr_eq(&session.permissions_seen, &engine.auth.permission_versions())
}

/// Executa `run` no banco do módulo, com a cadeia de propriedade dele, ou sem cadeia (`None`: SQL dinâmico e `#p`). O banco
/// corrente volta no fim, também depois de um `USE`.
fn scoped<T>(engine: &Engine, session: &mut SessionState, module_db: Option<&str>, run: impl FnOnce(&mut SessionState) -> CasResult<T>) -> CasResult<T> {
    let db = session.current_db.clone();
    if let Some(module_db) = module_db {
        session.current_db = module_db.to_string();
    }
    let chain = std::mem::replace(&mut session.chain_db, module_db.map(str::to_string));
    let names_db = session.names_db.take();
    let seen = session.permissions_seen.clone();
    let databases = session.permission_databases.clone();
    let result = run(session);
    session.permissions_seen = seen;
    if !std::sync::Arc::ptr_eq(&session.permission_databases, &databases) {
        let current = session.permission_databases.lock().unwrap();
        databases.lock().unwrap().extend(current.iter().cloned());
        drop(current);
        session.permission_databases = databases;
    }
    session.names_db = names_db;
    session.chain_db = chain;
    restore_db(engine, session, db);
    result
}

/// Banco da tabela, quando não é o da sessão. `#temp` e variável de tabela usam o da sessão.
pub(crate) fn foreign_table_db<'a>(session: &SessionState, meta: &'a cassql_catalog::TableMeta) -> Option<&'a str> {
    (!meta.database.eq_ignore_ascii_case(&session.current_db) && !is_special(&meta.name)).then_some(meta.database.as_str())
}

/// CHECK, coluna calculada e ALTER TABLE ADD: a expressão roda no banco da tabela, com a cadeia de propriedade dele.
pub(crate) fn in_table_db<T>(session: &mut SessionState, meta: &cassql_catalog::TableMeta, run: impl FnOnce(&mut SessionState) -> T) -> T {
    let Some(db) = foreign_table_db(session, meta).map(str::to_string) else { return run(session) };
    let chain = session.chain_db.replace(db.clone());
    let current = std::mem::replace(&mut session.current_db, db);
    let result = run(session);
    session.current_db = current;
    session.chain_db = chain;
    result
}

/// O banco em que a sessão estava pode ter sido renomeado ou apagado lá dentro: aí fica o atual.
fn restore_db(engine: &Engine, session: &mut SessionState, db: String) {
    if session.current_db == db || !engine.catalog.lock().unwrap().database_exists(&db) {
        return;
    }
    engine.diag.update_session_database(session.session_id as i32, &db);
    session.current_db = db;
    if let Some(partial) = &mut session.partial_out {
        partial.db_changed_to = None;
    }
}

fn with_context<T>(
    engine: &Engine,
    session: &mut SessionState,
    run_as: Option<(&str, &str)>,
    run: impl FnOnce(&mut SessionState) -> CasResult<T>,
) -> CasResult<T> {
    let c = run_as.map(|_| caller(engine, session));
    let run_as = c.as_ref().zip(run_as).map(|(c, (db, user))| (c, db, user));
    let (mark, login) = engine.auth.begin_module(session.session_id, run_as)?;
    if let Some(login) = login {
        session.login_name = login;
    }
    let result = run(session);
    if let Some(login) = engine.auth.end_module(session.session_id, mark) {
        session.login_name = login;
        refresh_user_name(engine, session);
    }
    result
}

/// Corpo de procedure, função, gatilho ou view: roda no banco do módulo e, com `WITH EXECUTE AS`, como o usuário indicado.
pub(crate) fn in_module<T>(
    engine: &Engine,
    session: &mut SessionState,
    db: &str,
    definition: &str,
    run: impl FnOnce(&mut SessionState) -> CasResult<T>,
) -> CasResult<T> {
    let user = module_user(definition);
    if session.broker_identity.is_some() && user.is_some() {
        return Err(sql_err(15151, "Um módulo de ativação não pode trocar de identidade."));
    }
    with_context(engine, session, user.as_deref().map(|user| (db, user)), |s| scoped(engine, s, Some(db), run))
}

pub(crate) fn in_broker_activation<T>(engine: &Engine, session: &mut SessionState, identity: crate::broker::ActivationIdentity,
    run: impl FnOnce(&mut SessionState) -> CasResult<T>) -> CasResult<T> {
    let db = identity.database.clone();
    let user = identity.user.clone();
    with_context(engine, session, Some((&db, &user)), |session| {
        session.login_name.clear();
        session.user_name.clone_from(&user);
        session.broker_identity = Some(identity);
        let result = scoped(engine, session, Some(&db), run);
        session.broker_identity = None;
        result
    })
}

/// SQL dinâmico e `#p`: sem cadeia de propriedade. `own_context`: o EXECUTE AS e o REVERT de dentro acabam com ele, como no
/// `EXEC ('..')`; o `sp_executesql` usa o contexto de quem chama.
pub(crate) fn in_dynamic<T>(
    engine: &Engine,
    session: &mut SessionState,
    own_context: bool,
    run: impl FnOnce(&mut SessionState) -> CasResult<T>,
) -> CasResult<T> {
    if own_context {
        with_context(engine, session, None, |s| scoped(engine, s, None, run))
    } else {
        scoped(engine, session, None, run)
    }
}

/// `EXEC banco.dbo.sp_x`: a procedure de sistema roda no banco citado, que exige acesso.
pub(crate) fn in_database<T>(engine: &Engine, session: &mut SessionState, db: &str, run: impl FnOnce(&mut SessionState) -> CasResult<T>) -> CasResult<T> {
    check_foreign_db(engine, session, db)?;
    let saved = std::mem::replace(&mut session.current_db, db.to_string());
    let result = run(session);
    restore_db(engine, session, saved);
    result
}

/// Usuário do `WITH EXECUTE AS` no cabeçalho do módulo; OWNER é o dbo, dono de tudo aqui.
/// ponytail: SELF roda como quem chama, porque o catálogo não guarda quem criou o módulo; nunca dá acesso a mais.
fn module_user(definition: &str) -> Option<String> {
    module_execution_context(definition).map(|user| user.unwrap_or_else(|| "dbo".into()))
}

/// `Some(None)` representa OWNER, cujo principal de catálogo é -2.
pub(super) fn module_execution_context(definition: &str) -> Option<Option<String>> {
    use cassql_sql_lexer::Token;
    if !definition.to_ascii_lowercase().contains("exec") {
        return None;
    }
    let toks = cassql_sql_lexer::tokenize(definition).ok()?;
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate() {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::As if depth <= 0 => {
                if !matches!(i.checked_sub(1).map(|p| &toks[p]), Some(Token::Exec | Token::Execute)) {
                    return None; // o AS que abre o corpo
                }
                return match toks.get(i + 1)? {
                    Token::StringLit(user) | Token::NStringLit(user) => Some(Some(user.clone())),
                    Token::Ident(w) if w.eq_ignore_ascii_case("owner") => Some(None),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    None
}

/// Criar módulo que executa como outro usuário exige poder personificá-lo: senão o db_ddladmin viraria dbo.
pub(crate) fn check_module_user(engine: &Engine, session: &SessionState, db: &str, definition: &str) -> CasResult<()> {
    match module_user(definition) {
        Some(user) if !session.auth_disabled && !engine.auth.can_impersonate(&caller(engine, session), db, &user) => {
            Err(sql_err(15151, cannot_find("user", &user, "execute as")))
        }
        _ => Ok(()),
    }
}

/// Banco citado num nome de três partes, fora do atual: exige acesso (916), como ler as views de sistema dele.
pub(crate) fn check_foreign_db(engine: &Engine, session: &SessionState, db: &str) -> CasResult<()> {
    if db.eq_ignore_ascii_case(&session.current_db) || !engine.catalog.lock().unwrap().database_exists(db) {
        return Ok(());
    }
    caller_to_check(engine, session).map_or(Ok(()), |c| engine.auth.check_db_access(&c, db))
}

/// Função ou sequência de outro banco avaliada fora do texto do comando (DEFAULT, CHECK, coluna computada): conta quem chama.
pub(crate) fn check_foreign_object(engine: &Engine, session: &SessionState, obj: (&str, &str, &str), perm: Permission) -> CasResult<()> {
    if obj.0.eq_ignore_ascii_case(&session.current_db) {
        return Ok(());
    }
    caller_to_check(engine, session).map_or(Ok(()), |c| authorize(engine, session, &c, obj, perm, &[]))
}

pub(super) fn authorize_clr_call(engine: &Engine, session: &SessionState, object: (&str, &str, &str), permission: Permission) -> CasResult<()> {
    caller_to_check(engine, session).map_or(Ok(()), |caller| authorize(engine, session, &caller, object, permission, &[]))
}

/// ALTER na tabela, para o que não é um comando de DDL (`SET IDENTITY_INSERT`).
pub(crate) fn check_alter_table(engine: &Engine, session: &SessionState, table: &ObjectName) -> CasResult<()> {
    caller_to_check(engine, session).map_or(Ok(()), |c| {
        check_obj(engine, session, &c, table, Permission::Alter, &[], Some((1088, obj_not_found("{}"))))
    })
}

/// SELECT nas tabelas da consulta de um cursor, conferido no `OPEN`: o caminho procedural abria o cursor sem conferir, e um
/// usuário sem SELECT lia a tabela por `DECLARE c CURSOR FOR SELECT ...; OPEN c; FETCH` (R15-C2).
pub(crate) fn check_select_query(engine: &Engine, session: &SessionState, q: &Query) -> CasResult<()> {
    match caller_to_check(engine, session) {
        Some(c) => check_query(engine, session, &c, q, &mut Vec::new(), &[]),
        None => Ok(()),
    }
}

/// SELECT nas subconsultas de uma expressão avaliada fora de um SELECT (`DECLARE @v = (SELECT ...)`, `SET`, `IF EXISTS`,
/// `WHILE EXISTS`, `RETURN`, `PRINT`): o SELECT direto dava 229, mas essas expressões eram avaliadas sem conferir (R15-C2).
pub(crate) fn check_expr_subqueries(engine: &Engine, session: &SessionState, e: &Expr) -> CasResult<()> {
    // sem subconsulta nem função (o caso comum, `SET @i = @i + 1` num laço) não consulta o auth
    let mut refs = Refs::default();
    expr_refs(e, &mut refs);
    if refs.subs.is_empty() && refs.funcs.is_empty() {
        return Ok(());
    }
    let Some(c) = caller_to_check(engine, session) else {
        return Ok(());
    };
    check_user_funcs(engine, session, &c, &refs)?;
    for q in refs.subs {
        check_query(engine, session, &c, q, &mut Vec::new(), &[])?;
    }
    Ok(())
}

/// A expressão cita tabela, função de usuário ou sequência, que se resolvem pelo banco em que ela roda?
pub(crate) fn names_objects(engine: &Engine, session: &SessionState, e: &Expr) -> bool {
    let mut refs = Refs::default();
    expr_refs(e, &mut refs);
    let cat = engine.catalog.lock().unwrap();
    !refs.subs.is_empty() || !refs.seqs.is_empty()
        || refs.funcs.iter().any(|f| f.parts.len() > 1 || cat.get_function_in_db(&session.current_db, "dbo", f.name()).is_some())
}

/// SELECT nas subconsultas (e EXECUTE nas funções de usuário) de expressões soltas do statement (`VALUES`, `TOP`, `SET`/`WHERE`
/// de UPDATE/DELETE, MERGE, KILL): sem isto um usuário sem SELECT lia a tabela por `INSERT @t VALUES ((SELECT ..))` (NEO2A r16).
/// `ctes` são as CTEs do statement: uma CTE com o nome de uma tabela sem SELECT é a CTE, não a tabela (229 falso no NEO3B r17).
fn check_subs<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    exprs: impl IntoIterator<Item = &'a Expr>,
    ctes: &[String],
) -> CasResult<()> {
    check_exprs(engine, session, c, exprs, &mut ctes.to_vec(), &[])
}

/// Como `check_subs`, com a tabela alvo do UPDATE/DELETE como escopo de fora das subconsultas: a coluna dela que a subconsulta lê
/// (`UPDATE t SET x = (SELECT 1 WHERE t.seg = 's')`) exige SELECT na coluna (NEO4A r18).
fn check_subs_outer<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    exprs: impl IntoIterator<Item = &'a Expr>,
    ctes: &[String],
    outer: &[OuterTable],
) -> CasResult<()> {
    check_exprs(engine, session, c, exprs, &mut ctes.to_vec(), outer)
}

/// A tabela alvo de um UPDATE/DELETE como escopo de fora das subconsultas (vazio se for `#temp`, variável de tabela ou CTE).
fn dml_outer(engine: &Engine, session: &SessionState, target: &ObjectName, alias: &str) -> Vec<OuterTable> {
    resolve_dml(engine, session, target)
        .map(|(r, _)| vec![OuterTable { r, alias: Some(alias.to_string()), read: None }])
        .unwrap_or_default()
}

/// SELECT nas colunas da tabela alvo que o `SET` e o `WHERE` de um UPDATE/DELETE leem (Learn, UPDATE e DELETE, Permissions: SELECT
/// também é exigido "if expression in the SET clause uses a column in the table"). Sem coluna lida, só o WHERE ou o FROM pedem
/// SELECT em alguma coluna, como antes. Antes `UPDATE t SET id = CASE WHEN seg LIKE 'S%' THEN 1/0 ELSE 1 END` lia `seg` sem SELECT,
/// e o erro 8134 servia de oráculo (NEO4A r18).
fn check_dml_reads<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    target: &ObjectName,
    alias: &str,
    exprs: impl IntoIterator<Item = &'a Expr>,
    exige_alguma: bool,
) -> CasResult<()> {
    let mut refs = Refs::default();
    exprs.into_iter().for_each(|e| expr_refs(e, &mut refs));
    let alvo = resolve_dml(engine, session, target);
    // pela view, como no SQL Server, `WHERE 1 = 1` não lê coluna e não exige SELECT; citada no FROM, `check_from` já o exige
    let exige_alguma = exige_alguma && !alvo.as_ref().is_some_and(|(r, view)| *view && !r.cols.is_empty());
    let lidas: Vec<String> = match alvo {
        Some((r, _)) => {
            let nome = r.name.to_ascii_lowercase();
            let cols: BTreeSet<String> = refs
                .cols
                .iter()
                .filter(|(q, col)| (q.is_empty() || q == alias || q.as_str() == nome) && r.cols.contains(col))
                .chain(refs.udt_cols.iter().filter(|(q, col)| (q.is_empty() || q == alias || q.as_str() == nome) && r.udt_cols.contains(col)))
                .map(|(_, col)| col.clone())
                .collect();
            cols.into_iter().collect()
        }
        None => Vec::new(),
    };
    if !lidas.is_empty() {
        return check_obj(engine, session, c, target, Permission::Select, &lidas, None);
    }
    if exige_alguma {
        return check_obj(engine, session, c, target, Permission::Select, &[String::new()], None);
    }
    Ok(())
}

/// Colunas da view `target` que o comando lê (SET, WHERE, TOP, OUTPUT e subconsultas), com os nomes dela. Vazio também para quem
/// não é conferido.
pub(crate) fn view_columns_read(
    engine: &Engine,
    session: &SessionState,
    stmt: &Statement,
    target: &ObjectName,
    alias: &str,
) -> CasResult<Vec<String>> {
    let (Some(c), Some((r, _))) = (caller_to_check(engine, session), resolve_dml(engine, session, target)) else { return Ok(Vec::new()) };
    let (Statement::Insert { ctes, output, .. } | Statement::Update { ctes, output, .. } | Statement::Delete { ctes, output, .. }) = stmt else {
        return Ok(Vec::new());
    };
    let mut exprs: Vec<&Expr> = Vec::new();
    let mut cols: BTreeSet<String> = BTreeSet::new();
    if let Statement::Update { assignments, .. } = stmt {
        exprs.extend(assignments.iter().map(|a| &a.value));
        cols.extend(assignments.iter().filter(|a| a.op != AssignOp::Eq).map(|a| a.target.name().to_ascii_lowercase()));
    }
    if let Statement::Update { top, where_clause, .. } | Statement::Delete { top, where_clause, .. } = stmt {
        exprs.extend(where_clause);
        exprs.extend(top.iter().map(|t| &*t.count));
    }
    for item in output.iter().flat_map(|o| &o.items) {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => cols.extend(r.cols.iter().cloned()),
            SelectItem::Expr { expr, .. } | SelectItem::VarAssign { expr, .. } => exprs.push(expr),
        }
    }
    let mut refs = Refs::default();
    exprs.iter().for_each(|e| expr_refs(e, &mut refs));
    let read = Rc::new(RefCell::new(cols));
    let outer: Vec<OuterTable> = [alias, "inserted", "deleted"].iter()
        .map(|a| OuterTable { r: r.clone(), alias: Some(a.to_ascii_lowercase()), read: Some(read.clone()) }).collect();
    read.borrow_mut().extend(refs.cols.iter().filter(|(q, _)| q.is_empty() || outer.iter().any(|t| t.qual_ok(q))).map(|(_, col)| col.clone()));
    let mut names: Vec<String> = ctes.iter().map(|c| c.name.to_ascii_lowercase()).collect();
    for q in refs.subs {
        check_query(engine, session, &c, q, &mut names, &outer)?;
    }
    let read = read.borrow();
    Ok(read.iter().filter(|col| r.cols.contains(col)).cloned().collect())
}

/// Expressões de DEFAULT, CHECK e coluna computada de uma definição de tabela `#temp` ou `@t`. Chamam função de usuário com a
/// permissão de quem criou a tabela: `CREATE TABLE #q (b AS dbo.f())` lia a tabela do corpo da função sem EXECUTE (NEO4A r18).
/// Os `match` listam todas as variantes (sem `_ => {}`): uma variante nova que carregue expressão tem de ser decidida aqui.
fn table_def_exprs<'a>(columns: &'a [ColumnDef], constraints: &'a [TableConstraint], out: &mut Vec<&'a Expr>) {
    fn coluna<'a>(k: &'a ColumnConstraint, out: &mut Vec<&'a Expr>) {
        match k {
            ColumnConstraint::Default(e) | ColumnConstraint::Check(e) => out.push(e),
            ColumnConstraint::Named { constraint, .. } => coluna(constraint, out),
            ColumnConstraint::NotNull
            | ColumnConstraint::Null
            | ColumnConstraint::PrimaryKey { .. }
            | ColumnConstraint::Unique { .. }
            | ColumnConstraint::Identity { .. }
            | ColumnConstraint::ForeignKey { .. }
            | ColumnConstraint::Collate(_) => {}
        }
    }
    for col in columns {
        if let Some(cc) = &col.computed {
            out.push(&cc.expr);
        }
        col.constraints.iter().for_each(|k| coluna(k, out));
    }
    for t in constraints {
        match t {
            TableConstraint::Check { expr, .. } | TableConstraint::Default { expr, .. } => out.push(expr),
            TableConstraint::PrimaryKey { .. } | TableConstraint::Unique { .. } | TableConstraint::ForeignKey { .. } => {}
        }
    }
}

/// `sp_addextendedproperty`/`update`/`drop`: db_owner e db_ddladmin em qualquer objeto (ddladmin não no banco, em usuário nem em
/// papel); os demais só em objeto com ALTER ou CONTROL (Learn, sp_addextendedproperty, Permissions). Sem cadeia de propriedade: a
/// conferência é do procedimento de sistema, com a permissão de quem chama. Erro 15247 como o resto do DDL de segurança.
pub(crate) fn check_extended_property(
    engine: &Engine,
    session: &SessionState,
    level0: (Option<&str>, Option<&str>),
    level1: (Option<&str>, Option<&str>),
) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    let db = session.current_db.as_str();
    if db_owner_or_sysadmin(engine, &c, db) || engine.auth.is_dbo(&c, db) {
        return Ok(());
    }
    let ddladmin = engine.auth.db_roles_of(&c, db).iter().any(|r| r.eq_ignore_ascii_case("db_ddladmin"));
    let permitido = match (level0, level1) {
        ((Some(t0), Some(schema)), (Some(_), Some(obj))) if t0.eq_ignore_ascii_case("SCHEMA") => {
            ddladmin || engine.auth.can(&c, db, Some(schema), Some(obj), Permission::Alter, &[]) == Verdict::Allowed
        }
        ((Some(t0), Some(schema)), (None, _)) if t0.eq_ignore_ascii_case("SCHEMA") => {
            ddladmin || engine.auth.authorize_schema_alter(&c, db, schema).is_ok()
        }
        // banco, usuário, papel e demais níveis: só db_owner (acima)
        _ => false,
    };
    if permitido {
        Ok(())
    } else {
        Err(no_perm())
    }
}

/// `sp_rename`: ALTER no objeto, ou na tabela do gatilho ou da restrição, e no schema de destino quando ele muda (Learn, sp_rename,
/// Permissions). Sem cadeia de propriedade, como `check_extended_property`.
pub(crate) fn check_rename(
    engine: &Engine,
    session: &SessionState,
    (db, schema, name): (&str, &str, &str),
    new_schema: Option<&str>,
) -> CasResult<()> {
    let Some(c) = caller_to_check(engine, session) else { return Ok(()) };
    if db_owner_or_sysadmin(engine, &c, db) || engine.auth.is_dbo(&c, db) {
        return Ok(());
    }
    // Na mesma ordem em que o `sp_rename` procura o nome.
    let parent = {
        let cat = engine.catalog.lock().unwrap();
        if cat.table_exists_in_db(db, schema, name)
            || cat.get_view_in_db(db, schema, name).is_some()
            || cat.get_procedure_in_db(db, schema, name).is_some()
            || cat.get_function_in_db(db, schema, name).is_some()
        {
            None
        } else if let Some(t) = cat.get_trigger_in_db(db, schema, name) {
            Some((t.table_schema.clone(), t.table_name.clone()))
        } else {
            cat.list_tables_in_db(db, Some(schema)).into_iter()
                .find(|t| t.constraints.iter().any(|x| x.name.eq_ignore_ascii_case(name)))
                .map(|t| (t.schema.clone(), t.name.clone()))
        }
    };
    let (schema, name) = parent.as_ref().map_or((schema, name), |(s, n)| (s.as_str(), n.as_str()));
    if engine.auth.can(&c, db, Some(schema), Some(name), Permission::Alter, &[]) != Verdict::Allowed {
        return Err(no_perm());
    }
    new_schema.map_or(Ok(()), |new| engine.auth.authorize_schema_alter(&c, db, new))
}

/// `sp_renamedb`: a permissão do `ALTER DATABASE`, também dentro de procedure.
pub(crate) fn check_renamedb(engine: &Engine, session: &SessionState, db: &str) -> CasResult<()> {
    caller_to_check(engine, session).map_or(Ok(()), |c| check_alter_database(engine, &c, db))
}

fn check_alter_database(engine: &Engine, c: &Caller, name: &str) -> CasResult<()> {
    let exists = engine.catalog.lock().unwrap().database_exists(name);
    if exists
        && !db_owner_or_sysadmin(engine, c, name)
        && !engine.auth.has_server_permission(c, Permission::AlterAnyDatabase)
        && !engine.auth.is_dbo(c, name)
    {
        return Err(sql_err(
            5011,
            format!(
                "User does not have permission to alter database '{}', the database does not exist, or the database is not in a state that allows access checks.",
                name
            ),
        ));
    }
    Ok(())
}

/// Procedure de sistema restrita a um papel fixo de servidor; o sysadmin sempre passa.
pub(crate) fn require_server_role(engine: &Engine, session: &SessionState, role: &str) -> CasResult<()> {
    let Some(c) = caller_to_check(engine, session) else { return Ok(()) };
    if c.as_user.is_none() && engine.auth.server_roles_of(&c.login).iter().any(|r| r.eq_ignore_ascii_case(role)) {
        return Ok(());
    }
    Err(no_perm())
}

// ============================================================================
// Visibilidade de metadados (Learn, "Metadata visibility configuration"): o login vê nos catálogos só os objetos em que tem
// alguma permissão (ou VIEW DEFINITION), e só a própria sessão sem VIEW SERVER STATE. Antes qualquer login via o nome e o texto
// de todas as tabelas, views e procedures, e a lista de sessões (NEO3A r17, item 13). Sem cadeia de propriedade: vale dentro de
// procedure também, como no SQL Server.
// ============================================================================

fn sees_object(engine: &Engine, c: &Caller, db: &str, schema: &str, name: &str) -> bool {
    db_owner_or_sysadmin(engine, c, db)
        || engine.auth.is_dbo(c, db)
        || !engine.auth.effective_permissions(c, db, Some(schema), Some(name)).is_empty()
        // SELECT em alguma coluna também dá visibilidade
        || engine.auth.can(c, db, Some(schema), Some(name), Permission::Select, &[String::new()]) == Verdict::Allowed
}

/// Tipo do usuário visível: qualquer permissão nele, herdada também do schema e do banco.
fn sees_type(engine: &Engine, c: &Caller, cat: &cassql_catalog::CatalogManager, db: &str, ty: &cassql_catalog::UserTypeMeta) -> bool {
    let name = format!("{}.{}", ty.schema, ty.name);
    let owner = permission_owner_id(cat, db, PermClass::Type, &name);
    [Permission::Control, Permission::Execute, Permission::References, Permission::ViewDefinition]
        .into_iter().any(|permission| engine.auth.authorize_owned(c, db, PermClass::Type, &name, permission, Some(owner)).is_ok())
}

/// `TYPE_ID` de tipo do usuário: `None` se não existe ou a sessão não o vê.
pub(crate) fn user_type_id(engine: &Engine, session: &SessionState, name: &str) -> Option<i32> {
    let plain = name.trim().replace(['[', ']'], "");
    let (schema, name) = plain.rsplit_once('.').map_or((None, plain.as_str()), |(s, n)| (Some(s), n));
    let cat = engine.catalog.lock().unwrap();
    let db = &session.current_db;
    let ty = cat.find_user_type(db, schema, name)?;
    caller_to_check(engine, session).is_none_or(|c| sees_type(engine, &c, &cat, db, ty)).then_some(ty.object_id)
}

/// O objeto `db.schema.name` é visível para a sessão (`OBJECT_DEFINITION`, `sp_helptext`).
pub(crate) fn metadata_visible(engine: &Engine, session: &SessionState, db: &str, schema: &str, name: &str) -> bool {
    caller_to_check(engine, session).is_none_or(|c| sees_object(engine, &c, db, schema, name))
}

/// A sessão vê as outras sessões (`sys.dm_exec_sessions`, `requests`, `connections`, `sysprocesses`, `sp_who`).
pub(crate) fn sees_all_sessions(engine: &Engine, session: &SessionState) -> bool {
    caller_to_check(engine, session).is_none_or(|c| view_server_state(engine, &c))
}

fn filter_broker_metadata(engine: &Engine, caller: &Caller, cat: &cassql_catalog::CatalogManager, db: &str,
    view: &str, rows: &mut Vec<Vec<SqlValue>>,
) -> bool {
    if !matches!(view, "services" | "service_queues" | "service_contracts" | "service_message_types" | "routes" | "remote_service_bindings"
        | "service_contract_usages" | "service_queue_usages" | "service_contract_message_usages") { return false; }
    if engine.auth.authorize_database(caller, db, Permission::ViewDefinition).is_ok() { return true; }
    let mut owners = engine.auth.db_roles_of(caller, db);
    owners.extend(engine.auth.current_db_user(caller, db));
    let owners: BTreeSet<_> = owners.iter().filter_map(|name| engine.auth.db_principal_id(db, name)).collect();
    if matches!(view, "routes" | "remote_service_bindings") {
        let permission = if view == "routes" { Permission::AlterAnyRoute } else { Permission::AlterAnyRemoteServiceBinding };
        if engine.auth.authorize_database(caller, db, permission).is_err() {
            rows.retain(|row| matches!(row.get(2), Some(SqlValue::I32(id)) if owners.contains(id)));
        }
        return true;
    }
    let broker = cat.get_database(db).and_then(|database| database.broker.as_deref());
    let visible_broker = |class: PermClass, name: &str, owner| owners.contains(&owner)
        || [Permission::References, Permission::Control, Permission::Alter, Permission::TakeOwnership, Permission::ViewDefinition]
            .into_iter().any(|perm| engine.auth.authorize_securable(caller, db, class, name, perm).is_ok());
    let services = || -> BTreeSet<i32> {
        broker.into_iter().flat_map(|broker| &broker.services).filter(|service| {
            owners.contains(&service.principal_id)
                || [Permission::Send, Permission::Control, Permission::Alter, Permission::TakeOwnership, Permission::ViewDefinition]
                    .into_iter().any(|perm| engine.auth.authorize_securable(caller, db, PermClass::Service, &service.name, perm).is_ok())
        }).map(|service| service.id).collect()
    };
    let queues = || -> BTreeSet<i32> {
        cat.all_tables_in_db(db).filter(|table| table.queue.is_some()).filter(|table| {
            cat.get_schema(db, &table.schema).is_some_and(|schema| owners.contains(&schema.principal_id))
                || sees_object(engine, caller, db, &table.schema, &table.name)
                || engine.auth.can(caller, db, Some(&table.schema), Some(&table.name), Permission::Receive, &[]) == Verdict::Allowed
        }).map(|table| table.object_id).collect()
    };
    let contracts = || -> BTreeSet<i32> {
        std::iter::once(cassql_catalog::broker_default_contract().id).chain(broker.into_iter()
            .flat_map(|broker| &broker.contracts).filter(|item| visible_broker(PermClass::Contract, &item.name, item.principal_id)).map(|item| item.id)).collect()
    };
    let messages = || -> BTreeSet<i32> {
        cassql_catalog::broker_system_message_types().map(|item| item.id).chain(broker.into_iter()
            .flat_map(|broker| &broker.message_types).filter(|item| visible_broker(PermClass::MessageType, &item.name, item.principal_id)).map(|item| item.id)).collect()
    };
    let (id_column, ids, related) = match view {
        "services" => (1, services(), None),
        "service_queues" => (1, queues(), None),
        "service_contracts" => (1, contracts(), None),
        "service_message_types" => (1, messages(), None),
        "service_contract_usages" => (0, services(), Some(contracts())),
        "service_queue_usages" => (0, services(), Some(queues())),
        "service_contract_message_usages" => (0, contracts(), Some(messages())),
        _ => unreachable!(),
    };
    rows.retain(|row| {
        let contains = |column: usize, ids: &BTreeSet<i32>| matches!(row.get(column), Some(SqlValue::I32(id)) if ids.contains(id));
        contains(id_column, &ids) && related.as_ref().is_none_or(|ids| contains(1, ids))
    });
    true
}

/// Tira das linhas de uma view de catálogo (`sys.*`, `INFORMATION_SCHEMA.*`) os objetos que a sessão não vê. A linha de
/// constraint, índice ou coluna segue a tabela (`parent_object_id`/`object_id`); objeto de sistema (sem nome no catálogo) fica.
/// ponytail: trigger em `sys.sql_modules` segue o próprio nome, não a tabela; `OBJECT_ID()`, `sp_help`, `sp_tables` e `sp_columns`
/// não filtram. Ampliar quando algum cliente depender disso.
#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_metadata_rows(
    engine: &Engine,
    session: &SessionState,
    cat: &cassql_catalog::CatalogManager,
    db: &str,
    (view_schema, view): (&str, &str),
    cols: &[String],
    rows: &mut Vec<Vec<SqlValue>>,
) {
    let Some(c) = caller_to_check(engine, session) else { return };
    let pos = |n: &str| cols.iter().position(|x| x.eq_ignore_ascii_case(n));
    if view_schema.eq_ignore_ascii_case("sys") && matches!(view.to_ascii_lowercase().as_str(), "service_broker_endpoints" | "endpoints" | "tcp_endpoints")
        && !engine.auth.has_server_permission(&c, Permission::ViewServerSecurityState) {
        if let Some(column) = pos("type_desc") {
            rows.retain(|row| !matches!(row.get(column), Some(SqlValue::String(kind)) if kind == "SERVICE_BROKER"));
        }
    }
    // o usuário assumido perde o VIEW ANY DATABASE do login: vê o banco atual, o master e o tempdb
    if c.as_user.is_some() && ["databases", "sysdatabases"].iter().any(|v| v.eq_ignore_ascii_case(view)) {
        let Some(i) = pos("name") else { return };
        rows.retain(|r| r.get(i).is_some_and(|v| {
            let name = v.to_string_repr();
            ["master", "tempdb", session.current_db.as_str()].iter().any(|d| d.eq_ignore_ascii_case(&name))
        }));
        return;
    }
    let mut by_name: std::collections::HashMap<(String, String), bool> = std::collections::HashMap::new();
    let mut vis = |s: &str, n: &str| {
        *by_name
            .entry((s.to_ascii_lowercase(), n.to_ascii_lowercase()))
            .or_insert_with(|| sees_object(engine, &c, db, s, n))
    };
    if view_schema.eq_ignore_ascii_case("INFORMATION_SCHEMA") {
        let par = [("TABLE_SCHEMA", "TABLE_NAME"), ("ROUTINE_SCHEMA", "ROUTINE_NAME"), ("SPECIFIC_SCHEMA", "SPECIFIC_NAME")]
            .iter()
            .find_map(|(a, b)| Some((pos(a)?, pos(b)?)));
        if let Some((si, ni)) = par {
            rows.retain(|r| match (r.get(si), r.get(ni)) {
                (Some(s), Some(n)) => vis(&s.to_string_repr(), &n.to_string_repr()),
                _ => true,
            });
        }
        return;
    }
    if view_schema.eq_ignore_ascii_case("sys") && filter_broker_metadata(engine, &c, cat, db, &view.to_ascii_lowercase(), rows) {
        return;
    }
    if view_schema.eq_ignore_ascii_case("sys") && ["types", "table_types", "assembly_types"].iter().any(|v| view.eq_ignore_ascii_case(v)) {
        let Some(id) = pos("user_type_id") else { return };
        let hidden: std::collections::HashSet<_> = cat.list_user_types_in_db(db).iter()
            .filter(|ty| !sees_type(engine, &c, cat, db, ty)).map(|ty| i64::from(ty.object_id)).collect();
        rows.retain(|row| row.get(id).and_then(|id| id.to_i64().ok()).is_none_or(|id| !hidden.contains(&id)));
        return;
    }
    let Some(oi) = pos("object_id").or_else(|| pos("id")) else { return };
    let pi = pos("parent_object_id").or_else(|| pos("parent_id")).or_else(|| pos("parent_obj"));
    // Colunas, restrições e o objeto `TT_` de um tipo de tabela seguem a visibilidade do tipo.
    let mut by_id: std::collections::HashMap<i64, bool> = cat.list_user_types_in_db(db).iter()
        .filter(|ty| ty.is_table_type && !sees_type(engine, &c, cat, db, ty)).map(|ty| (i64::from(ty.table_object_id), false)).collect();
    rows.retain(|r| {
        let num = |i: usize| r.get(i).and_then(|v| v.to_i64().ok());
        let Some(id) = pi.and_then(num).filter(|v| *v > 0).or_else(|| num(oi)) else { return true };
        *by_id.entry(id).or_insert_with(|| match cat.get_object_name(db, id as i32) {
            Some((s, n)) => vis(&s, &n),
            None => true,
        })
    });
}

/// VIEW SERVER STATE, ou ALTER SERVER STATE, que a implica (Learn, "GRANT Server Permissions", permissões implícitas). Sem isto o
/// login com ALTER SERVER STATE (direto ou pelo `processadmin`) recebia 229/2571 falso no `xp_readerrorlog` e no `INPUTBUFFER` (NEO5B r19).
fn view_server_state(engine: &Engine, c: &Caller) -> bool {
    engine.auth.has_server_permission(c, Permission::ViewServerState) || engine.auth.has_server_permission(c, Permission::AlterServerState)
}

/// `sp_readerrorlog`/`xp_readerrorlog`: securityadmin, VIEW ANY ERROR LOG ou VIEW SERVER STATE (Learn, sp_readerrorlog, Permissions;
/// o `securityadmin` e as duas permissões valem no SQL Server 2022 em diante). As `sp_` dão 27219 e a `xp_`, 229 (medido).
pub(crate) fn check_read_error_log(engine: &Engine, session: &SessionState, proc: &str) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    let secadmin = c.as_user.is_none() && engine.auth.server_roles_of(&c.login).iter().any(|r| r.eq_ignore_ascii_case("securityadmin"));
    if secadmin || engine.auth.has_server_permission(&c, Permission::ViewAnyErrorLog) || view_server_state(engine, &c) {
        return Ok(());
    }
    Err(if proc.starts_with("sp_") { sql_err(27219, "Caller does not have permissions to execute the stored procedure.") } else { denied_proc(proc) })
}

/// `sp_cycle_errorlog`: só sysadmin.
pub(crate) fn check_cycle_error_log(engine: &Engine, session: &SessionState) -> CasResult<()> {
    if unchecked(engine, session, &caller(engine, session)) { Ok(()) } else { Err(denied_proc("sp_cycle_errorlog")) }
}

fn denied_proc(proc: &str) -> CasError {
    sql_err(229, format!("The EXECUTE permission was denied on the object '{proc}', database 'mssqlsystemresource', schema 'sys'."))
}

/// Permissão dos DBCC conferidos fora do próprio braço (Learn, "Permissions" de cada comando), sem cadeia de propriedade (como
/// `check_dbcc_db`): TRACEON, TRACEOFF, OUTPUTBUFFER, PAGE e IND pedem sysadmin; FREEPROCCACHE, FREESYSTEMCACHE e DROPCLEANBUFFERS,
/// ALTER SERVER STATE; INPUTBUFFER, VIEW SERVER STATE (ou a sessão própria); OPENTRAN, UPDATEUSAGE e CHECKCONSTRAINTS, sysadmin ou
/// db_owner; SHOWCONTIG, DBREINDEX, CLEANTABLE e INDEXDEFRAG, dono da tabela, sysadmin, db_owner ou db_ddladmin; SHOW_STATISTICS,
/// SELECT na tabela. Os dois primeiros argumentos já vêm avaliados (`None` quando o comando não os usa).
pub(crate) fn check_dbcc_command(
    engine: &Engine,
    session: &SessionState,
    command: &str,
    arg0: Option<&str>,
    arg1: Option<&str>,
) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    let db = session.current_db.as_str();
    let nega = || Err(sql_err(2571, format!("User '{}' does not have permission to run DBCC {}.", c.login, command)));
    let dono_do_banco = |d: &str| db_owner_or_sysadmin(engine, &c, d) || engine.auth.is_dbo(&c, d);
    // um `fn` e não um closure: o resultado empresta do argumento, e o closure não liga as duas lifetimes
    fn nome(a: Option<&str>) -> Option<&str> {
        a.map(str::trim).filter(|t| !t.is_empty() && *t != "0")
    }
    match command {
        // CLONEDATABASE e FREESESSIONCACHE: sysadmin (Learn); LOGINFO, DBINFO e MEMORYSTATUS não são documentados: só sysadmin
        // (NEO5A r19: rodavam para qualquer login)
        "TRACEON" | "TRACEOFF" | "OUTPUTBUFFER" | "PAGE" | "IND" | "CLONEDATABASE" | "FREESESSIONCACHE" | "LOGINFO" | "DBINFO"
        | "MEMORYSTATUS" => nega(),
        // SQLPERF: VIEW SERVER PERFORMANCE STATE, que VIEW SERVER STATE (e ALTER SERVER STATE) implicam (Learn)
        "SQLPERF" => {
            if view_server_state(engine, &c) || engine.auth.has_server_permission(&c, Permission::ViewServerPerformanceState) {
                Ok(())
            } else {
                nega()
            }
        }
        // FLUSHAUTHCACHE derruba o cache de login das conexões: ALTER ANY CONNECTION, como o KILL
        "FLUSHAUTHCACHE" => {
            if engine.auth.has_server_permission(&c, Permission::AlterAnyConnection) {
                Ok(())
            } else {
                nega()
            }
        }
        "FREEPROCCACHE" | "FREESYSTEMCACHE" | "DROPCLEANBUFFERS" => {
            if engine.auth.has_server_permission(&c, Permission::AlterServerState) {
                Ok(())
            } else {
                nega()
            }
        }
        "INPUTBUFFER" => {
            let propria = arg0.and_then(|a| a.trim().parse::<i64>().ok()) == Some(i64::from(session.session_id));
            if propria || view_server_state(engine, &c) {
                Ok(())
            } else {
                nega()
            }
        }
        // o banco citado, não o atual: `DBCC OPENTRAN('outro')` e `CHECKCONSTRAINTS('outro.dbo.t')` conferiam o banco da sessão
        // (2571 falso para o db_owner do banco citado e passagem para quem só era db_owner do atual; NEO5A r19)
        "OPENTRAN" => {
            if dono_do_banco(nome(arg0).unwrap_or(db)) {
                Ok(())
            } else {
                nega()
            }
        }
        "CHECKCONSTRAINTS" => {
            let alvo = nome(arg0).map(|t| crate::eval::resolve_three_part_str(db, t).0).unwrap_or_else(|| db.to_string());
            if dono_do_banco(&alvo) {
                Ok(())
            } else {
                nega()
            }
        }
        "UPDATEUSAGE" => {
            // UPDATEUSAGE (banco | 0, ...): confere o banco citado
            if dono_do_banco(nome(arg0).unwrap_or(db)) {
                Ok(())
            } else {
                nega()
            }
        }
        "SHOWCONTIG" | "DBREINDEX" | "CLEANTABLE" | "INDEXDEFRAG" => {
            // SHOWCONTIG e DBREINDEX citam a tabela no 1º argumento; CLEANTABLE e INDEXDEFRAG, no 2º (o 1º é o banco)
            let tabela = if matches!(command, "SHOWCONTIG" | "DBREINDEX") { nome(arg0) } else { nome(arg1) };
            match tabela {
                Some(t) => {
                    let (d, s, n) = crate::eval::resolve_three_part_str(db, t);
                    check_dbcc_table(engine, session, command, &d, &s, &n)
                }
                None => {
                    let ddladmin = engine.auth.db_roles_of(&c, db).iter().any(|r| r.eq_ignore_ascii_case("db_ddladmin"));
                    if dono_do_banco(db) || ddladmin {
                        Ok(())
                    } else {
                        nega()
                    }
                }
            }
        }
        "SHOW_STATISTICS" => match nome(arg0) {
            Some(t) => {
                let (d, s, n) = crate::eval::resolve_three_part_str(db, t);
                if dono_do_banco(&d) || engine.auth.can(&c, &d, Some(&s), Some(&n), Permission::Select, &[]) == Verdict::Allowed {
                    Ok(())
                } else {
                    Err(sql_err(
                        2557,
                        format!("User '{}' does not have permission to run DBCC {} for object '{}'.", c.login, command, n),
                    ))
                }
            }
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Subconsulta em DEFAULT, CHECK ou coluna computada: o SQL Server recusa com 1046 para qualquer login; o casSQL aceitava e o valor
/// ficava `NULL` (NEO5A r19).
fn no_subquery_in_def(columns: &[ColumnDef], constraints: &[TableConstraint]) -> CasResult<()> {
    let mut exprs: Vec<&Expr> = Vec::new();
    table_def_exprs(columns, constraints, &mut exprs);
    no_subqueries(exprs)
}

pub(crate) fn no_subqueries<'a>(exprs: impl IntoIterator<Item = &'a Expr>) -> CasResult<()> {
    let mut refs = Refs::default();
    exprs.into_iter().for_each(|e| expr_refs(e, &mut refs));
    if refs.subs.is_empty() {
        Ok(())
    } else {
        Err(sql_err(1046, "Subqueries are not allowed in this context. Only scalar expressions are allowed."))
    }
}

/// `DECLARE @t TABLE (...)`: o mesmo conferido no `CREATE TABLE` (a variável de tabela não passa por `check_stmt`).
pub(crate) fn check_table_def(
    engine: &Engine,
    session: &SessionState,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
) -> CasResult<()> {
    no_subquery_in_def(columns, constraints)?;
    let mut exprs: Vec<&Expr> = Vec::new();
    table_def_exprs(columns, constraints, &mut exprs);
    if exprs.is_empty() {
        return Ok(());
    }
    match caller_to_check(engine, session) {
        Some(c) => check_subs(engine, session, &c, exprs, &[]),
        None => Ok(()),
    }
}

/// CTEs de INSERT/UPDATE/DELETE/MERGE (`WITH c AS (SELECT ..) INSERT .. SELECT .. FROM c`), conferidas como as do SELECT.
fn check_stmt_ctes(engine: &Engine, session: &SessionState, c: &Caller, ctes: &[Cte]) -> CasResult<Vec<String>> {
    let mut names = Vec::new();
    for cte in ctes {
        check_cte_body(engine, session, c, cte, &mut names, &[])?;
    }
    Ok(names)
}

/// Gancho do executor: chamado antes de cada statement. sysadmin (sem EXECUTE AS USER) passa direto.
pub(crate) fn check_stmt(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    if let Statement::Clr(stmt) = stmt {
        return crate::clr::authorize_ddl(engine, session, stmt);
    }
    // View e função temporárias não existem no SQL Server (4103 e 1074), para qualquer login, sysadmin inclusive. O casSQL as
    // criava, e o corpo lia a tabela sem conferir o SELECT de quem criou (NEO3A r17). Procedure `#p` existe e segue permitida.
    match stmt {
        Statement::CreateView { name, .. } | Statement::AlterView { name, .. } if name.name().starts_with('#') => {
            return Err(sql_err(4103, format!("\"{}\": Temporary views are not allowed.", name.name())));
        }
        Statement::CreateFunction { name, .. } | Statement::AlterFunction { name, .. } if name.name().starts_with('#') => {
            return Err(sql_err(1074, "Creation of temporary functions is not allowed."));
        }
        Statement::CreateTable { columns, constraints, .. } => no_subquery_in_def(columns, constraints)?,
        // O MERGE gravava na tabela de mesmo nome, e não na de dentro da CTE. Antes da permissão, para a resposta não dizer se a tabela existe.
        Statement::Merge { ctes, target, .. }
            if target.parts.len() == 1 && ctes.iter().any(|c| c.name.eq_ignore_ascii_case(target.name())) =>
        {
            return Err(sql_err(40517, format!(
                "O casSQL não aceita CTE como alvo do MERGE: '{}' é uma CTE deste comando. Para gravar em uma tabela, informe o esquema ou dê outro nome à CTE.",
                target.name()
            )));
        }
        // não há gatilho de DDL: aceito, o comando respondia sucesso ou desligava o gatilho de tabela com esse nome
        Statement::EnableDisableTrigger { on: None, .. } => {
            return Err(sql_err(40517, "ENABLE/DISABLE TRIGGER ... ON DATABASE | ALL SERVER is not supported: casSQL has no DDL or logon triggers."));
        }
        Statement::AlterTable { actions, .. } => {
            for a in actions {
                match a {
                    AlterTableAction::AddColumn { column: col, .. } => no_subquery_in_def(std::slice::from_ref(col), &[])?,
                    AlterTableAction::AddConstraint { constraint, .. } => no_subquery_in_def(&[], std::slice::from_ref(constraint))?,
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let Some(c) = caller_to_check(engine, session) else {
        return Ok(());
    };
    let db = session.current_db.as_str();
    match stmt {
        Statement::Query(q) => {
            check_query(engine, session, &c, q, &mut Vec::new(), &[])?;
            // o mesmo alvo que a execução usa: com `SELECT .. INTO t .. UNION ..` o INTO fica dentro da união, e olhar só o
            // `SetExpr::Select` deixava criar a tabela sem CREATE TABLE
            if let Some(into) = crate::query::leftmost_select_into(&q.body) {
                if !is_special(into.name()) {
                    let (d, sc) = db_schema_of(session, into);
                    engine.auth.authorize_database(&c, &d, Permission::CreateTable)?;
                    engine.auth.authorize_schema_alter(&c, &d, &sc)?;
                }
            }
            Ok(())
        }
        Statement::Insert { ctes, table, columns, output, source, .. } => {
            let mut names = check_stmt_ctes(engine, session, &c, ctes)?;
            let cols: Vec<String> = columns.iter().map(|x| x.to_ascii_lowercase()).collect();
            check_obj(engine, session, &c, table, Permission::Insert, &cols, None)?;
            check_output(engine, session, &c, table, output)?;
            match source {
                InsertSource::Query(q) => check_query(engine, session, &c, q, &mut names, &[]),
                InsertSource::Values(rows) => check_subs(engine, session, &c, rows.iter().flatten(), &names),
                _ => Ok(()),
            }
        }
        Statement::Update { ctes, top, target, assignments, output, from, where_clause, .. } => {
            let names = check_stmt_ctes(engine, session, &c, ctes)?;
            let (target, alias) = crate::dml_target(engine, session, ctes, target, from)?;
            let alias = alias.as_deref().unwrap_or(target.name()).to_ascii_lowercase();
            let cols: Vec<String> = {
                let (db, schema) = db_schema_of(session, &target);
                let cat = engine.catalog.lock().unwrap();
                let meta = cat.get_table_in_db(&db, &schema, target.name());
                assignments.iter().map(|a| meta.map_or_else(|| a.target.name(), |meta| crate::update_column_name(meta, &a.target)).to_ascii_lowercase()).collect()
            };
            check_obj(engine, session, &c, &target, Permission::Update, &cols, None)?;
            // SELECT nas colunas que o SET e o WHERE leem (Learn, UPDATE, Permissions). Antes bastava "alguma coluna" e só com WHERE
            // ou FROM: `UPDATE t SET id = CASE WHEN seg LIKE 'S%' THEN 1/0 ELSE 1 END` lia `seg` sem SELECT (NEO4A r18)
            // `SET c += 1` pela view lê `c`
            let view = resolve_dml(engine, session, &target).is_some_and(|(_, view)| view);
            let somadas: Vec<Expr> =
                assignments.iter().filter(|a| view && a.op != AssignOp::Eq).map(|a| Expr::Identifier(a.target.name().to_string())).collect();
            let lidas = assignments.iter().map(|a| &a.value).chain(where_clause.iter()).chain(&somadas);
            check_dml_reads(engine, session, &c, &target, &alias, lidas, where_clause.is_some() || !from.is_empty())?;
            check_output(engine, session, &c, &target, output)?;
            let exprs = assignments.iter().map(|a| &a.value).chain(where_clause).chain(top.iter().map(|t| &*t.count));
            let outer = dml_outer(engine, session, &target, &alias);
            check_from(engine, session, &c, from, exprs.clone(), output, &names, &outer)?;
            check_subs_outer(engine, session, &c, exprs, &names, &outer)
        }
        Statement::Delete { ctes, top, target, output, from, where_clause, .. } => {
            let names = check_stmt_ctes(engine, session, &c, ctes)?;
            let (target, alias) = crate::dml_target(engine, session, ctes, target, from)?;
            let alias = alias.as_deref().unwrap_or(target.name()).to_ascii_lowercase();
            check_obj(engine, session, &c, &target, Permission::Delete, &[], None)?;
            check_dml_reads(engine, session, &c, &target, &alias, where_clause.iter(), where_clause.is_some() || !from.is_empty())?;
            check_output(engine, session, &c, &target, output)?;
            let exprs = where_clause.iter().chain(top.iter().map(|t| &*t.count));
            let outer = dml_outer(engine, session, &target, &alias);
            check_from(engine, session, &c, from, exprs.clone(), output, &names, &outer)?;
            check_subs_outer(engine, session, &c, exprs, &names, &outer)
        }
        // "Requires the ALTER ANY CONNECTION permission" (Learn: KILL); antes qualquer login derrubava a sessão de outro (NEO2A r16)
        Statement::Kill { spid } => {
            if !engine.auth.has_server_permission(&c, Permission::AlterAnyConnection) {
                return Err(sql_err(6102, "User does not have permission to use the KILL statement."));
            }
            check_subs(engine, session, &c, [spid], &[])
        }
        Statement::Merge { ctes, target, target_alias, source, on, clauses, output } => {
            let names = check_stmt_ctes(engine, session, &c, ctes)?;
            check_output(engine, session, &c, target, output)?;
            // a origem do MERGE (`USING dbo.t`) e as expressões das cláusulas não eram conferidas: um usuário sem SELECT copiava a
            // tabela para uma #temp (mesma classe dos caminhos do NEO2A r16, achado na revisão da correção)
            let mut exprs: Vec<&Expr> = vec![on];
            for cl in clauses {
                match cl {
                    MergeClause::Matched { condition, action } | MergeClause::NotMatchedBySource { condition, action } => {
                        exprs.extend(condition);
                        if let MergeMatchedAction::Update(a) = action {
                            exprs.extend(a.iter().map(|x| &x.value));
                        }
                    }
                    MergeClause::NotMatchedByTarget { condition, values, .. } => {
                        exprs.extend(condition);
                        exprs.extend(values);
                    }
                }
            }
            let alias = target_alias.clone().map(|name| cassql_sql_parser::TableAlias { name, columns: Vec::new() });
            // O MERGE grava na tabela, mesmo com uma CTE de mesmo nome: com o nome completo, `check_set_expr` não a toma pela CTE.
            let name = resolve_table_or_view(engine, session, target)
                .map_or_else(|| target.clone(), |r| ObjectName { parts: vec![r.db, r.schema, r.name] });
            let from = [TableFactor::Table { name, alias, hints: Vec::new() }, source.clone()]
                .map(|relation| TableWithJoins { relation, joins: Vec::new() });
            check_from(engine, session, &c, &from, exprs, output, &names, &[])?;
            for cl in clauses {
                match cl {
                    MergeClause::Matched { action: MergeMatchedAction::Update(_), .. }
                    | MergeClause::NotMatchedBySource { action: MergeMatchedAction::Update(_), .. } => {
                        check_obj(engine, session, &c, target, Permission::Update, &[], None)?
                    }
                    MergeClause::Matched { action: MergeMatchedAction::Delete, .. }
                    | MergeClause::NotMatchedBySource { action: MergeMatchedAction::Delete, .. } => {
                        check_obj(engine, session, &c, target, Permission::Delete, &[], None)?
                    }
                    MergeClause::NotMatchedByTarget { .. } => {
                        check_obj(engine, session, &c, target, Permission::Insert, &[], None)?
                    }
                }
            }
            Ok(())
        }
        Statement::TruncateTable { table } => check_obj(
            engine, session, &c, table, Permission::Alter, &[],
            Some((4701, obj_not_found("{}"))),
        ),
        Statement::CreateTable { name, columns, constraints, .. } => {
            create_check(engine, session, &c, name, Permission::CreateTable)?;
            // só `#temp`: a tabela é de quem a cria e a cadeia de propriedade com a função (de `dbo`) não vale. Na tabela
            // permanente o dono dela e o da função são o mesmo, e a função roda encadeada, como no SQL Server
            let mut exprs: Vec<&Expr> = Vec::new();
            if is_special(name.name()) {
                table_def_exprs(columns, constraints, &mut exprs);
            }
            check_subs(engine, session, &c, exprs, &[])
        }
        Statement::CreateView { name, .. } => create_check(engine, session, &c, name, Permission::CreateView),
        Statement::CreateProcedure { name, .. } => create_check(engine, session, &c, name, Permission::CreateProcedure),
        Statement::CreateFunction { name, .. } => create_check(engine, session, &c, name, Permission::CreateFunction),
        Statement::CreateSchema { .. } => engine.auth.authorize_database(&c, db, Permission::CreateSchema),
        Statement::AlterSchema { name, transfer, is_type } => {
            // qualquer objeto, e no banco dele: só a tabela e a view eram conferidas, e o schema era o do banco atual
            let (d, sc) = db_schema_of(session, transfer);
            // o destino é conferido antes do objeto, como no SQL Server
            engine.auth.authorize_schema_alter(&c, &d, name)
                .map_err(|_| sql_err(15151, cannot_find("schema", name, "alter")))?;
            // tipo: CONTROL no schema de origem ou no próprio tipo
            let (kind, object) = if *is_type { ("type", "") } else { ("object", transfer.name()) };
            if engine.auth.can(&c, &d, Some(&sc), Some(object), Permission::Control, &[]) != Verdict::Allowed
                && !(*is_type && engine.auth.authorize_securable(&c, &d, PermClass::Type, &format!("{sc}.{}", transfer.name()), Permission::Control).is_ok())
            {
                let exists = {
                    let cat = engine.catalog.lock().unwrap();
                    if *is_type { cat.get_user_type_in_db(&d, &sc, transfer.name()).is_some() } else { cat.get_object_id(&d, &sc, transfer.name()).is_some() }
                };
                let verb = if exists { "transfer" } else { "find" };
                return Err(sql_err(15151, cannot_find(kind, transfer.name(), verb)));
            }
            Ok(())
        }
        Statement::DropSchema { name, .. } => {
            let can = |schema, name, perm| engine.auth.can(&c, db, schema, name, perm, &[]) == Verdict::Allowed;
            if can(Some(name.as_str()), Some(""), Permission::Control) || can(None, None, Permission::AlterAnySchema)
                || engine.auth.db_roles_of(&c, db).iter().any(|r| r.eq_ignore_ascii_case("db_ddladmin"))
            {
                return Ok(());
            }
            Err(sql_err(15151, cannot_find("schema", name, "drop")))
        }
        Statement::AlterTable { name, actions } => {
            let number = if matches!(actions[..], [AlterTableAction::EnableTrigger { .. }]) { 1088 } else { 4902 };
            check_obj(engine, session, &c, name, Permission::Alter, &[], Some((number, obj_not_found("{}"))))?;
            let mut exprs: Vec<&Expr> = Vec::new();
            if is_special(name.name()) {
                for a in actions {
                    match a {
                        AlterTableAction::AddColumn { column: col, .. } => table_def_exprs(std::slice::from_ref(col), &[], &mut exprs),
                        AlterTableAction::AddConstraint { constraint, .. } => table_def_exprs(&[], std::slice::from_ref(constraint), &mut exprs),
                        _ => {}
                    }
                }
            }
            check_subs(engine, session, &c, exprs, &[])
        }
        Statement::CreateIndex { table, .. } | Statement::AlterIndex { table, .. } => check_obj(
            engine, session, &c, table, Permission::Alter, &[],
            Some((1088, obj_not_found("{}"))),
        ),
        Statement::CreateTrigger { name, table, .. } | Statement::AlterTrigger { name, table, .. } => {
            if matches!(stmt, Statement::AlterTrigger { .. }) {
                check_trigger(engine, session, &c, name, "alter")?;
            }
            // o gatilho é criado na tabela do banco DELE: `CREATE TRIGGER outro.dbo.tg ON dbo.t` conferia a do banco atual
            let (d, _) = db_schema_of(session, name);
            let table = ObjectName::from_parts(vec![d, table.schema().unwrap_or("dbo").to_string(), table.name().to_string()]);
            check_obj(engine, session, &c, &table, Permission::Alter, &[], Some((1088, obj_not_found("{}"))))
        }
        Statement::DropTrigger { names, .. } => names.iter().try_for_each(|n| check_trigger(engine, session, &c, n, "drop")),
        Statement::EnableDisableTrigger { names, on: Some(table), .. } => {
            let (d, sc) = db_schema_of(session, table);
            let first = engine.catalog.lock().unwrap().list_triggers_for_table(&d, &sc, table.name()).into_iter().next();
            // ALL numa tabela sem gatilho não faz nada, e o SQL Server aceita de qualquer um
            let Some(first) = first else { return Ok(()) };
            let cited = names.first().map_or(first.name, |n| n.name().to_string());
            check_obj(engine, session, &c, table, Permission::Alter, &[], Some((1088, obj_not_found(&cited))))
        }
        Statement::CreateSequence { name, .. } => create_in_schema(engine, session, &c, name, no_perm),
        Statement::CreateSynonym { name, .. } => create_in_schema(engine, session, &c, name, || {
            sql_err(262, format!("CREATE SYNONYM permission denied in database '{db}'."))
        }),
        Statement::CreateType { name, .. } => create_in_schema(engine, session, &c, name, || {
            sql_err(262, format!("CREATE TYPE permission denied in database '{db}'."))
        }),
        Statement::AlterSequence { name, .. } => check_alter_any(engine, session, &c, name, || sql_err(15151, cannot_find("sequence", name.name(), "alter"))),
        Statement::DropSequence { names, .. } => names.iter().try_for_each(|n| {
            check_alter_any(engine, session, &c, n, || sql_err(3701, cannot_find("sequence", n.name(), "drop")))
        }),
        Statement::DropSynonym { name, .. } => check_alter_any(engine, session, &c, name, || sql_err(3701, cannot_find("synonym", name.name(), "drop"))),
        Statement::DropType { names, .. } => names.iter().try_for_each(|n| {
            check_alter_any(engine, session, &c, n, || sql_err(218, format!(
                "Could not find the type '{}'. Either it does not exist or you do not have the necessary permission.", n.full_name())))
        }),
        Statement::DropIndex { table: Some(t), .. } => check_obj(
            engine, session, &c, t, Permission::Alter, &[],
            Some((1088, obj_not_found("{}"))),
        ),
        Statement::DropTable { names, .. } => {
            for n in names {
                check_obj(engine, session, &c, n, Permission::Alter, &[], Some((3701, cannot_find("table", "{}", "drop"))))?;
            }
            Ok(())
        }
        Statement::DropView { names, .. } => {
            for n in names {
                check_obj(engine, session, &c, n, Permission::Alter, &[], Some((3701, cannot_find("view", "{}", "drop"))))?;
            }
            Ok(())
        }
        Statement::AlterView { name, .. } => check_obj(
            engine, session, &c, name, Permission::Alter, &[],
            Some((15151, cannot_find("view", "{}", "alter"))),
        ),
        Statement::DropProcedure { names, .. } | Statement::DropFunction { names, .. } => {
            for n in names {
                check_routine(engine, session, &c, n, "procedure", "drop", 3701)?;
            }
            Ok(())
        }
        Statement::AlterProcedure { name, .. } | Statement::AlterFunction { name, .. } => {
            check_routine(engine, session, &c, name, "procedure", "alter", 15151)
        }
        Statement::Use { database } => {
            let exists = engine.catalog.lock().unwrap().database_exists(database);
            if exists {
                crate::check_database_open(engine, session, database, true)?;
                engine.auth.check_db_access(&c, database)?;
            }
            Ok(())
        }
        Statement::CreateDatabase { .. } => engine.auth.authorize_create_database(&c),
        Statement::AttachDatabase { .. } => engine.auth.authorize_create_database(&c),
        Statement::AlterDatabase { name, action, query_store: Some(_) } if crate::query_store::only_query_store(action) => {
            if engine.auth.authorize_database(&c, name, Permission::Alter).is_ok() {
                Ok(())
            } else {
                Err(crate::query_store::cannot_alter(name, !engine.catalog.lock().unwrap().database_exists(name)))
            }
        }
        Statement::AlterDatabase { name, .. } => check_alter_database(engine, &c, name),

        Statement::DropDatabase { names, .. } => {
            for n in names {
                let exists = engine.catalog.lock().unwrap().database_exists(n);
                if exists && !db_owner_or_sysadmin(engine, &c, n) && !engine.auth.has_server_permission(&c, Permission::ControlServer) {
                    return Err(sql_err(
                        3701,
                        format!("Cannot drop the database '{}', because it does not exist or you do not have permission.", n),
                    ));
                }
            }
            Ok(())
        }
        Statement::Backup { kind, database, .. } => {
            let perm = if matches!(kind, cassql_sql_parser::BackupKind::Log) {
                Permission::BackupLog
            } else {
                Permission::BackupDatabase
            };
            let exists = engine.catalog.lock().unwrap().database_exists(database);
            if exists && !db_owner_or_sysadmin(engine, &c, database) {
                engine.auth.authorize_database(&c, database, perm)?;
            }
            Ok(())
        }
        Statement::Restore { database, .. } => {
            if !engine.auth.has_server_permission(&c, Permission::CreateAnyDatabase) {
                return Err(sql_err(
                    3110,
                    format!(
                        "User does not have permission to RESTORE database '{}'.",
                        database.clone().unwrap_or_default()
                    ),
                ));
            }
            Ok(())
        }
        Statement::AlterServerAffinity { .. } => {
            if !engine.auth.has_server_permission(&c, Permission::AlterSettings) {
                return Err(sql_err(15247, "User does not have permission to perform this action."));
            }
            Ok(())
        }
        Statement::Reconfigure { .. } => {
            if !engine.auth.has_server_permission(&c, Permission::AlterSettings) {
                return Err(sql_err(5812, "You do not have permission to run 'RECONFIGURE'."));
            }
            Ok(())
        }
        Statement::Checkpoint { .. } => {
            if !db_owner_or_sysadmin(engine, &c, db)
                && !engine.auth.is_dbo(&c, db)
                && !engine.auth.has_server_permission(&c, Permission::AlterSettings)
            {
                return Err(sql_err(
                    262,
                    format!("CHECKPOINT permission denied in database '{}'.", db),
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `sp_MSdbuserpriv N'serv'` (SMO ServerConnection.UserProfile): 1 = sysadmin, 2 = CREATE DATABASE, 4 = CREATE XP.
pub(crate) fn server_user_profile(engine: &Engine, session: &SessionState) -> i32 {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return 7;
    }
    if engine.auth.has_server_permission(&c, Permission::CreateAnyDatabase) { 2 } else { 0 }
}

/// Comandos so de sysadmin (DBCC CHECKPRIMARYFILE le arquivos do servidor; sp_fulltext_service), como no SQL Server.
/// Chamado pelo proprio handler: DBCC/EXEC rodam no caminho procedural, que nao passa por `check_stmt`.
pub(crate) fn require_sysadmin(engine: &Engine, session: &SessionState, command: &str) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    Err(sql_err(2571, format!("User '{}' does not have permission to run {}.", c.login, command)))
}

/// Procedures e tabelas do Agent: só sysadmin, porque os passos dos trabalhos rodam como `sa`.
pub(crate) fn check_agent(engine: &Engine, session: &SessionState, verb: &str, object: &str) -> CasResult<()> {
    if unchecked(engine, session, &caller(engine, session)) {
        return Ok(());
    }
    Err(sql_err(229, format!("The {verb} permission was denied on the object '{object}', database 'msdb', schema 'dbo'.")))
}

/// Trabalho de quem não é (ou deixou de ser) sysadmin não executa: versões anteriores deixavam qualquer login criá-lo.
pub fn check_agent_owner(engine: &Engine, owner: &str) -> Result<(), String> {
    if engine.auth.is_sysadmin_caller(&Caller::login(owner)) {
        return Ok(());
    }
    Err(format!("The job owner '{owner}' is not a member of the sysadmin role. The step was not executed."))
}

/// DBCC que verifica ou encolhe o banco inteiro (CHECKDB, CHECKTABLE, CHECKALLOC, CHECKCATALOG, CHECKFILEGROUP, SHRINKDATABASE,
/// SHRINKFILE): sysadmin ou db_owner (Learn, "Permissions" de cada comando). O `CHECKTABLE` do casSQL verifica o banco todo e
/// devolve a contagem de linhas de todas as tabelas, por isso exige o banco e não só a tabela. Antes qualquer login rodava (NEO3A r17).
pub(crate) fn check_dbcc_db(engine: &Engine, session: &SessionState, command: &str, db: &str) -> CasResult<()> {
    // sem cadeia de propriedade: a permissão do DBCC é de quem chama, mesmo dentro de procedure (como `require_sysadmin`)
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    if db_owner_or_sysadmin(engine, &c, db) || engine.auth.is_dbo(&c, db) || engine.auth.has_server_permission(&c, Permission::ControlServer) {
        return Ok(());
    }
    Err(sql_err(2571, format!("User '{}' does not have permission to run DBCC {}.", c.login, command)))
}

/// DBCC CHECKIDENT numa tabela: dono do schema, sysadmin, db_owner ou db_ddladmin (Learn, "Permissions"). Aproximação para o dono do
/// schema: ALTER na tabela, como o `TRUNCATE`. Antes `DBCC CHECKIDENT(.., RESEED, n)` mudava a identidade para qualquer login.
pub(crate) fn check_dbcc_table(engine: &Engine, session: &SessionState, command: &str, db: &str, schema: &str, table: &str) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    let ddladmin = engine.auth.db_roles_of(&c, db).iter().any(|r| r.eq_ignore_ascii_case("db_ddladmin"));
    if db_owner_or_sysadmin(engine, &c, db)
        || engine.auth.is_dbo(&c, db)
        || ddladmin
        || engine.auth.can(&c, db, Some(schema), Some(table), Permission::Alter, &[]) == Verdict::Allowed
    {
        return Ok(());
    }
    Err(sql_err(
        2557,
        format!("User '{}' does not have permission to run DBCC {} for object '{}'.", c.login, command, table),
    ))
}

/// FROM de UPDATE, DELETE e MERGE, conferido como o SELECT que lê as mesmas colunas: antes bastava SELECT em alguma coluna, e
/// `UPDATE t SET v = s.segredo FROM t JOIN s ..` copiava a coluna negada (COR-36).
/// `ctes`: CTEs do statement; um nome de CTE no FROM não é a tabela de mesmo nome (`WITH seg AS (..) UPDATE .. FROM t JOIN seg`).
#[allow(clippy::too_many_arguments)]
fn check_from<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    from: &[TableWithJoins],
    exprs: impl IntoIterator<Item = &'a Expr>,
    output: &Option<OutputClause>,
    ctes: &[String],
    outer: &[OuterTable],
) -> CasResult<()> {
    if from.is_empty() {
        return Ok(());
    }
    let mut projection: Vec<SelectItem> = exprs.into_iter().map(|e| SelectItem::Expr { expr: e.clone(), alias: None }).collect();
    // `*` sem prefixo é o da tabela alvo, conferido em `check_output`
    projection.extend(output.iter().flat_map(|o| &o.items).filter(|i| !matches!(i, SelectItem::Wildcard)).cloned());
    let select = Select {
        distinct: false,
        top: None,
        projection,
        into: None,
        from: from.to_vec(),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
    };
    check_set_expr(engine, session, c, &SetExpr::Select(Box::new(select)), &mut ctes.to_vec(), &[], outer)
}

fn create_check(engine: &Engine, session: &SessionState, c: &Caller, name: &ObjectName, perm: Permission) -> CasResult<()> {
    if is_special(name.name()) {
        return Ok(());
    }
    let (db, schema) = db_schema_of(session, name);
    engine.auth.authorize_database(c, &db, perm)?;
    engine.auth.authorize_schema_alter(c, &db, &schema)
}

/// Sequência, sinônimo e tipo: ALTER no schema (o motor não tem CREATE SEQUENCE, SYNONYM nem TYPE para conceder).
fn create_in_schema(engine: &Engine, session: &SessionState, c: &Caller, name: &ObjectName, denied: impl Fn() -> CasError) -> CasResult<()> {
    let (db, schema) = db_schema_of(session, name);
    engine.auth.authorize_schema_alter(c, &db, &schema).map_err(|e| match e {
        CasError::Sql { number: 2760, .. } => denied(),
        e => e,
    })
}

/// ALTER em sequência, sinônimo ou tipo. O que não existe segue: quem executa dá o erro, ou aceita o IF EXISTS.
fn check_alter_any(engine: &Engine, session: &SessionState, c: &Caller, name: &ObjectName, denied: impl Fn() -> CasError) -> CasResult<()> {
    let (db, schema) = db_schema_of(session, name);
    let exists = {
        let cat = engine.catalog.lock().unwrap();
        cat.get_sequence_in_db(&db, &schema, name.name()).is_some()
            || cat.get_synonym_in_db(&db, &schema, name.name()).is_some()
            || cat.get_user_type_in_db(&db, &schema, name.name()).is_some()
    };
    if exists && engine.auth.can(c, &db, Some(&schema), Some(name.name()), Permission::Alter, &[]) != Verdict::Allowed {
        return Err(denied());
    }
    Ok(())
}

/// ALTER e DROP TRIGGER: ALTER na tabela do gatilho.
fn check_trigger(engine: &Engine, session: &SessionState, c: &Caller, name: &ObjectName, verb: &str) -> CasResult<()> {
    let (db, schema) = db_schema_of(session, name);
    let parent = engine.catalog.lock().unwrap().get_trigger_in_db(&db, &schema, name.name()).map(|t| (t.table_schema.clone(), t.table_name.clone()));
    match parent {
        Some((s, t)) if engine.auth.can(c, &db, Some(&s), Some(&t), Permission::Alter, &[]) != Verdict::Allowed => {
            Err(sql_err(3701, cannot_find("trigger", name.name(), verb)))
        }
        _ => Ok(()),
    }
}

fn check_routine(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    name: &ObjectName,
    kind: &str,
    verb: &str,
    number: i32,
) -> CasResult<()> {
    let (db, schema) = db_schema_of(session, name);
    let exists = {
        let cat = engine.catalog.lock().unwrap();
        cat.get_procedure_in_db(&db, &schema, name.name()).is_some()
            || cat.get_function_in_db(&db, &schema, name.name()).is_some()
    };
    if exists
        && engine.auth.can(c, &db, Some(&schema), Some(name.name()), Permission::Alter, &[]) != Verdict::Allowed
    {
        return Err(sql_err(number, cannot_find(kind, name.name(), verb)));
    }
    Ok(())
}

/// Gancho de `execute_procedure_call`: EXECUTE sobre a procedure de usuario.
pub(crate) fn check_exec_proc(
    engine: &Engine,
    session: &SessionState,
    proc_meta: &cassql_catalog::ProcedureMeta,
) -> CasResult<()> {
    // `#p` é de quem a criou (no SQL Server só a sessão dele a vê): não há EXECUTE a conceder, e o corpo roda com a permissão de
    // quem chama. Antes o login sem EXECUTE no banco não executava a própria `#p`, nem `AS SELECT 1` (229 falso, NEO4A r18)
    if proc_meta.name.starts_with('#') {
        return Ok(());
    }
    caller_to_check(engine, session).map_or(Ok(()), |c| {
        authorize(engine, session, &c, (&proc_meta.database, &proc_meta.schema, &proc_meta.name), Permission::Execute, &[])
    })
}

// ============================================================================
// Execucao do DDL de seguranca
// ============================================================================

fn opt<'a>(options: &'a [(String, String)], key: &str) -> Option<&'a str> {
    options
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn on_off(v: &str) -> bool {
    v.eq_ignore_ascii_case("on")
}

fn clean(s: &str) -> String {
    s.trim().trim_start_matches('[').trim_end_matches(']').to_string()
}

fn refresh_user_name(engine: &Engine, session: &mut SessionState) {
    let c = caller(engine, session);
    session.user_name = engine
        .auth
        .current_db_user(&c, &session.current_db)
        .unwrap_or_else(|| "dbo".to_string());
}

fn resolve_principal(session: &SessionState, p: &str) -> String {
    if let Some(v) = p.strip_prefix('@') {
        let _ = v;
        if let Some(val) = session.variables.get(&p.to_ascii_lowercase()) {
            return val.to_string_repr();
        }
    }
    clean(p)
}

fn perm_spec_object(
    engine: &Engine,
    session: &SessionState,
    class: Option<&str>,
    on: Option<&ObjectName>,
) -> CasResult<(PermClass, Option<String>)> {
    let Some(on) = on else {
        return Ok((PermClass::Database, None));
    };
    match class.unwrap_or("OBJECT") {
        "SCHEMA" => Ok((PermClass::Schema, Some(clean(on.name()).to_ascii_lowercase()))),
        "USER" => Ok((PermClass::User, Some(clean(on.name()).to_ascii_lowercase()))),
        "ROLE" => Ok((PermClass::Role, Some(clean(on.name()).to_ascii_lowercase()))),
        "DATABASE" => Ok((PermClass::Database, None)),
        "TYPE" => {
            let schema = on.schema().unwrap_or("dbo");
            let cat = engine.catalog.lock().unwrap();
            if on.parts.len() <= 2 && cat.get_user_type_in_db(&session.current_db, schema, on.name()).is_some() {
                Ok((PermClass::Type, Some(format!("{schema}.{}", on.name()).to_ascii_lowercase())))
            } else {
                Err(sql_err(15151, cannot_find("type", &on.full_name(), "change permissions on")))
            }
        }
        class @ ("SERVICE" | "ASSEMBLY" | "CONTRACT" | "MESSAGE TYPE") => {
            let cat = engine.catalog.lock().unwrap();
            let class = match class {
                "SERVICE" => PermClass::Service,
                "ASSEMBLY" => PermClass::Assembly,
                "CONTRACT" => PermClass::Contract,
                _ => PermClass::MessageType,
            };
            if on.parts.len() == 1 && crate::securable_id(&cat, &session.current_db, class, on.name()).is_some() {
                let name = if class == PermClass::Service { on.name().to_string() } else { on.name().to_ascii_lowercase() };
                Ok((class, Some(name)))
            } else {
                Err(sql_err(
                    15151,
                    format!(
                        "Cannot find the object '{}', because it does not exist or you do not have permission.",
                        on.full_name()
                    ),
                ))
            }
        }
        _ => {
            if let Some(r) = resolve_table_or_view(engine, session, on) {
                return Ok((PermClass::Object, Some(format!("{}.{}", r.schema, r.name).to_ascii_lowercase())));
            }
            // procedures / funcoes / sequences
            let (db, schema) = db_schema_of(session, on);
            let found = {
                let cat = engine.catalog.lock().unwrap();
                cat.get_procedure_in_db(&db, &schema, on.name()).is_some()
                    || cat.get_function_in_db(&db, &schema, on.name()).is_some()
                    || cat.get_sequence_in_db(&db, &schema, on.name()).is_some()
            };
            if found {
                return Ok((PermClass::Object, Some(format!("{}.{}", schema, on.name()).to_ascii_lowercase())));
            }
            Err(sql_err(
                15151,
                format!(
                    "Cannot find the object '{}', because it does not exist or you do not have permission.",
                    on.full_name()
                ),
            ))
        }
    }
}

/// Quem altera um papel ou os membros dele: ALTER ROLE, `sp_addrolemember`, `sp_droprolemember` e o papel do `sp_adduser`.
/// Papel fixo, só o db_owner (Learn, ALTER ROLE, Permissions): senão db_securityadmin, ALTER ANY ROLE ou CONTROL chegariam a ele.
/// `members`: inclui ou retira membro, o que o DENY no papel impede. Como no SQL Server 2025, não impede o db_securityadmin, nem
/// o rename.
fn check_alter_role(engine: &Engine, session: &SessionState, c: &Caller, db: &str, role: &str, members: bool) -> CasResult<()> {
    let denied = || Err(sql_err(15151, cannot_find("role", role, "alter")));
    if !engine.auth.can_manage_principals(c, db, false) {
        return denied();
    }
    if engine.auth.is_dbo(c, db) || unchecked(engine, session, c) {
        return Ok(());
    }
    if cassql_core::det::is_active() && engine.auth.role_requires_dbo(db, role)? {
        return Err(no_perm());
    }
    let blocked = || members && engine.auth.principal_denied(c, db, PermClass::Role, role, Permission::Alter)
        && !engine.auth.db_roles_of(c, db).iter().any(|r| r.eq_ignore_ascii_case("db_securityadmin"));
    if engine.auth.is_fixed_role(db, role) || blocked() { denied() } else { Ok(()) }
}

/// DROP ROLE e `sp_droprole`: o DENY de CONTROL no papel impede; o de ALTER, não (medido no SQL Server 2025).
fn check_drop_role(engine: &Engine, session: &SessionState, c: &Caller, db: &str, role: &str) -> CasResult<()> {
    let free = engine.auth.is_dbo(c, db) || unchecked(engine, session, c);
    if !engine.auth.can_manage_principals(c, db, false) || (!free && engine.auth.principal_denied(c, db, PermClass::Role, role, Permission::Control)) {
        return Err(sql_err(15151, cannot_find("role", role, "drop")));
    }
    Ok(())
}

/// ALTER USER e DROP USER, e as procedures antigas. O DENY no usuário só não vale para o dono do banco e o sysadmin: como no SQL
/// Server 2025, o membro de db_owner é recusado.
fn check_user(engine: &Engine, session: &SessionState, c: &Caller, db: &str, user: &str, verb: &str, deny: bool) -> CasResult<()> {
    let owner = || unchecked(engine, session, c)
        || (engine.auth.is_dbo(c, db) && engine.auth.current_db_user(c, db).is_some_and(|u| u.eq_ignore_ascii_case("dbo")));
    if !engine.auth.can_manage_principals(c, db, true)
        || (deny && !owner() && engine.auth.principal_denied(c, db, PermClass::User, user, Permission::Alter))
    {
        return Err(sql_err(15151, cannot_find("user", user, verb)));
    }
    Ok(())
}

fn check_principal_ownership(engine: &Engine, session: &SessionState, db: &str, id: i32) -> CasResult<()> {
    let cat = engine.catalog.lock().unwrap();
    if cat.get_database(db).is_some_and(|d| d.schemas.iter().any(|s| s.principal_id == id)) {
        return Err(sql_err(15138, "The database principal owns a schema in the database, and cannot be dropped."));
    }
    let owns_object = || sql_err(15138, "O principal possui securáveis e não pode ser removido.");
    if cat.get_database(db).is_some_and(|d| cassql_catalog::principal_owns_clr_or_broker(&d.assemblies, d.broker.as_deref(), id)) {
        return Err(owns_object());
    }
    // A remoção do principal é imediata; um rollback ainda pode devolver o objeto ao dono.
    if let Some(tid) = session.current_txn {
        let undo_log = engine.txn.lock().unwrap().undo_since(tid, 0);
        for undo in undo_log {
            if let crate::UndoEntry::Ddl { snaps, .. } = undo {
                for snap in snaps {
                    if cassql_catalog::CatalogManager::ddl_snapshot_has_owner(&snap, db, id)? {
                        return Err(owns_object());
                    }
                }
            }
        }
    }
    Ok(())
}

fn lock_db_principals<'a>(engine: &'a Engine, session: &SessionState, db: &str) -> CasResult<crate::ObjectLocks<'a>> {
    crate::lock_objects(engine, session, &[(db.into(), String::new(), String::new())], |_| Vec::new())
}

fn log_db_principals(engine: &Engine, session: &SessionState, db: &str) -> CasResult<()> {
    let Some(tid) = session.current_txn.filter(|_| !cassql_core::det::is_active()) else { return Ok(()) };
    crate::log_security_image(engine, tid, engine.auth.principal_image(db)?, true)
}

/// Trava o escopo de servidor até o fim da transação e guarda a imagem. O logon não passa por ela.
/// ponytail: uma trava para todos os logins e papéis; uma por principal exige desfazer por principal.
fn lock_server<'a>(engine: &'a Engine, session: &SessionState, secret: Option<&str>, owner_db: Option<&str>) -> CasResult<crate::ObjectLocks<'a>> {
    let mut names = vec![(String::new(), "server::".into(), String::new())];
    names.extend(owner_db.map(|db| (db.into(), String::new(), String::new())));
    let locks = crate::lock_objects(engine, session, &names, |_| Vec::new())?;
    if let Some(tid) = session.current_txn.filter(|_| !cassql_core::det::is_active()) {
        crate::log_security_image(engine, tid, engine.auth.server_image(secret, owner_db)?, true)?;
    }
    Ok(locks)
}

/// Membros e permissões de servidor: quem não tem como mudá-los recebe o erro sem prender a trava.
fn lock_server_if_authorized<'a>(engine: &'a Engine, session: &SessionState, c: &Caller) -> CasResult<Option<crate::ObjectLocks<'a>>> {
    (session.auth_disabled || engine.auth.has_server_authority(c)).then(|| lock_server(engine, session, None, None)).transpose()
}

fn permission_lock(db: &str, class: PermClass, object: &str) -> (String, String, String) {
    let (schema, name) = match class {
        PermClass::Contract | PermClass::MessageType | PermClass::Database | PermClass::User | PermClass::Role => ("", ""),
        PermClass::Service => ("service::", object),
        PermClass::Assembly => ("assembly::", object),
        PermClass::Schema => (object, ""),
        _ => object.split_once('.').unwrap_or(("dbo", object)),
    };
    (db.into(), schema.into(), name.into())
}

fn log_principal_drop(engine: &Engine, session: &SessionState, db: &str, class: PermClass, name: &str) -> CasResult<Option<Vec<(PermClass, String)>>> {
    let Some(tid) = session.current_txn.filter(|_| !cassql_core::det::is_active()) else { return Ok(None) };
    // O desfazer físico segura o catálogo até voltar ao estado anterior. Leia estado e undo depois dele.
    let cat = engine.catalog.lock().unwrap();
    let mut targets = engine.auth.principal_permission_targets(db, class, name)?;
    let id = engine.auth.db_principal_id(db, name);
    let outros = engine.txn.lock().unwrap().other_active_undo(Some(tid));
    targets.extend(outros.iter().filter_map(|undo| match undo {
        crate::UndoEntry::Permissions(image) => cassql_auth::AuthManager::principal_permission_undo_target(image, db, class, name, id),
        _ => None,
    }));
    drop(cat);
    let names: Vec<_> = targets.iter().map(|(class, object)| permission_lock(db, *class, object)).collect();
    let _locks = crate::lock_objects(engine, session, &names, |_| Vec::new())?;
    // As imagens saem na ordem inversa do desfazer: as permissões conferem o ID do principal já restaurado.
    for (class, object) in &targets {
        crate::log_security_image(engine, tid, engine.auth.permission_image(db, *class, object)?, true)?;
    }
    log_db_principals(engine, session, db)?;
    Ok(Some(targets.into_iter().collect()))
}

fn drop_role(engine: &Engine, session: &SessionState, c: &Caller, db: &str, role: &str, if_exists: bool) -> CasResult<()> {
    let names = [(db.into(), String::new(), String::new()), (db.into(), crate::clr::FEATURE_LOCK.into(), String::new())];
    let _locks = crate::lock_objects(engine, session, &names, |_| Vec::new())?;
    check_drop_role(engine, session, c, db, role)?;
    if let Some(principal) = engine.auth.sys_database_principals(db).into_iter()
        .find(|row| row.principal_type == "R" && row.name.eq_ignore_ascii_case(role)) {
        check_principal_ownership(engine, session, db, principal.principal_id)?;
    }
    let targets = log_principal_drop(engine, session, db, PermClass::Role, role)?;
    if targets.is_some() { check_drop_role(engine, session, c, db, role)?; }
    match engine.auth.drop_role_with_targets(db, role, targets.as_deref()) {
        Err(CasError::Sql { number: 15151, .. }) if if_exists => Ok(()),
        result => result,
    }
}

fn drop_user(engine: &Engine, session: &SessionState, c: &Caller, db: &str, user: &str, if_exists: bool) -> CasResult<()> {
    let names = [(db.into(), String::new(), String::new()), (db.into(), crate::clr::FEATURE_LOCK.into(), String::new())];
    let _locks = crate::lock_objects(engine, session, &names, |_| Vec::new())?;
    check_user(engine, session, c, db, user, "drop", true)?;
    let name = clean(user);
    if let Some(principal) = engine.auth.sys_database_principals(db).into_iter()
        .find(|row| row.principal_type != "R" && row.principal_id > 2 && clean(&row.name).eq_ignore_ascii_case(&name)) {
        check_principal_ownership(engine, session, db, principal.principal_id)?;
    }
    let targets = log_principal_drop(engine, session, db, PermClass::User, user)?;
    if targets.is_some() { check_user(engine, session, c, db, user, "drop", true)?; }
    match engine.auth.drop_user_with_targets(db, user, targets.as_deref()) {
        Err(CasError::Sql { number: 15151, .. }) if if_exists => Ok(()),
        result => result,
    }
}

fn change_database_owner(engine: &Engine, session: &SessionState, c: &Caller, db: &str, owner: &str) -> CasResult<()> {
    if !engine.catalog.lock().unwrap().database_exists(db) {
        return Err(sql_err(15151, format!("Cannot find the database '{db}', because it does not exist or you do not have permission.")));
    }
    // sem autenticação (`--no-auth`) não há login a conferir
    let sa = Caller::login("sa");
    let _locks = (session.auth_disabled || engine.auth.authorize_database(c, db, Permission::TakeOwnership).is_ok())
        .then(|| lock_server(engine, session, None, Some(db))).transpose()?;
    engine.auth.change_database_owner(if session.auth_disabled { &sa } else { c }, db, owner)
}

/// `ALTER AUTHORIZATION ON SCHEMA`: exige ser dono do schema ou ter TAKE OWNERSHIP nele, e poder representar o novo dono. Como
/// no SQL Server, as permissões explícitas do schema e dos objetos dele saem, antes da troca: uma queda no meio não deixa
/// permissão a mais. Com o mesmo dono, nada muda.
fn change_schema_owner(engine: &Engine, session: &SessionState, c: &Caller, schema: &str, owner: &str) -> CasResult<()> {
    let db = session.current_db.as_str();
    if matches!(schema.to_ascii_lowercase().as_str(), "sys" | "information_schema" | "dbo" | "guest") {
        return Err(sql_err(15150, format!("Cannot alter the schema '{schema}'.")));
    }
    let missing = |kind: &str, name: &str| sql_err(15151, format!("Cannot find the {kind} '{name}', because it does not exist or you do not have permission."));
    let in_schema = |class: PermClass, object: &str| match class {
        PermClass::Schema => object.eq_ignore_ascii_case(schema),
        PermClass::Object | PermClass::Type => object.split_once('.').is_some_and(|(s, _)| s.eq_ignore_ascii_case(schema)),
        _ => false,
    };
    // ponytail: não espera o GRANT concorrente num objeto ainda sem permissão; travar todos os objetos do schema resolve.
    let mut names = vec![(db.to_string(), String::new(), String::new()), (db.to_string(), schema.to_string(), String::new())];
    names.extend(engine.auth.permission_names(db).into_iter()
        .filter(|(class, object)| matches!(class, PermClass::Object | PermClass::Type) && in_schema(*class, object))
        .filter_map(|(_, object)| object.split_once('.').map(|(s, n)| (db.to_string(), s.to_string(), n.to_string()))));
    let _locks = crate::lock_objects(engine, session, &names, |_| Vec::new())?;
    let current = engine.catalog.lock().unwrap().get_schema(db, schema).map(|s| s.principal_id);
    let Some(current) = current.filter(|&current| {
        let owns = || {
            engine.auth.current_db_user(c, db).and_then(|user| engine.auth.db_principal_id(db, &user)) == Some(current)
                || engine.auth.db_roles_of(c, db).iter().any(|role| engine.auth.db_principal_id(db, role) == Some(current))
        };
        session.auth_disabled || owns() || engine.auth.can_take_schema(c, db, schema)
    }) else {
        return Err(missing("schema", schema));
    };
    let id = engine.auth.db_principal_id(db, owner).ok_or_else(|| missing("user", owner))?;
    if !(session.auth_disabled || engine.auth.is_dbo(c, db) || engine.auth.can_impersonate(c, db, owner)
        || engine.auth.is_db_role_member(c, db, owner, None) == Some(true))
    {
        return Err(missing("principal", owner));
    }
    if id == current {
        return Ok(());
    }
    for (class, object) in engine.auth.permission_names(db) {
        if in_schema(class, &object) {
            crate::drop_permissions(engine, session.current_txn, db, class, &object)?;
        }
    }
    let mut cat = engine.catalog.lock().unwrap();
    crate::with_catalog_undo(engine, session.current_txn, &mut cat, |cat| vec![cat.ddl_capture_schemas(db)],
        |cat| cat.set_schema_owner(db, schema, id))
}

/// `owner_sid` de `sys.databases` e `sid` de `sysdatabases`, que o catálogo não conhece: o SID do login dono, o mesmo de
/// `SUSER_SID`.
pub(crate) fn fill_database_owner(engine: &Engine, view: &str, cols: &[String], rows: &mut [Vec<SqlValue>]) {
    let column = match view.to_ascii_lowercase().as_str() {
        "databases" => "owner_sid",
        "sysdatabases" => "sid",
        _ => return,
    };
    let pos = |name: &str| cols.iter().position(|c| c == name);
    let (Some(name), Some(sid)) = (pos("name"), pos(column)) else { return };
    for row in rows {
        let owner = engine.auth.database_owner(&row[name].to_string_repr());
        row[sid] = engine.auth.sid_of_login(&owner).map_or(SqlValue::Null, SqlValue::Bytes);
    }
}

/// Executa o DDL de seguranca (CREATE/ALTER/DROP LOGIN|USER|ROLE, GRANT/DENY/REVOKE, EXECUTE AS, REVERT).
pub fn exec_security(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    out: &mut ExecResult,
) -> CasResult<()> {
    let c = caller(engine, session);
    let db = session.current_db.clone();
    if cassql_core::det::is_active() && !engine.auth.is_sysadmin_caller(&c) {
        let privileged_target = match stmt {
            Statement::AlterLogin { name, .. } | Statement::DropLogin { name } => {
                engine.auth.has_server_permission(&Caller::login(name), Permission::ControlServer)
            }
            Statement::AlterServerRole { name, .. } | Statement::DropServerRole { name } | Statement::CreateServerRole { name, .. } => {
                name.eq_ignore_ascii_case("sysadmin")
            }
            _ => false,
        };
        if privileged_target { return Err(no_perm()); }
    }
    // Inclui a via de servidor, que não passa pela trava dos securáveis do banco.
    if matches!(stmt, Statement::Permission { .. }) {
        crate::settle_aborts(engine, &mut engine.catalog.lock().unwrap())?;
    }
    match stmt {
        Statement::CreateLogin { name, password, options } => {
            let check = || engine.auth.can_manage_logins(&c).then_some(()).ok_or_else(no_perm);
            check()?;
            let default_db = opt(options, "DEFAULT_DATABASE");
            let _locks = lock_server(engine, session, None, None)?;
            check()?;
            match opt(options, "FROM").map(str::to_ascii_uppercase).as_deref() {
                Some("WINDOWS") => {
                    if password.is_some() || options.iter().any(|(key, _)| !matches!(key.to_ascii_uppercase().as_str(), "FROM" | "DEFAULT_DATABASE" | "DEFAULT_LANGUAGE")) {
                        return Err(sql_err(156, "Opção inválida para CREATE LOGIN FROM WINDOWS."));
                    }
                    #[cfg(windows)]
                    engine.auth.create_windows_login(name, default_db)?;
                    #[cfg(not(windows))]
                    return Err(sql_err(40517, "Logins Windows exigem um servidor casSQL no Windows."));
                }
                Some("EXTERNAL") => {
                    let allowed = ["FROM", "TENANT_ID", "OBJECT_ID", "DEFAULT_DATABASE"];
                    if password.is_some() || options.iter().any(|(key, _)| {
                        !allowed.iter().any(|item| key.eq_ignore_ascii_case(item))
                            || options.iter().filter(|(other, _)| key.eq_ignore_ascii_case(other)).count() != 1
                    }) {
                        return Err(sql_err(156, "Opções inválidas para CREATE LOGIN FROM EXTERNAL PROVIDER."));
                    }
                    let identity = cassql_core::config::EntraIdentity {
                        tenant_id: opt(options, "TENANT_ID").and_then(|id| id.parse().ok())
                            .ok_or_else(|| sql_err(156, "Informe TENANT_ID como UUID."))?,
                        object_id: opt(options, "OBJECT_ID").and_then(|id| id.parse().ok())
                            .ok_or_else(|| sql_err(156, "Informe OBJECT_ID como UUID."))?,
                    };
                    engine.auth.create_entra_login(name, identity, default_db)?;
                }
                Some(_) => return Err(sql_err(40517, "O provedor externo desse login ainda não é suportado.")),
                None => {
                    let pw = password.as_deref().ok_or_else(|| sql_err(156, "CREATE LOGIN requer WITH PASSWORD ou FROM WINDOWS."))?;
                    let check_policy = opt(options, "CHECK_POLICY").map(on_off).unwrap_or(false);
                    let check_exp = opt(options, "CHECK_EXPIRATION").map(on_off).unwrap_or(false);
                    let must = opt(options, "MUST_CHANGE").is_some();
                    engine.auth.create_login_ex(name, pw, default_db, check_policy, check_exp, must)?;
                }
            }
            out.message = format!("Login '{}' created.", name);
        }
        Statement::AlterLogin { name, password, enable, unlock, options } => {
            let self_login = is_own_login(&c, name);
            let check = || {
                let manage = engine.auth.can_manage_logins(&c);
                if !manage && !self_login {
                    return Err(sql_err(15151, cannot_find("login", name, "alter")));
                }
                if !manage && (enable.is_some() || *unlock || opt(options, "CHECK_POLICY").is_some()
                    || (cassql_core::det::is_active() && options.iter().any(|(key, _)| !key.eq_ignore_ascii_case("OLD_PASSWORD")))) {
                    return Err(no_perm());
                }
                Ok(manage)
            };
            check()?;
            let o = LoginOpts {
                password: password.clone(),
                old_password: opt(options, "OLD_PASSWORD").map(str::to_string),
                default_db: opt(options, "DEFAULT_DATABASE").map(str::to_string),
                check_policy: opt(options, "CHECK_POLICY").map(on_off),
                check_expiration: opt(options, "CHECK_EXPIRATION").map(on_off),
                must_change: opt(options, "MUST_CHANGE").is_some(),
                enable: *enable,
                unlock: *unlock,
                new_name: opt(options, "NAME").map(clean),
            };
            let _locks = lock_server(engine, session, Some(name), None)?;
            let manage = check()?;
            engine.auth.alter_login(name, &o, !manage)?;
            out.message = format!("Login '{}' altered.", name);
        }
        Statement::DropLogin { name } => {
            let check = || {
                if !engine.auth.can_manage_logins(&c) {
                    return Err(sql_err(15151, cannot_find("login", name, "drop")));
                }
                if !cassql_core::det::is_active() { ensure_not_logged_in(engine, name)?; }
                Ok(())
            };
            check()?;
            let _locks = lock_server(engine, session, Some(name), None)?;
            check()?;
            engine.auth.drop_login_ex(name)?;
            out.message = format!("Login '{}' dropped.", name);
        }
        Statement::CreateUser { name, for_login, default_schema, without_login } => {
            let _locks = lock_db_principals(engine, session, &db)?;
            if !engine.auth.can_manage_principals(&c, &db, true) {
                return Err(no_perm());
            }
            let login = if *without_login { "" } else { for_login.as_deref().unwrap_or(name.as_str()) };
            if cassql_core::det::is_active() && engine.auth.get_login(login).is_some_and(|account| account.windows_login || account.entra_login) {
                return Err(no_perm());
            }
            log_db_principals(engine, session, &db)?;
            engine.auth.create_user_ex(&db, name, login, default_schema.as_deref())?;
            out.message = format!("User '{}' created.", name);
        }
        Statement::AlterUser { name, default_schema, new_name, login } => {
            let _locks = lock_db_principals(engine, session, &db)?;
            // trocar só o login não passa pelo DENY: quem tem CONTROL no banco pode
            check_user(engine, session, &c, &db, name, "alter", new_name.is_some() || default_schema.is_some())?;
            // remapear o login exige CONTROL no banco (Learn, ALTER USER, Permissions)
            if login.is_some() && engine.auth.authorize_database(&c, &db, Permission::Control).is_err() {
                return Err(no_perm());
            }
            if cassql_core::det::is_active() && (name.eq_ignore_ascii_case("dbo") || name.eq_ignore_ascii_case("guest")
                || login.as_deref().and_then(|login| engine.auth.get_login(login)).is_some_and(|account| account.windows_login || account.entra_login))
            {
                return Err(no_perm());
            }
            // Serializa a troca de nome com a conferência de identidade no DROP USER e no CLR.
            let _cat = engine.catalog.lock().unwrap();
            log_db_principals(engine, session, &db)?;
            engine
                .auth
                .alter_user(&db, name, new_name.as_deref(), login.as_deref(), default_schema.as_deref())?;
            out.message = format!("User '{}' altered.", name);
        }
        Statement::DropUser { if_exists, name } => {
            drop_user(engine, session, &c, &db, name, *if_exists)?;
            out.message = format!("User '{}' dropped.", name);
        }
        Statement::AlterAuthorization { database: Some(name), owner, .. } => {
            change_database_owner(engine, session, &c, name, owner)?;
            out.message = format!("Database '{name}' owner changed.");
        }
        Statement::AlterAuthorization { schema: Some(name), owner, .. } => {
            change_schema_owner(engine, session, &c, name, owner)?;
            out.message = format!("Schema '{name}' owner changed.");
        }
        Statement::AlterAuthorization { .. } => {
            out.push_info("ALTER AUTHORIZATION had no effect: casSQL only changes the owner of databases and schemas.".into());
        }
        Statement::CreateRole { name, .. } => {
            let _locks = lock_db_principals(engine, session, &db)?;
            if !engine.auth.can_manage_principals(&c, &db, false) {
                return Err(no_perm());
            }
            log_db_principals(engine, session, &db)?;
            engine.auth.create_role(&db, name)?;
            out.message = format!("Role '{}' created.", name);
        }
        Statement::AlterRole { name, action } => {
            let _locks = lock_db_principals(engine, session, &db)?;
            check_alter_role(engine, session, &c, &db, name, !matches!(action, AlterRoleAction::NewName(_)))?;
            log_db_principals(engine, session, &db)?;
            match action {
                AlterRoleAction::AddMember(m) => engine.auth.add_role_member_ex(&db, name, m)?,
                AlterRoleAction::DropMember(m) => engine.auth.drop_role_member_ex(&db, name, m)?,
                AlterRoleAction::NewName(n) => engine.auth.rename_role(&db, name, n)?,
            }
            out.message = format!("Role '{}' altered.", name);
        }
        Statement::CreateServerRole { name, authorization } => {
            let check = || engine.auth.can_manage_server_roles(&c).then_some(())
                .ok_or_else(|| sql_err(262, "CREATE SERVER ROLE permission denied in database 'master'."));
            check()?;
            let _locks = lock_server(engine, session, None, None)?;
            check()?;
            engine
                .auth
                .create_server_role(name, authorization.as_deref())?;
            out.message = format!("Server role '{}' created.", name);
        }
        Statement::AlterServerRole { name, action } => {
            let _locks = lock_server_if_authorized(engine, session, &c)?;
            match action {
                AlterRoleAction::AddMember(m) => engine.auth.add_server_role_member_ex(&c, name, m, true)?,
                AlterRoleAction::DropMember(m) => engine.auth.add_server_role_member_ex(&c, name, m, false)?,
                AlterRoleAction::NewName(n) => {
                    if !engine.auth.can_manage_server_roles(&c) {
                        return Err(sql_err(15151, cannot_find("server role", name, "alter")));
                    }
                    engine.auth.rename_server_role(name, n)?;
                }
            }
            out.message = format!("Server role '{}' altered.", name);
        }
        Statement::DropServerRole { name } => {
            let check = || engine.auth.can_manage_server_roles(&c).then_some(())
                .ok_or_else(|| sql_err(15151, cannot_find("server role", name, "drop")));
            check()?;
            let _locks = lock_server(engine, session, None, None)?;
            check()?;
            engine.auth.drop_server_role(name)?;
            out.message = format!("Server role '{}' dropped.", name);
        }
        Statement::DropRole { if_exists, name } => {
            drop_role(engine, session, &c, &db, name, *if_exists)?;
            out.message = format!("Role '{}' dropped.", name);
        }
        Statement::Permission {
            action,
            permissions,
            on_object,
            principals,
            with_grant_option,
            grant_option_for,
            cascade,
            columns,
            class,
            as_principal,
        } => exec_permission(
            engine, session, &c, *action, permissions, on_object.as_ref(), principals,
            (*with_grant_option, *grant_option_for, *cascade), columns, class.as_deref(), as_principal.as_deref(), out,
        )?,
        Statement::ExecuteAs { kind, principal, no_revert } => {
            if session.broker_identity.is_some() { return Err(sql_err(15151, "A ativação não pode trocar de identidade.")); }
            match kind {
                ExecuteAsKind::User | ExecuteAsKind::Login => {
                    let target = resolve_principal(session, principal.as_deref().unwrap_or(""));
                    let (login, _user) = engine.auth.exec_as(
                        session.session_id,
                        &c,
                        &db,
                        matches!(kind, ExecuteAsKind::User),
                        &target,
                        *no_revert,
                    )?;
                    session.login_name = login;
                    refresh_user_name(engine, session);
                }
                // ponytail: EXECUTE AS CALLER/OWNER/SELF so tem sentido no cabecalho de procedure (ignorado aqui).
                _ => {}
            }
        }
        Statement::Revert => {
            if let Some(login) = engine.auth.revert(session.session_id) {
                session.login_name = login;
                refresh_user_name(engine, session);
            }
        }
        _ => {}
    }
    Ok(())
}

/// Recusa no líder quem a aplicação recusaria. A aplicação confere tudo de novo, na posição do log.
pub fn precheck_definition(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    let db = session.current_db.as_str();
    let auth = &engine.auth;
    let (allowed, refusal) = match stmt {
        Statement::CreateLogin { .. } => (auth.can_manage_logins(&c), no_perm()),
        Statement::AlterLogin { name, .. } => (auth.can_manage_logins(&c) || is_own_login(&c, name), sql_err(15151, cannot_find("login", name, "alter"))),
        Statement::DropLogin { name } => (auth.can_manage_logins(&c), sql_err(15151, cannot_find("login", name, "drop"))),
        Statement::CreateUser { .. } => (auth.can_manage_principals(&c, db, true), no_perm()),
        Statement::AlterUser { name, .. } => (auth.can_manage_principals(&c, db, true), sql_err(15151, cannot_find("user", name, "alter"))),
        Statement::DropUser { name, .. } => (auth.can_manage_principals(&c, db, true), sql_err(15151, cannot_find("user", name, "drop"))),
        Statement::CreateRole { .. } => (auth.can_manage_principals(&c, db, false), no_perm()),
        Statement::AlterRole { name, .. } => (auth.can_manage_principals(&c, db, false), sql_err(15151, cannot_find("role", name, "alter"))),
        Statement::DropRole { name, .. } => (auth.can_manage_principals(&c, db, false), sql_err(15151, cannot_find("role", name, "drop"))),
        Statement::CreateServerRole { .. } => (auth.can_manage_server_roles(&c), sql_err(262, "CREATE SERVER ROLE permission denied in database 'master'.")),
        Statement::AlterServerRole { .. } => (auth.has_server_authority(&c), no_perm()),
        Statement::DropServerRole { name } => (auth.can_manage_server_roles(&c), sql_err(15151, cannot_find("server role", name, "drop"))),
        Statement::Permission { action, permissions, on_object, class, columns, .. } => {
            let deny = matches!(action, PermissionAction::Deny);
            for permission in permissions {
                let permission = Permission::from_str(permission)?;
                if matches!(class.as_deref(), Some("LOGIN" | "SERVER")) || on_object.is_none() && permission.is_server_level() {
                    let object = on_object.as_ref().map(|object| clean(object.name()));
                    if !auth.may_grant_server(&c, permission, object.as_deref(), deny) { return Err(no_perm()); }
                } else {
                    let (class, object) = perm_spec_object(engine, session, class.as_deref(), on_object.as_ref())?;
                    let spec = PermSpec { class, object, columns: columns.clone(), permission };
                    if !auth.may_grant_on(&c, db, &spec, permission_owner(engine, db, &spec)) { return Err(cassql_auth::AuthManager::grant_denied(db, &spec)); }
                }
            }
            return Ok(());
        }
        Statement::Exec(_) if crate::procedural::raft_agent_call(stmt).is_some() => (false, sql_err(15247, "Agent Raft exige sysadmin.")),
        Statement::Exec(call) if crate::change_set::ledger_digest(call) => return crate::ledger::check_digest(engine, session, db),
        Statement::Exec(_) => return require_sysadmin(engine, session, "Configuração CLR no Raft"),
        Statement::Dbcc { args, .. } => {
            let Some(Expr::Literal(Literal::String(table) | Literal::NString(table))) = args.first() else { return Ok(()) };
            let (db, schema, table) = crate::eval::resolve_three_part_str(db, table);
            return check_dbcc_table(engine, session, "CHECKIDENT", &db, &schema, &table);
        }
        Statement::Broker(command) => return crate::broker::authorize_ddl(engine, session, command),
        _ => return check_stmt(engine, session, stmt),
    };
    if allowed { Ok(()) } else { Err(refusal) }
}

/// Só as permissões e classes novas são conferidas; as combinações que já existiam continuam como estavam.
fn check_compatible(engine: &Engine, db: &str, spec: &PermSpec) -> CasResult<()> {
    use Permission::*;
    let new_class = spec.class.securable_prefix().is_some();
    let fits = match spec.class {
        PermClass::Service => matches!(spec.permission, Send | Control | Alter | TakeOwnership | ViewDefinition),
        PermClass::Assembly | PermClass::Contract | PermClass::MessageType => matches!(spec.permission, Control | Alter | TakeOwnership | ViewDefinition | References),
        PermClass::Type => matches!(spec.permission, Control | Execute | TakeOwnership | ViewDefinition | References),
        PermClass::Object if spec.permission == Receive => {
            let object = spec.object.as_deref().unwrap_or_default();
            let (schema, name) = object.split_once('.').unwrap_or(("dbo", object));
            engine.catalog.lock().unwrap().get_table_in_db(db, schema, name).is_some_and(|t| t.queue.is_some())
        }
        PermClass::Database => !matches!(spec.permission, Receive | Send),
        _ => !spec.permission.is_new_in_024(),
    };
    if fits && (spec.columns.is_empty() || !(new_class || spec.permission.is_new_in_024())) {
        Ok(())
    } else {
        Err(not_compatible(spec.permission))
    }
}

fn not_compatible(perm: Permission) -> CasError {
    sql_err(4606, format!("Granted or revoked privilege {perm} is not compatible with object."))
}

pub(crate) fn check_broker_reference(engine: &Engine, caller: &Caller, db: &str, class: PermClass, name: &str, owner: i32) -> CasResult<()> {
    let principal = engine.auth.current_db_user(caller, db).and_then(|user| engine.auth.db_principal_id(db, &user));
    if principal == Some(owner) || engine.auth.db_roles_of(caller, db).iter().any(|role| engine.auth.db_principal_id(db, role) == Some(owner)) {
        return Ok(());
    }
    engine.auth.authorize_securable(caller, db, class, name, Permission::References)
}

fn permission_owner(engine: &Engine, db: &str, spec: &PermSpec) -> i32 {
    let cat = engine.catalog.lock().unwrap();
    permission_owner_id(&cat, db, spec.class, spec.object.as_deref().unwrap_or_default())
}

pub(crate) fn permission_owner_id(cat: &cassql_catalog::CatalogManager, db: &str, class: PermClass, name: &str) -> i32 {
    let broker = || cat.get_database(db)?.broker.as_deref();
    match class {
        PermClass::Object | PermClass::Type => name.split_once('.').and_then(|(schema, _)| cat.get_schema(db, schema)).map(|s| s.principal_id),
        PermClass::Schema => cat.get_schema(db, name).map(|s| s.principal_id),
        PermClass::Assembly => cat.get_database(db).and_then(|d| d.assemblies.iter().find(|a| a.name.eq_ignore_ascii_case(name))).map(|a| a.principal_id),
        PermClass::Service => broker().and_then(|b| b.services.iter().find(|s| s.name == name)).map(|s| s.principal_id),
        PermClass::Contract => broker().and_then(|b| b.contracts.iter().find(|c| c.name.eq_ignore_ascii_case(name))).map(|c| c.principal_id),
        PermClass::MessageType => broker().and_then(|b| b.message_types.iter().find(|m| m.name.eq_ignore_ascii_case(name))).map(|m| m.principal_id),
        _ => None,
    }.unwrap_or(1)
}

/// Destinatários que o SQL Server 2025 não grava: `dbo`, `sys`, `INFORMATION_SCHEMA`, o dono do objeto, `sa` e quem executa
/// saem da lista só com um aviso; papel fixo é o erro 4617. Quem não pode conceder fica na lista e recebe a recusa de sempre.
#[allow(clippy::too_many_arguments)]
fn skip_reserved_grantees(
    engine: &Engine,
    c: &Caller,
    db: &str,
    deny: bool,
    entries: &mut Vec<(String, PermSpec)>,
    server_entries: &mut Vec<(String, Permission)>,
    on_object: Option<&ObjectName>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let special = || sql_err(4617, "Cannot grant, deny or revoke permissions to or from special roles.");
    let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let total = entries.len() + server_entries.len();
    let user = engine.auth.current_db_user(c, db);
    let mut kept = Vec::with_capacity(entries.len());
    for (grantee, spec) in entries.drain(..) {
        let owner = permission_owner(engine, db, &spec);
        if engine.auth.may_grant_on(c, db, &spec, owner) {
            // `public` é papel fixo e `guest` pode ser quem executa: os dois continuam recebendo.
            if !is(&grantee, "public") && engine.auth.is_fixed_role(db, &grantee) {
                return Err(special());
            }
            if ["dbo", "sys", "information_schema"].iter().any(|n| is(&grantee, n))
                || (!is(&grantee, "guest") && user.as_deref().is_some_and(|u| is(&grantee, u)))
                || engine.auth.db_principal_id(db, &grantee) == Some(owner)
            {
                continue;
            }
        }
        kept.push((grantee, spec));
    }
    *entries = kept;
    let object = on_object.map(|o| clean(o.name()));
    let mut kept = Vec::with_capacity(server_entries.len());
    for (grantee, perm) in server_entries.drain(..) {
        if engine.auth.may_grant_server(c, perm, object.as_deref(), deny) {
            if is(&grantee, "sysadmin") {
                return Err(special());
            }
            if is(&grantee, "sa") || is(&grantee, &c.login) {
                continue;
            }
        }
        kept.push((grantee, perm));
    }
    *server_entries = kept;
    if entries.len() + server_entries.len() < total {
        out.push_info("Cannot grant, deny, or revoke permissions to sa, dbo, entity owner, information_schema, sys, or yourself.".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn exec_permission(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    action: PermissionAction,
    permissions: &[String],
    on_object: Option<&ObjectName>,
    principals: &[String],
    (with_grant_option, grant_option_for, cascade): (bool, bool, bool),
    columns: &[String],
    class: Option<&str>,
    as_principal: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = session.current_db.as_str();
    let verb = match action {
        PermissionAction::Grant => PermVerb::Grant { with_grant_option },
        PermissionAction::Deny => PermVerb::Deny { cascade },
        PermissionAction::Revoke => PermVerb::Revoke { cascade, grant_option_for },
    };
    let perms = permissions.iter().map(|p| Permission::from_str(p)).collect::<CasResult<Vec<_>>>()?;
    // escopo de servidor: permissao exclusiva de servidor, ou ON LOGIN::x / SERVER ROLE::x
    let server_target = matches!(class, Some("LOGIN") | Some("SERVER"));
    let server_scope = |perm: &Permission| (on_object.is_none() && perm.is_server_level()) || server_target;
    // os dois escopos são gravados em separado: a mistura é recusada antes de gravar qualquer um
    if perms.iter().any(server_scope) && !perms.iter().all(server_scope) {
        return Err(sql_err(4620, "All permissions in a grant/deny/revoke statement should be at the same scope (e.g., server or database)"));
    }
    let mut entries = Vec::new();
    let mut server_entries = Vec::new();
    for perm in perms {
        for grantee in principals {
            let grantee = clean(grantee);
            if server_scope(&perm) {
                if perm.is_new_in_024() {
                    return Err(not_compatible(perm));
                }
                server_entries.push((grantee, perm));
                continue;
            }
            let (pclass, object) = perm_spec_object(engine, session, class, on_object)?;
            let spec = PermSpec {
                class: pclass,
                object,
                columns: columns.to_vec(),
                permission: perm,
            };
            check_compatible(engine, db, &spec)?;
            entries.push((grantee, spec));
        }
    }
    // ponytail: com `AS principal` nada muda, porque a medida não cobre a cláusula.
    // No formato antigo do Raft, um nó 0.2.3 aplica a mesma entrada e grava a permissão: a regra nova divergiria os nós.
    if as_principal.is_none() && (!cassql_core::det::is_active() || cassql_core::det::is_raft_sql_v2()) {
        let deny = matches!(action, PermissionAction::Deny);
        skip_reserved_grantees(engine, c, db, deny, &mut entries, &mut server_entries, on_object, out)?;
    }
    if !server_entries.is_empty() {
        let obj = on_object.map(|o| clean(o.name()));
        let _locks = lock_server_if_authorized(engine, session, c)?;
        engine.auth.apply_server_permissions(c, &server_entries, obj.as_deref(), verb, as_principal)?;
    }
    if !entries.is_empty() {
        let owner = permission_owner(engine, db, &entries[0].1);
        // A 0.2.3 não lê o `security.json` com estas entradas: a marca vai antes da gravação e nunca é retirada.
        // Só para quem pode conceder, senão um usuário sem direito marcaria a pasta.
        let new_entry = |spec: &PermSpec| spec.permission.is_new_in_024() || spec.class.securable_prefix().is_some();
        if !matches!(action, PermissionAction::Revoke)
            && entries.iter().any(|(_, spec)| new_entry(spec))
            && entries.iter().all(|(_, spec)| engine.auth.may_grant_on(c, db, spec, owner))
        {
            engine.catalog.lock().unwrap().set_server_feature("permissions", true)?;
        }
        let _locks = if entries.iter().any(|(_, spec)| engine.auth.may_grant_on(c, db, spec, owner)) {
            let spec = &entries[0].1;
            let object = spec.object.as_deref().unwrap_or_default();
            let locks = crate::lock_objects(engine, session, &[permission_lock(db, spec.class, object)], |_| Vec::new())?;
            let (class, object_after_wait) = perm_spec_object(engine, session, class, on_object)?;
            if class != spec.class || object_after_wait != spec.object {
                return Err(sql_err(1222, "O alvo da permissão mudou durante a espera. Repita o comando."));
            }
            crate::log_permissions(engine, session.current_txn, db, spec.class, object)?;
            Some(locks)
        } else if !cassql_core::det::is_active() {
            // Sem trava não se aplica uma permissão que só passou a ser autorizada depois da conferência.
            return Err(cassql_auth::AuthManager::grant_denied(db, &entries[0].1));
        } else { None };
        let owner = permission_owner(engine, db, &entries[0].1);
        engine.auth.apply_permissions_on(c, db, &entries, verb, as_principal, owner)?;
    }
    out.message = format!("{:?} permission(s) updated.", action);
    Ok(())
}

// ============================================================================
// Funcoes de seguranca
// ============================================================================

fn s(v: &SqlValue) -> String {
    v.to_string_repr()
}

fn bool_val(b: Option<bool>) -> SqlValue {
    match b {
        Some(true) => SqlValue::I32(1),
        Some(false) => SqlValue::I32(0),
        None => SqlValue::Null,
    }
}

/// Funcoes de seguranca; `None` = nome nao tratado aqui.
pub(crate) fn function(
    engine: &Engine,
    session: &SessionState,
    name: &str,
    a: &[SqlValue],
) -> Option<CasResult<SqlValue>> {
    let c = caller(engine, session);
    let db = session.current_db.as_str();
    let arg = |i: usize| a.get(i).filter(|v| !v.is_null());
    Some(Ok(match name {
        "IS_SRVROLEMEMBER" => {
            let Some(role) = arg(0) else { return Some(Ok(SqlValue::Null)) };
            let login = arg(1).map(s).unwrap_or_else(|| c.login.clone());
            if arg(1).is_none() && c.as_user.is_some() && !clean(&s(role)).eq_ignore_ascii_case("public") {
                return Some(Ok(SqlValue::I32(0)));
            }
            bool_val(engine.auth.is_server_role_member(&clean(&s(role)), &clean(&login)))
        }
        "IS_MEMBER" => {
            let Some(role) = arg(0) else { return Some(Ok(SqlValue::Null)) };
            bool_val(engine.auth.is_db_role_member(&c, db, &clean(&s(role)), None))
        }
        "IS_ROLEMEMBER" => {
            let Some(role) = arg(0) else { return Some(Ok(SqlValue::Null)) };
            let member = arg(1).map(|v| clean(&s(v)));
            let who = member.or_else(|| engine.auth.current_db_user(&c, db));
            bool_val(engine.auth.is_db_role_member(&c, db, &clean(&s(role)), who.as_deref()))
        }
        "HAS_PERMS_BY_NAME" => return Some(has_perms_by_name(engine, session, &c, a)),
        "USER_NAME" => match arg(0) {
            None if a.is_empty() => SqlValue::String(
                engine.auth.current_db_user(&c, db).unwrap_or_else(|| "dbo".to_string()),
            ),
            None => SqlValue::Null,
            Some(id) => {
                let id = id.to_i64().unwrap_or(-1) as i32;
                engine
                    .auth
                    .database_principals_full(db)
                    .into_iter()
                    .find(|p| p.principal_id == id)
                    .map(|p| SqlValue::String(p.name))
                    .unwrap_or(SqlValue::Null)
            }
        },
        "USER_ID" | "DATABASE_PRINCIPAL_ID" => match arg(0) {
            None if a.is_empty() => {
                let u = engine.auth.current_db_user(&c, db).unwrap_or_else(|| "dbo".to_string());
                engine.auth.db_principal_id(db, &u).map(SqlValue::I32).unwrap_or(SqlValue::Null)
            }
            None => SqlValue::Null,
            Some(n) => engine
                .auth
                .db_principal_id(db, &clean(&s(n)))
                .map(SqlValue::I32)
                .unwrap_or(SqlValue::Null),
        },
        "SUSER_ID" => {
            let who = arg(0).map(|v| clean(&s(v))).unwrap_or_else(|| c.login.clone());
            engine.auth.login_principal_id(&who).map(SqlValue::I32).unwrap_or(SqlValue::Null)
        }
        "SUSER_NAME" => match arg(0) {
            None if a.is_empty() => SqlValue::String(c.login.clone()),
            None => SqlValue::Null,
            Some(id) => {
                let id = id.to_i64().unwrap_or(-1) as i32;
                engine
                    .auth
                    .list_logins()
                    .into_iter()
                    .find(|l| l.principal_id == id)
                    .map(|l| SqlValue::String(l.name))
                    .unwrap_or(SqlValue::Null)
            }
        },
        "SUSER_SNAME" => match arg(0) {
            None if a.is_empty() => SqlValue::String(c.login.clone()),
            None => SqlValue::Null,
            Some(SqlValue::Bytes(sid)) => engine
                .auth
                .login_by_sid(sid)
                .map(SqlValue::String)
                .unwrap_or(SqlValue::Null),
            Some(_) => SqlValue::Null,
        },
        "SUSER_SID" => {
            let who = arg(0).map(|v| clean(&s(v))).unwrap_or_else(|| c.login.clone());
            engine.auth.sid_of_login(&who).map(SqlValue::Bytes).unwrap_or(SqlValue::Null)
        }
        "ORIGINAL_LOGIN" => SqlValue::String(engine.auth.original_login(session.session_id, &c.login)),
        _ => return None,
    }))
}

fn has_perms_by_name(engine: &Engine, session: &SessionState, c: &Caller, a: &[SqlValue]) -> CasResult<SqlValue> {
    let perm_s = match a.get(2).filter(|v| !v.is_null()) {
        Some(p) => s(p),
        None => return Ok(SqlValue::Null),
    };
    let Ok(perm) = Permission::from_str(&perm_s) else {
        return Ok(SqlValue::Null);
    };
    let class = a.get(1).filter(|v| !v.is_null()).map(|v| s(v).to_ascii_uppercase());
    let secur = a.first().filter(|v| !v.is_null()).map(s);
    let sub = a.get(3).filter(|v| !v.is_null()).map(|v| s(v).to_ascii_lowercase());
    let cur_db = session.current_db.as_str();
    let ok = match class.as_deref() {
        None | Some("SERVER") if perm == Permission::ViewServerState && engine.ha_status_source().is_some() => view_server_state(engine, c),
        None | Some("SERVER") => engine.auth.has_server_permission(c, perm),
        Some("DATABASE") => {
            let d = secur.as_deref().map(clean).unwrap_or_else(|| cur_db.to_string());
            engine.auth.can(c, &d, None, None, perm, &[]) == Verdict::Allowed
        }
        Some("OBJECT") => {
            let Some(sec) = secur else { return Ok(SqlValue::Null) };
            let parts: Vec<String> = sec.split('.').map(clean).collect();
            let on = ObjectName::from_parts(parts);
            let Some(r) = resolve_table_or_view(engine, session, &on) else {
                return Ok(SqlValue::Null);
            };
            let cols: Vec<String> = sub.into_iter().collect();
            engine.auth.can(c, &r.db, Some(&r.schema), Some(&r.name), perm, &cols) == Verdict::Allowed
        }
        _ => return Ok(SqlValue::Null),
    };
    Ok(SqlValue::I32(ok as i32))
}

/// `fn_my_permissions(securable, class)` como tabela.
pub(crate) fn fn_my_permissions(
    engine: &Engine,
    session: &SessionState,
    args: &[SqlValue],
    alias: &str,
) -> CasResult<RelTable> {
    let c = caller(engine, session);
    let secur = args.first().filter(|v| !v.is_null()).map(s);
    let class = args
        .get(1)
        .filter(|v| !v.is_null())
        .map(|v| s(v).to_ascii_uppercase())
        .unwrap_or_else(|| "SERVER".to_string());
    let mut rows: Vec<Vec<SqlValue>> = Vec::new();
    let mut push = |ent: &str, sub: &str, permission: String| {
        rows.push(vec![
            SqlValue::String(ent.to_string()),
            SqlValue::String(sub.to_string()),
            SqlValue::String(permission),
        ]);
    };
    match class.as_str() {
        "DATABASE" => {
            let d = secur.as_deref().map(clean).unwrap_or_else(|| session.current_db.clone());
            for p in engine.auth.effective_permissions(&c, &d, None, None) {
                push("database", "", p.to_string());
            }
        }
        "SCHEMA" => {
            let schema = secur.as_deref().map(clean).unwrap_or_default();
            let db = &session.current_db;
            if engine.catalog.lock().unwrap().schema_exists(db, &schema) {
                for p in engine.auth.effective_permissions(&c, db, Some(&schema), None) {
                    push(&schema, "", p.to_string());
                    if p == Permission::Alter {
                        push(&schema, "", "CREATE SEQUENCE".into());
                    }
                }
            }
        }
        "OBJECT" => {
            let sec = secur.unwrap_or_default();
            let on = ObjectName::from_parts(sec.split('.').map(clean).collect());
            if let Some((r, _)) = resolve_dml(engine, session, &on) {
                let entity = format!("{}.{}", r.schema, r.name);
                for p in engine.auth.effective_permissions(&c, &r.db, Some(&r.schema), Some(&r.name)) {
                    push(&entity, "", p.to_string());
                }
                for p in [Permission::Select, Permission::Insert, Permission::Update, Permission::References] {
                    for column in engine.auth.permitted_columns(&c, (&r.db, &r.schema, &r.name), p, &r.cols) {
                        push(&entity, column, p.to_string());
                    }
                }
            }
        }
        _ => {
            for (p, _, _) in Permission::server_permissions() {
                if engine.auth.has_server_permission(&c, p) {
                    push("server", "", p.to_string());
                }
            }
        }
    }
    let cols = ["entity_name", "subentity_name", "permission_name"];
    let rs = ResultSet {
        columns: cols
            .iter()
            .map(|n| TypedColumn {
                name: n.to_string(),
                sql_type: SqlType::NVarChar { max: Some(128) },
                nullable: true,
            })
            .collect(),
        rows,
    };
    Ok(RelTable::from_result_set(rs, Some(alias.to_string())))
}

/// Nome do usuario de banco do chamador (CURRENT_USER / USER_NAME()).
pub(crate) fn user_name(engine: &Engine, session: &SessionState) -> String {
    let c = caller(engine, session);
    engine
        .auth
        .current_db_user(&c, &session.current_db)
        .unwrap_or_else(|| session.user_name.clone())
}

// ============================================================================
// Catalogos
// ============================================================================

fn col(name: &str, t: SqlType, nullable: bool) -> TypedColumn {
    TypedColumn {
        name: name.to_string(),
        sql_type: t,
        nullable,
    }
}

fn nv(n: usize) -> SqlType {
    SqlType::NVarChar { max: Some(n) }
}

fn text(v: &str) -> SqlValue {
    SqlValue::String(v.to_string())
}

fn state_cols(st: PermissionState) -> (&'static str, &'static str) {
    match st {
        PermissionState::Grant => ("G", "GRANT"),
        PermissionState::GrantWithGrantOption => ("W", "GRANT_WITH_GRANT_OPTION"),
        PermissionState::Deny => ("D", "DENY"),
        PermissionState::Revoke => ("R", "REVOKE"),
    }
}

/// Vistas de seguranca; `None` = nao e uma vista de seguranca.
pub(crate) fn view(engine: &Engine, session: &SessionState, db: &str, name: &str) -> Option<ResultSet> {
    match name {
        "server_permissions" | "database_permissions" => {
            let server = name == "server_permissions";
            let rows_in = if server {
                engine.auth.server_permission_rows()
            } else {
                engine.auth.database_permission_rows(db)
            };
            let columns = vec![
                col("class", SqlType::TinyInt, false),
                col("class_desc", nv(60), false),
                col("major_id", SqlType::Int, false),
                col("minor_id", SqlType::Int, false),
                col("grantee_principal_id", SqlType::Int, false),
                col("grantor_principal_id", SqlType::Int, false),
                col("type", SqlType::Char { len: 4 }, false),
                col("permission_name", nv(128), false),
                col("state", SqlType::Char { len: 1 }, false),
                col("state_desc", nv(60), false),
            ];
            let cat = engine.catalog.lock().unwrap();
            // Sobra de objeto, coluna ou schema que não existe mais não aparece.
            let exists = |class: PermClass, object: &str, column: Option<&String>| {
                let (schema, name) = object.split_once('.').unwrap_or(("dbo", object));
                match class {
                    PermClass::Object => cat.get_object_id(db, schema, name).is_some() && column.is_none_or(|column| {
                        cat.get_table_in_db(db, schema, name).is_none_or(|t| t.columns.iter().any(|c| c.name.eq_ignore_ascii_case(column)))
                    }),
                    PermClass::Schema => cat.schema_exists(db, object),
                    class if class.securable_prefix().is_some() => crate::securable_id(&cat, db, class, object).is_some(),
                    _ => true,
                }
            };
            let rows = rows_in
                .into_iter()
                .filter(|p| server || exists(p.class, p.object.as_deref().unwrap_or_default(), p.column.as_ref()))
                .map(|p| {
                    let grantor = if p.grantor_is_owner {
                        permission_owner_id(&cat, db, p.class, p.object.as_deref().unwrap_or_default())
                    } else {
                        p.grantor_id
                    };
                    let (class, cdesc, major, minor): (i8, &str, i32, i32) = if server {
                        match &p.object {
                            Some(o) => {
                                let id = engine.auth.login_principal_id(o).unwrap_or(0);
                                (101, "SERVER_PRINCIPAL", id, 0)
                            }
                            None => (100, "SERVER", 0, 0),
                        }
                    } else {
                        match p.class {
                            PermClass::Database => (0, "DATABASE", 0, 0),
                            PermClass::Object => {
                                let o = p.object.clone().unwrap_or_default();
                                let (sc, nm) = o.split_once('.').unwrap_or(("dbo", o.as_str()));
                                let oid = cat.get_object_id(db, sc, nm).unwrap_or(0);
                                let minor = p
                                    .column
                                    .as_ref()
                                    .and_then(|cn| {
                                        cat.get_table_in_db(db, sc, nm).and_then(|t| {
                                            t.columns
                                                .iter()
                                                .position(|x| x.name.eq_ignore_ascii_case(cn))
                                                .map(|i| i as i32 + 1)
                                        })
                                    })
                                    .unwrap_or(0);
                                (1, "OBJECT_OR_COLUMN", oid, minor)
                            }
                            PermClass::Schema => {
                                let id = cat
                                    .get_schema(db, p.object.as_deref().unwrap_or("dbo"))
                                    .map(|s| s.schema_id)
                                    .unwrap_or(1);
                                (3, "SCHEMA", id, 0)
                            }
                            PermClass::User | PermClass::Role => {
                                let id = engine
                                    .auth
                                    .db_principal_id(db, p.object.as_deref().unwrap_or(""))
                                    .unwrap_or(0);
                                (4, "DATABASE_PRINCIPAL", id, 0)
                            }
                            PermClass::Service | PermClass::Assembly | PermClass::Contract | PermClass::MessageType | PermClass::Type => {
                                let id = crate::securable_id(&cat, db, p.class, p.object.as_deref().unwrap_or_default());
                                (p.class.code() as i8, p.class.desc(), id.unwrap_or(0), 0)
                            }
                        }
                    };
                    let (st, std) = state_cols(p.state);
                    vec![
                        SqlValue::I8(class),
                        text(cdesc),
                        SqlValue::I32(major),
                        SqlValue::I32(minor),
                        SqlValue::I32(p.grantee_id),
                        SqlValue::I32(grantor),
                        text(p.permission.type_code(server)),
                        text(&p.permission.to_string()),
                        text(st),
                        text(std),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "server_role_members" => {
            let rows = engine
                .auth
                .server_role_member_rows()
                .into_iter()
                .map(|(r, m)| vec![SqlValue::I32(r), SqlValue::I32(m)])
                .collect();
            Some(ResultSet {
                columns: vec![
                    col("role_principal_id", SqlType::Int, false),
                    col("member_principal_id", SqlType::Int, false),
                ],
                rows,
            })
        }
        "database_role_members" => {
            let rows = engine
                .auth
                .database_role_member_rows(db)
                .into_iter()
                .map(|(r, m)| vec![SqlValue::I32(r), SqlValue::I32(m)])
                .collect();
            Some(ResultSet {
                columns: vec![
                    col("role_principal_id", SqlType::Int, false),
                    col("member_principal_id", SqlType::Int, false),
                ],
                rows,
            })
        }
        "server_principals" | "sql_logins" => {
            let sql_only = name == "sql_logins";
            let mut columns = vec![
                col("name", nv(128), false),
                col("principal_id", SqlType::Int, false),
                col("sid", SqlType::VarBinary { max: Some(85) }, true),
                col("type", SqlType::Char { len: 1 }, false),
                col("type_desc", nv(60), false),
                col("is_disabled", SqlType::Bit, true),
                col("create_date", SqlType::DateTime, false),
                col("modify_date", SqlType::DateTime, false),
                col("default_database_name", nv(128), true),
                col("default_language_name", nv(128), true),
                col("credential_id", SqlType::Int, true),
                col("owning_principal_id", SqlType::Int, true),
            ];
            if sql_only {
                columns.push(col("is_policy_checked", SqlType::Bit, true));
                columns.push(col("is_expiration_checked", SqlType::Bit, true));
                columns.push(col("password_hash", SqlType::VarBinary { max: Some(256) }, true));
            } else {
                columns.push(col("is_fixed_role", SqlType::Bit, false));
            }
            let mut rows: Vec<Vec<SqlValue>> = Vec::new();
            for l in engine.auth.list_logins().into_iter().filter(|l| !sql_only || (!l.windows_login && !l.entra_login)) {
                let (principal_type, type_desc) = if l.entra_login { ("E", "EXTERNAL_LOGIN") }
                    else if l.windows_login { ("U", "WINDOWS_LOGIN") } else { ("S", "SQL_LOGIN") };
                let mut r = vec![
                    text(&l.name),
                    SqlValue::I32(l.principal_id),
                    SqlValue::Bytes(l.sid.clone()),
                    text(principal_type),
                    text(type_desc),
                    SqlValue::Bool(l.is_disabled),
                    SqlValue::datetime_micros(l.created_at.timestamp_micros()),
                    SqlValue::datetime_micros(l.modified_at.timestamp_micros()),
                    text(&l.default_database),
                    text("us_english"),
                    SqlValue::Null,
                    SqlValue::Null,
                ];
                if sql_only {
                    r.push(SqlValue::Bool(l.check_policy));
                    r.push(SqlValue::Bool(l.check_expiration));
                    r.push(SqlValue::Null);
                } else {
                    r.push(SqlValue::Bool(false));
                }
                rows.push(r);
            }
            if !sql_only {
                let sp = engine.auth.sys_server_principals();
                for p in sp.into_iter().filter(|p| p.principal_type == "R") {
                    rows.push(vec![
                        text(&p.name),
                        SqlValue::I32(p.principal_id),
                        SqlValue::Bytes(vec![p.principal_id as u8]),
                        text("R"),
                        text("SERVER_ROLE"),
                        SqlValue::Bool(false),
                        SqlValue::datetime_micros(p.create_date.timestamp_micros()),
                        SqlValue::datetime_micros(p.modify_date.timestamp_micros()),
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::Null,
                        SqlValue::I32(1),
                        SqlValue::Bool(p.name != "public"),
                    ]);
                }
                rows.sort_by_key(|r| match &r[1] {
                    SqlValue::I32(i) => *i,
                    _ => 0,
                });
            }
            Some(ResultSet { columns, rows })
        }
        "database_principals" => {
            let columns = vec![
                col("name", nv(128), false),
                col("principal_id", SqlType::Int, false),
                col("type", SqlType::Char { len: 1 }, false),
                col("type_desc", nv(60), true),
                col("default_schema_name", nv(128), true),
                col("create_date", SqlType::DateTime, false),
                col("modify_date", SqlType::DateTime, false),
                col("owning_principal_id", SqlType::Int, true),
                col("sid", SqlType::VarBinary { max: Some(85) }, true),
                col("is_fixed_role", SqlType::Bit, false),
                col("authentication_type", SqlType::Int, false),
                col("authentication_type_desc", nv(60), true),
                col("default_language_name", nv(128), true),
                col("default_language_lcid", SqlType::Int, true),
                col("allow_encrypted_value_modifications", SqlType::Bit, false),
            ];
            let rows = engine
                .auth
                .database_principals_full(db)
                .into_iter()
                .map(|p| {
                    let is_role = p.type_code == "R";
                    vec![
                        text(&p.name),
                        SqlValue::I32(p.principal_id),
                        text(p.type_code),
                        text(p.type_desc),
                        p.default_schema.map(SqlValue::String).unwrap_or(SqlValue::Null),
                        SqlValue::datetime_micros(p.created_at.timestamp_micros()),
                        SqlValue::datetime_micros(p.modified_at.timestamp_micros()),
                        p.owning_principal_id.map(SqlValue::I32).unwrap_or(SqlValue::Null),
                        p.sid.map(SqlValue::Bytes).unwrap_or(SqlValue::Null),
                        SqlValue::Bool(p.fixed),
                        SqlValue::I32(if is_role { 0 } else if p.type_code == "U" { 3 } else if p.has_login { 1 } else { 0 }),
                        text(if is_role { "NONE" } else if p.type_code == "U" { "WINDOWS" } else if p.has_login { "INSTANCE" } else { "NONE" }),
                        if is_role { SqlValue::Null } else { text("us_english") },
                        if is_role { SqlValue::Null } else { SqlValue::I32(1033) },
                        SqlValue::Bool(false),
                    ]
                })
                .collect();
            Some(ResultSet { columns, rows })
        }
        "symmetric_keys" => {
            let k = keys(engine).ok()?;
            let rows = k
                .list_symmetric_keys(db)
                .into_iter()
                .enumerate()
                .map(|(i, n)| vec![text(&n), SqlValue::I32(1), SqlValue::I32(256 + i as i32), SqlValue::I32(256), text("AES_256")])
                .collect();
            Some(ResultSet {
                columns: vec![
                    col("name", nv(128), false),
                    col("principal_id", SqlType::Int, true),
                    col("symmetric_key_id", SqlType::Int, false),
                    col("key_length", SqlType::Int, false),
                    col("algorithm_desc", nv(60), true),
                ],
                rows,
            })
        }
        "certificates" => {
            let k = keys(engine).ok()?;
            let rows = k
                .list_certificates(db)
                .into_iter()
                .enumerate()
                .map(|(i, c)| vec![text(&c.name), SqlValue::I32(256 + i as i32), SqlValue::I32(1), text(&c.subject)])
                .collect();
            Some(ResultSet {
                columns: vec![
                    col("name", nv(128), false),
                    col("certificate_id", SqlType::Int, false),
                    col("principal_id", SqlType::Int, true),
                    col("subject", nv(4000), true),
                ],
                rows,
            })
        }
        "login_token" | "user_token" => {
            let c = caller(engine, session);
            let server = name == "login_token";
            let columns = vec![
                col("principal_id", SqlType::Int, true),
                col("sid", SqlType::VarBinary { max: Some(85) }, true),
                col("name", nv(128), false),
                col("type", nv(60), true),
                col("usage", nv(60), true),
            ];
            let mut rows = Vec::new();
            if server {
                if let Some(l) = engine.auth.get_login(&c.login) {
                    rows.push(vec![
                        SqlValue::I32(l.principal_id),
                        SqlValue::Bytes(l.sid.clone()),
                        text(&l.name),
                        text("SQL LOGIN"),
                        text("GRANT OR DENY"),
                    ]);
                    for r in engine.auth.server_roles_of(&c.login) {
                        let id = engine
                            .auth
                            .server_role_ids()
                            .into_iter()
                            .find(|(n, _)| n.eq_ignore_ascii_case(&r))
                            .map(|(_, i)| i)
                            .unwrap_or(2);
                        rows.push(vec![
                            SqlValue::I32(id),
                            SqlValue::Bytes(vec![id as u8]),
                            text(&r),
                            text("SERVER ROLE"),
                            text("GRANT OR DENY"),
                        ]);
                    }
                }
            } else {
                let u = engine.auth.current_db_user(&c, db).unwrap_or_else(|| "dbo".to_string());
                let id = engine.auth.db_principal_id(db, &u).unwrap_or(1);
                rows.push(vec![
                    SqlValue::I32(id),
                    SqlValue::Bytes(vec![id as u8]),
                    text(&u),
                    text("SQL USER"),
                    text("GRANT OR DENY"),
                ]);
                for r in engine.auth.db_roles_of(&c, db) {
                    let rid = engine.auth.db_principal_id(db, &r).unwrap_or(0);
                    rows.push(vec![
                        SqlValue::I32(rid),
                        SqlValue::Bytes(vec![rid as u8]),
                        text(&r),
                        text("ROLE"),
                        text("GRANT OR DENY"),
                    ]);
                }
            }
            Some(ResultSet { columns, rows })
        }
        _ => None,
    }
}

// ============================================================================
// Criptografia (MASTER KEY, CERTIFICATE, SYMMETRIC KEY, ENCRYPTBYKEY...)
// ============================================================================

use cassql_crypto::KeyHierarchy;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// ponytail: o `KeyHierarchy` e aberto sob demanda por diretorio de dados (a struct `Engine` pertence ao RT).
fn keys(engine: &Engine) -> CasResult<Arc<KeyHierarchy>> {
    static K: OnceLock<Mutex<HashMap<std::path::PathBuf, Arc<KeyHierarchy>>>> = OnceLock::new();
    let mut m = K.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(k) = m.get(&engine.data_dir) {
        return Ok(k.clone());
    }
    // `sys.certificates` e `sys.symmetric_keys` saem vazias quando as chaves não abrem: o motivo precisa estar no log.
    let k = Arc::new(KeyHierarchy::open(&engine.data_dir, None)
        .inspect_err(|error| tracing::error!(%error, "As chaves de criptografia do servidor não abriram"))?);
    m.insert(engine.data_dir.clone(), k.clone());
    Ok(k)
}

/// Antes de um banco passar a existir em `name`: chaves que sobraram nesse nome são de outro, e o novo não pode herdá-las. Se elas não
/// abrem para sair do caminho, o comando falha aqui, sem ter mudado nada.
pub(crate) fn check_new_name(engine: &Engine, cat: &cassql_catalog::CatalogManager, name: &str) -> CasResult<()> {
    if !cat.database_exists(name) && KeyHierarchy::has_database_keys(&engine.data_dir, &[name])? {
        keys(engine)?;
    }
    Ok(())
}

/// Banco renomeado (`old`) ou criado (`None`): leva as chaves junto e tira do caminho as que sobraram no nome novo.
pub(crate) fn move_database_keys(engine: &Engine, old: Option<&str>, new: &str, security: cassql_auth::SecurityRename) -> CasResult<()> {
    // Banco sem chaves não depende dos arquivos delas; abrir a hierarquia só para isso os criaria.
    if !KeyHierarchy::has_database_keys(&engine.data_dir, &[old.unwrap_or_default(), new])? {
        return Ok(());
    }
    use cassql_auth::SecurityRename::{Adopted, Original};
    keys(engine)?.move_database_keys(old.unwrap_or_default(), new, security == Adopted, security == Original)?;
    let gone = |db: &str| db.eq_ignore_ascii_case(new) || old.is_some_and(|old| db.eq_ignore_ascii_case(old));
    open_keys().lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, db, _)| !gone(db));
    Ok(())
}

/// Chaves simetricas abertas por sessao: `(spid, banco, nome)`.
fn open_keys() -> &'static Mutex<std::collections::HashSet<(u16, String, String)>> {
    static O: OnceLock<Mutex<std::collections::HashSet<(u16, String, String)>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// `ALTER DATABASE x SET ENCRYPTION ...` (acao chega como texto): `Some(false)` só para `OFF`; `ON`, `SUSPEND`, `RESUME` e o que
/// não for reconhecido dão `Some(true)`, para nada responder sucesso sem cifrar. `None`: outra opção.
pub(crate) fn tde_action(action: &str) -> Option<bool> {
    let up = action.to_ascii_uppercase();
    let mut w = up.split_whitespace();
    if w.next() != Some("SET") || !w.any(|t| t == "ENCRYPTION") {
        return None;
    }
    Some(w.find(|t| !matches!(*t, "EQ" | "=")) != Some("OFF"))
}

/// Fecha as chaves simetricas abertas pela sessao.
pub(crate) fn end_session(spid: u16) {
    open_keys().lock().unwrap_or_else(|e| e.into_inner()).retain(|(sp, _, _)| *sp != spid);
}

fn word<'a>(words: &'a [String], after: &str) -> Option<&'a str> {
    words
        .iter()
        .position(|w| w.eq_ignore_ascii_case(after))
        .and_then(|i| words.get(i + 1))
        .map(|s| s.trim_start_matches('\''))
}

const NEED_MK: &str = "Please create a master key in the database or open the master key in the session before performing this operation.";

/// `<verb> MASTER KEY | CERTIFICATE | SYMMETRIC KEY | ASYMMETRIC KEY`.
pub(crate) fn exec_crypto(
    engine: &Engine,
    session: &SessionState,
    verb: &str,
    kind: &str,
    name: &str,
    words: &[String],
    out: &mut ExecResult,
) -> CasResult<()> {
    let c = caller(engine, session);
    let db = session.current_db.clone();
    if !(verb == "CLOSE" && kind == "ALL SYMMETRIC KEYS") && !engine.auth.is_dbo(&c, &db) {
        return Err(no_perm());
    }
    if matches!(verb, "CREATE" | "ALTER" | "DROP") {
        crate::ensure_session_can_write(engine, session)?;
    }
    let k = keys(engine)?;
    let open_err = || sql_err(15313, "The key is not encrypted using the specified decryptor.");
    match (verb, kind) {
        ("CREATE", "MASTER KEY") => {
            let pw = word(words, "PASSWORD")
                .ok_or_else(|| sql_err(102, "Incorrect syntax: CREATE MASTER KEY requires ENCRYPTION BY PASSWORD."))?;
            if pw.len() < 8 {
                return Err(sql_err(
                    15118,
                    "Password validation failed. The password does not meet Windows policy requirements because it is too short.",
                ));
            }
            k.create_database_master_key(&db, pw).map_err(|e| match e {
                CasError::Invalid(_) => sql_err(
                    15578,
                    "There is already a master key in the database. Please drop it before performing this statement.",
                ),
                o => o,
            })?;
            let _ = k.add_smk_encryption_to_dmk(&db);
            out.message = "Master key created.".into();
        }
        ("OPEN", "MASTER KEY") => {
            let pw = word(words, "PASSWORD")
                .ok_or_else(|| sql_err(102, "Incorrect syntax: OPEN MASTER KEY requires DECRYPTION BY PASSWORD."))?;
            k.open_database_master_key(&db, pw).map_err(|_| open_err())?;
        }
        ("CLOSE", "MASTER KEY") => k.close_database_master_key(&db)?,
        ("ALTER", "MASTER KEY") => {
            if words.iter().any(|w| w.eq_ignore_ascii_case("SERVICE")) && words.iter().any(|w| w.eq_ignore_ascii_case("ADD")) {
                if !k.is_database_master_key_open(&db) {
                    k.open_database_master_key_by_smk(&db).map_err(|_| sql_err(15581, NEED_MK))?;
                }
                k.add_smk_encryption_to_dmk(&db)?;
            }
        }
        ("DROP", "MASTER KEY") => {
            k.drop_database_master_key(&db).map_err(|e| match e {
                CasError::NotFound(_) => sql_err(15581, NEED_MK),
                CasError::Invalid(m) => sql_err(15580, m),
                o => o,
            })?;
            out.message = "Master key dropped.".into();
        }
        ("CREATE", "CERTIFICATE") => {
            let subject = word(words, "SUBJECT").unwrap_or(name).to_string();
            // ponytail: certificado = material aleatorio (sem X.509 real); registra metadados e protege a chave privada.
            let mut pubk = vec![0u8; 32];
            let mut privk = vec![0u8; 32];
            cassql_core::det::fill_bytes(&mut pubk);
            cassql_core::det::fill_bytes(&mut privk);
            k.create_certificate(&db, name, &subject, &pubk, &privk, 365).map_err(|e| match e {
                CasError::Invalid(m) if m.contains("already exists") => {
                    sql_err(15291, format!("A certificate with name '{}' already exists.", name))
                }
                CasError::Permission(_) | CasError::NotFound(_) => sql_err(15581, NEED_MK),
                o => o,
            })?;
            out.message = "Certificate created.".into();
        }
        ("DROP", "CERTIFICATE") => {
            k.drop_certificate(&db, name)
                .map_err(|_| sql_err(15151, cannot_find("certificate", name, "drop")))?;
        }
        ("CREATE", "SYMMETRIC KEY") => {
            k.create_symmetric_key(&db, name).map_err(|e| match e {
                CasError::Invalid(m) if m.contains("already exists") => {
                    sql_err(15282, format!("A key with name '{}' already exists in the current database.", name))
                }
                CasError::Permission(_) | CasError::NotFound(_) => sql_err(15581, NEED_MK),
                o => o,
            })?;
            out.message = "Symmetric key created.".into();
        }
        ("DROP", "SYMMETRIC KEY") => {
            k.drop_symmetric_key(&db, name)
                .map_err(|_| sql_err(15151, cannot_find("symmetric key", name, "drop")))?;
            open_keys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(_, d, n)| !(d.eq_ignore_ascii_case(&db) && n.eq_ignore_ascii_case(name)));
        }
        ("OPEN", "SYMMETRIC KEY") => {
            if !k.list_symmetric_keys(&db).iter().any(|n| n.eq_ignore_ascii_case(name)) {
                return Err(sql_err(15151, cannot_find("symmetric key", name, "open")));
            }
            if !k.is_database_master_key_open(&db) {
                if let Some(pw) = word(words, "PASSWORD") {
                    k.open_database_master_key(&db, pw).map_err(|_| open_err())?;
                } else {
                    k.open_database_master_key_by_smk(&db).map_err(|_| sql_err(15581, NEED_MK))?;
                }
            }
            open_keys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert((session.session_id, db.to_ascii_lowercase(), name.to_ascii_lowercase()));
        }
        ("CLOSE", "SYMMETRIC KEY") => {
            let removed = open_keys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(session.session_id, db.to_ascii_lowercase(), name.to_ascii_lowercase()));
            if !removed {
                return Err(sql_err(15315, format!("Cannot close the key '{}' because it is not open.", name)));
            }
        }
        ("CLOSE", "ALL SYMMETRIC KEYS") => {
            open_keys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(sid, _, _)| *sid != session.session_id);
            out.message = "All symmetric keys closed.".into();
        }
        _ => {
            // ponytail: ASYMMETRIC KEY e ALTER CERTIFICATE/SYMMETRIC KEY aceitos sem efeito.
        }
    }
    Ok(())
}

fn bytes_of(v: &SqlValue) -> Vec<u8> {
    match v {
        SqlValue::Bytes(b) => b.clone(),
        other => other.to_string_repr().into_bytes(),
    }
}

/// Funcoes de criptografia (`ENCRYPTBYKEY`, `DECRYPTBYKEY`, `ENCRYPTBYPASSPHRASE`, `DECRYPTBYPASSPHRASE`, `KEY_ID`).
pub(crate) fn crypto_function(
    engine: &Engine,
    session: &SessionState,
    name: &str,
    a: &[SqlValue],
) -> Option<CasResult<SqlValue>> {
    let db = session.current_db.as_str();
    let arg = |i: usize| a.get(i).filter(|v| !v.is_null());
    let r: CasResult<SqlValue> = (|| match name {
        "ENCRYPTBYPASSPHRASE" => {
            let (Some(pw), Some(plain)) = (arg(0), arg(1)) else { return Ok(SqlValue::Null) };
            Ok(SqlValue::Bytes(cassql_crypto::BackupCrypto::encrypt_with_passphrase(&bytes_of(plain), &s(pw))?))
        }
        "DECRYPTBYPASSPHRASE" => {
            let (Some(pw), Some(cipher)) = (arg(0), arg(1)) else { return Ok(SqlValue::Null) };
            Ok(cassql_crypto::BackupCrypto::decrypt_with_passphrase(&bytes_of(cipher), &s(pw))
                .map(SqlValue::Bytes)
                .unwrap_or(SqlValue::Null))
        }
        // ponytail: KEY_GUID devolve o proprio nome da chave (existente), que ENCRYPTBYKEY aceita; sem GUID real.
        "KEY_GUID" => {
            let Some(n) = arg(0) else { return Ok(SqlValue::Null) };
            let n = s(n);
            Ok(keys(engine)?
                .list_symmetric_keys(db)
                .into_iter()
                .find(|x| x.eq_ignore_ascii_case(&n))
                .map(SqlValue::String)
                .unwrap_or(SqlValue::Null))
        }
        // SQL Server devolve NULL (sem erro) quando a chave nao existe ou nao esta aberta.
        "ENCRYPTBYKEY" => {
            let (Some(kid), Some(plain)) = (arg(0), arg(1)) else { return Ok(SqlValue::Null) };
            let Ok(key) = sym_key_name(session, kid) else { return Ok(SqlValue::Null) };
            Ok(SqlValue::Bytes(keys(engine)?.encrypt_with_symmetric_key(db, &key, &bytes_of(plain), None)?))
        }
        "DECRYPTBYKEY" => {
            let Some(cipher) = arg(0) else { return Ok(SqlValue::Null) };
            // SQL Server acha a chave pelo GUID embutido; aqui tenta cada chave aberta na sessao.
            let names: Vec<String> = open_keys()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(sp, d, _)| *sp == session.session_id && d.eq_ignore_ascii_case(db))
                .map(|(_, _, n)| n.clone())
                .collect();
            let k = keys(engine)?;
            for n in names {
                if let Ok(p) = k.decrypt_with_symmetric_key(db, &n, &bytes_of(cipher), None) {
                    return Ok(SqlValue::Bytes(p));
                }
            }
            Ok(SqlValue::Null)
        }
        "KEY_ID" => {
            let Some(n) = arg(0) else { return Ok(SqlValue::Null) };
            let n = s(n);
            Ok(keys(engine)?
                .list_symmetric_keys(db)
                .iter()
                .position(|x| x.eq_ignore_ascii_case(&n))
                .map(|i| SqlValue::I32(256 + i as i32))
                .unwrap_or(SqlValue::Null))
        }
        _ => Err(CasError::NotImplemented("__no__".into())),
    })();
    match r {
        Err(CasError::NotImplemented(m)) if m == "__no__" => None,
        other => Some(other),
    }
}

/// `ENCRYPTBYKEY(KEY_GUID('k'), ...)`: aceita o nome da chave aberta ou usa a primeira aberta na sessao.
fn sym_key_name(session: &SessionState, kid: &SqlValue) -> CasResult<String> {
    let want = s(kid);
    let guard = open_keys().lock().unwrap_or_else(|e| e.into_inner());
    let mine: Vec<&(u16, String, String)> = guard
        .iter()
        .filter(|(sp, d, _)| *sp == session.session_id && d.eq_ignore_ascii_case(&session.current_db))
        .collect();
    if let Some((_, _, n)) = mine.iter().find(|(_, _, n)| n.eq_ignore_ascii_case(&want)) {
        return Ok(n.clone());
    }
    if let Some((_, _, n)) = mine.first() {
        return Ok(n.clone());
    }
    Err(sql_err(15581, NEED_MK))
}

// ============================================================================
// Procedures de sistema de seguranca
// ============================================================================

fn param<'a>(params: &'a [(Option<String>, SqlValue, bool)], idx: usize, names: &[&str]) -> Option<&'a SqlValue> {
    for (n, v, _) in params {
        if let Some(n) = n {
            let k = n.trim_start_matches('@').to_ascii_lowercase();
            if names.iter().any(|x| *x == k) {
                return Some(v);
            }
        }
    }
    params
        .get(idx)
        .filter(|(n, _, _)| n.is_none())
        .map(|(_, v, _)| v)
}

fn ok_status() -> ExecResult {
    ExecResult {
        return_status: Some(0),
        ..Default::default()
    }
}

fn rows_result(cols: &[(&str, SqlType)], rows: Vec<Vec<SqlValue>>) -> ExecResult {
    let mut r = ExecResult::default();
    r.push_result_set(ResultSet {
        columns: cols
            .iter()
            .map(|(n, t)| TypedColumn {
                name: n.to_string(),
                sql_type: t.clone(),
                nullable: true,
            })
            .collect(),
        rows,
    });
    r.return_status = Some(0);
    r
}

/// Procedures de sistema de seguranca; `None` = nao tratada aqui.
pub(crate) fn system_proc(
    engine: &Engine,
    session: &mut SessionState,
    short: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> Option<CasResult<ExecResult>> {
    let known = matches!(
        short,
        "sp_addsrvrolemember" | "sp_dropsrvrolemember" | "sp_addrolemember" | "sp_droprolemember"
            | "sp_addrole" | "sp_droprole" | "sp_adduser" | "sp_grantdbaccess" | "sp_revokedbaccess"
            | "sp_dropuser" | "sp_defaultdb" | "sp_addlogin" | "sp_droplogin" | "sp_password"
            | "sp_change_users_login" | "sp_helpuser" | "sp_helprole" | "sp_helpsrvrole"
            | "sp_helprolemember" | "sp_helpsrvrolemember" | "sp_helplogins" | "sp_configure" | "sp_changedbowner"
    );
    if !known {
        return None;
    }
    let c = caller(engine, session);
    let db = session.current_db.clone();
    let get = |i: usize, names: &[&str]| param(params, i, names).filter(|v| !v.is_null()).map(|v| clean(&s(v)));
    let need = |v: Option<String>, n: &str| v.ok_or_else(|| sql_err(201, format!("Procedure expects parameter '@{}', which was not supplied.", n)));
    let run = || -> CasResult<ExecResult> {
        if matches!(short,
            "sp_addsrvrolemember" | "sp_dropsrvrolemember" | "sp_addrolemember" | "sp_droprolemember"
            | "sp_addrole" | "sp_droprole" | "sp_adduser" | "sp_grantdbaccess" | "sp_revokedbaccess"
            | "sp_dropuser" | "sp_defaultdb" | "sp_addlogin" | "sp_droplogin" | "sp_password" | "sp_changedbowner"
        ) {
            cassql_core::det::ensure_writable()?;
        }
        // Usuário e papel ficam no banco atual; login e papel de servidor, não.
        if matches!(short, "sp_addrolemember" | "sp_droprolemember" | "sp_addrole" | "sp_droprole" | "sp_adduser" | "sp_grantdbaccess" | "sp_revokedbaccess" | "sp_dropuser") {
            crate::check_writable(engine, session, &db)?;
        }
        let writable_db = || {
            crate::ensure_session_can_write(engine, session)?;
            crate::settle_aborts(engine, &mut engine.catalog.lock().unwrap())
        };
        match short {
            "sp_configure" => {
                if !engine.auth.has_server_permission(&c, Permission::AlterSettings)
                    && params.iter().any(|(_, v, _)| !v.is_null())
                {
                    return Err(no_perm());
                }
                Err(CasError::NotImplemented("__fallthrough__".into()))
            }
            "sp_addsrvrolemember" | "sp_dropsrvrolemember" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                let role = need(get(1, &["rolename"]), "rolename")?;
                crate::ensure_session_can_write(engine, session)?;
                let _locks = lock_server_if_authorized(engine, session, &c)?;
                engine
                    .auth
                    .add_server_role_member_ex(&c, &role, &login, short == "sp_addsrvrolemember")?;
                Ok(ok_status())
            }
            "sp_addrolemember" | "sp_droprolemember" => {
                let role = need(get(0, &["rolename"]), "rolename")?;
                let member = need(get(1, &["membername"]), "membername")?;
                let _locks = lock_db_principals(engine, session, &db)?;
                check_alter_role(engine, session, &c, &db, &role, true)?;
                crate::ensure_session_can_write(engine, session)?;
                log_db_principals(engine, session, &db)?;
                if short == "sp_addrolemember" {
                    engine.auth.add_role_member_ex(&db, &role, &member)?;
                } else {
                    engine.auth.drop_role_member_ex(&db, &role, &member)?;
                }
                Ok(ok_status())
            }
            "sp_changedbowner" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                crate::ensure_session_can_write(engine, session)?;
                change_database_owner(engine, session, &c, &db, &login)?;
                Ok(ok_status())
            }
            "sp_addrole" => {
                let role = need(get(0, &["rolename"]), "rolename")?;
                let _locks = lock_db_principals(engine, session, &db)?;
                if !engine.auth.can_manage_principals(&c, &db, false) {
                    return Err(no_perm());
                }
                crate::ensure_session_can_write(engine, session)?;
                log_db_principals(engine, session, &db)?;
                engine.auth.create_role(&db, &role)?;
                Ok(ok_status())
            }
            "sp_droprole" => {
                let role = need(get(0, &["rolename"]), "rolename")?;
                writable_db()?;
                drop_role(engine, session, &c, &db, &role, false)?;
                Ok(ok_status())
            }
            "sp_adduser" | "sp_grantdbaccess" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                let user = get(1, &["name_in_db"]).unwrap_or_else(|| login.clone());
                let _locks = lock_db_principals(engine, session, &db)?;
                if !engine.auth.can_manage_principals(&c, &db, true) {
                    return Err(no_perm());
                }
                let role = get(2, &["grpname"]).filter(|_| short == "sp_adduser");
                if let Some(g) = &role {
                    check_alter_role(engine, session, &c, &db, g, true).map_err(|_| no_perm())?;
                }
                crate::ensure_session_can_write(engine, session)?;
                log_db_principals(engine, session, &db)?;
                engine.auth.create_user_ex(&db, &user, &login, None)?;
                if let Some(g) = role {
                    engine.auth.add_role_member_ex(&db, &g, &user)?;
                }
                Ok(ok_status())
            }
            "sp_revokedbaccess" | "sp_dropuser" => {
                let user = need(get(0, &["name_in_db", "name_in_db "]), "name_in_db")?;
                writable_db()?;
                drop_user(engine, session, &c, &db, &user, false)?;
                Ok(ok_status())
            }
            "sp_addlogin" => {
                let check = || engine.auth.can_manage_logins(&c).then_some(()).ok_or_else(no_perm);
                check()?;
                let login = need(get(0, &["loginame"]), "loginame")?;
                let pw = param(params, 1, &["passwd"]).map(s).unwrap_or_default();
                let defdb = get(2, &["defdb"]);
                crate::ensure_session_can_write(engine, session)?;
                let _locks = lock_server(engine, session, None, None)?;
                check()?;
                engine.auth.create_login_ex(&login, &pw, defdb.as_deref(), false, false, false)?;
                Ok(ok_status())
            }
            "sp_droplogin" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                let check = || {
                    if !engine.auth.can_manage_logins(&c) {
                        return Err(sql_err(15151, cannot_find("login", &login, "drop")));
                    }
                    ensure_not_logged_in(engine, &login)
                };
                check()?;
                crate::ensure_session_can_write(engine, session)?;
                let _locks = lock_server(engine, session, Some(&login), None)?;
                check()?;
                engine.auth.drop_login_ex(&login)?;
                Ok(ok_status())
            }
            "sp_defaultdb" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                let defdb = need(get(1, &["defdb"]), "defdb")?;
                let check = || (engine.auth.can_manage_logins(&c) || is_own_login(&c, &login)).then_some(())
                    .ok_or_else(|| sql_err(15151, cannot_find("login", &login, "alter")));
                check()?;
                let o = LoginOpts { default_db: Some(defdb), ..Default::default() };
                crate::ensure_session_can_write(engine, session)?;
                let _locks = lock_server(engine, session, Some(&login), None)?;
                check()?;
                engine.auth.alter_login(&login, &o, false)?;
                Ok(ok_status())
            }
            "sp_password" => {
                let old = param(params, 0, &["old"]).filter(|v| !v.is_null()).map(s);
                let new = need(param(params, 1, &["new"]).filter(|v| !v.is_null()).map(s), "new")?;
                let login = get(2, &["loginame"]).unwrap_or_else(|| c.login.clone());
                let check = || {
                    let manage = engine.auth.can_manage_logins(&c);
                    if !manage && !is_own_login(&c, &login) {
                        return Err(sql_err(15151, cannot_find("login", &login, "alter")));
                    }
                    Ok(manage)
                };
                check()?;
                let o = LoginOpts { password: Some(new), old_password: old, ..Default::default() };
                crate::ensure_session_can_write(engine, session)?;
                let _locks = lock_server(engine, session, Some(&login), None)?;
                let manage = check()?;
                engine.auth.alter_login(&login, &o, !manage)?;
                Ok(ok_status())
            }
            "sp_change_users_login" => {
                let action = need(get(0, &["action"]), "Action")?.to_ascii_lowercase();
                let user = get(1, &["usernamepattern"]);
                let login = get(2, &["loginname"]);
                match action.as_str() {
                    "update_one" | "auto_fix" => {
                        let _locks = lock_db_principals(engine, session, &db)?;
                        // db_owner (Learn, sp_change_users_login, Permissions): db_accessadmin entregaria a outro login um usuário db_owner
                        if !engine.auth.is_dbo(&c, &db) {
                            return Err(no_perm());
                        }
                        crate::ensure_session_can_write(engine, session)?;
                        crate::check_writable(engine, session, &db)?;
                        let user = need(user, "UserNamePattern")?;
                        let login = login.unwrap_or_else(|| user.clone());
                        let _cat = engine.catalog.lock().unwrap();
                        log_db_principals(engine, session, &db)?;
                        engine.auth.alter_user(&db, &user, None, Some(&login), None)?;
                        Ok(ok_status())
                    }
                    _ => Ok(rows_result(
                        &[("UserName", SqlType::NVarChar { max: Some(128) }), ("UserSID", SqlType::VarBinary { max: Some(85) })],
                        Vec::new(),
                    )),
                }
            }
            "sp_helpsrvrole" => Ok(rows_result(
                &[("ServerRole", SqlType::NVarChar { max: Some(128) }), ("Description", SqlType::NVarChar { max: Some(128) })],
                engine
                    .auth
                    .server_role_ids()
                    .into_iter()
                    .filter(|(n, _)| n != "public")
                    .map(|(n, _)| vec![text(&n), text(&n)])
                    .collect(),
            )),
            "sp_helpsrvrolemember" => {
                let role = get(0, &["srvrolename"]);
                let ids = engine.auth.server_role_ids();
                let logins = engine.auth.list_logins();
                let mut rows = Vec::new();
                for l in &logins {
                    for r in &l.server_roles {
                        if r == "public" || role.as_deref().is_some_and(|x| !x.eq_ignore_ascii_case(r)) {
                            continue;
                        }
                        let _ = &ids;
                        rows.push(vec![text(r), text(&l.name), SqlValue::Bytes(l.sid.clone())]);
                    }
                }
                Ok(rows_result(
                    &[
                        ("ServerRole", SqlType::NVarChar { max: Some(128) }),
                        ("MemberName", SqlType::NVarChar { max: Some(128) }),
                        ("MemberSID", SqlType::VarBinary { max: Some(85) }),
                    ],
                    rows,
                ))
            }
            "sp_helprole" => Ok(rows_result(
                &[
                    ("RoleName", SqlType::NVarChar { max: Some(128) }),
                    ("RoleId", SqlType::Int),
                    ("IsAppRole", SqlType::Int),
                ],
                engine
                    .auth
                    .database_principals_full(&db)
                    .into_iter()
                    .filter(|p| p.type_code == "R")
                    .map(|p| vec![text(&p.name), SqlValue::I32(p.principal_id), SqlValue::I32(0)])
                    .collect(),
            )),
            "sp_helprolemember" => {
                let role = get(0, &["rolename"]);
                let principals = engine.auth.database_principals_full(&db);
                let name_of = |id: i32| principals.iter().find(|p| p.principal_id == id);
                let mut rows = Vec::new();
                for (r, m) in engine.auth.database_role_member_rows(&db) {
                    let (Some(rp), Some(mp)) = (name_of(r), name_of(m)) else { continue };
                    if role.as_deref().is_some_and(|x| !x.eq_ignore_ascii_case(&rp.name)) {
                        continue;
                    }
                    rows.push(vec![
                        text(&rp.name),
                        text(&mp.name),
                        mp.sid.clone().map(SqlValue::Bytes).unwrap_or(SqlValue::Null),
                    ]);
                }
                Ok(rows_result(
                    &[
                        ("DbRole", SqlType::NVarChar { max: Some(128) }),
                        ("MemberName", SqlType::NVarChar { max: Some(128) }),
                        ("MemberSID", SqlType::VarBinary { max: Some(85) }),
                    ],
                    rows,
                ))
            }
            "sp_helpuser" => {
                let filter = get(0, &["name_in_db"]);
                let rows = engine
                    .auth
                    .database_principals_full(&db)
                    .into_iter()
                    .filter(|p| p.type_code == "S" && p.has_login)
                    .filter(|p| filter.as_deref().is_none_or(|f| f.eq_ignore_ascii_case(&p.name)))
                    .map(|p| {
                        vec![
                            text(&p.name),
                            text("public"),
                            engine
                                .auth
                                .list_logins()
                                .into_iter()
                                .find(|l| Some(l.sid.clone()) == p.sid)
                                .map(|l| text(&l.name))
                                .unwrap_or(SqlValue::Null),
                            text("master"),
                            text(p.default_schema.as_deref().unwrap_or("dbo")),
                            SqlValue::I32(p.principal_id),
                            p.sid.map(SqlValue::Bytes).unwrap_or(SqlValue::Null),
                        ]
                    })
                    .collect();
                Ok(rows_result(
                    &[
                        ("UserName", SqlType::NVarChar { max: Some(128) }),
                        ("RoleName", SqlType::NVarChar { max: Some(128) }),
                        ("LoginName", SqlType::NVarChar { max: Some(128) }),
                        ("DefDBName", SqlType::NVarChar { max: Some(128) }),
                        ("DefSchemaName", SqlType::NVarChar { max: Some(128) }),
                        ("UserID", SqlType::Int),
                        ("SID", SqlType::VarBinary { max: Some(85) }),
                    ],
                    rows,
                ))
            }
            "sp_helplogins" => {
                let rows = engine
                    .auth
                    .list_logins()
                    .into_iter()
                    .map(|l| {
                        vec![
                            text(&l.name),
                            SqlValue::Bytes(l.sid.clone()),
                            text(&l.default_database),
                            text("us_english"),
                        ]
                    })
                    .collect();
                Ok(rows_result(
                    &[
                        ("LoginName", SqlType::NVarChar { max: Some(128) }),
                        ("SID", SqlType::VarBinary { max: Some(85) }),
                        ("DefDBName", SqlType::NVarChar { max: Some(128) }),
                        ("DefLangName", SqlType::NVarChar { max: Some(128) }),
                    ],
                    rows,
                ))
            }
            _ => Err(CasError::NotImplemented("__fallthrough__".into())),
        }
    };
    match run() {
        Err(CasError::NotImplemented(m)) if m == "__fallthrough__" => None,
        other => Some(other),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn deny_no_terceiro_banco_vale_depois_da_espera() {
        let e = Engine::open(dir("deny_terceiro_banco")).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE LOGIN leitor3 WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", "CREATE DATABASE b2", "CREATE DATABASE b3"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut b2 = sess(&e, "sa", "b2");
        run(&e, &mut b2, "CREATE USER leitor3 FOR LOGIN leitor3; CREATE TABLE t(id int); INSERT t VALUES(1); GRANT SELECT ON t TO leitor3").unwrap();
        let mut b3 = sess(&e, "sa", "b3");
        run(&e, &mut b3, "CREATE USER leitor3 FOR LOGIN leitor3; CREATE TABLE t(id int); INSERT t VALUES(1); GRANT SELECT ON t TO leitor3").unwrap();
        run(&e, &mut sa, "CREATE USER leitor3 FOR LOGIN leitor3").unwrap();
        run(&e, &mut b2, "BEGIN TRAN; ALTER TABLE t ADD v int").unwrap();
        std::thread::scope(|scope| {
            let consulta = scope.spawn(|| {
                run(&e, &mut sess(&e, "leitor3", "master"), "SET LOCK_TIMEOUT 5000; SELECT b.id FROM b2.dbo.t b JOIN b3.dbo.t c ON b.id=c.id")
            });
            let esperou = crate::tests::entrou_na_fila(&e, || consulta.is_finished());
            run(&e, &mut b3, "DENY SELECT ON t TO leitor3").unwrap();
            run(&e, &mut b2, "COMMIT").unwrap();
            assert!(esperou);
            assert_eq!(consulta.join().unwrap().unwrap_err().0, 229);
        });
    }

    use super::*;
    use crate::{Engine, SessionState};

    fn dir(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("cassql_sec_e2e_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    /// Sessao autenticada como `login` (sem passar pelo TDS), no banco `db`.
    fn sess(e: &Engine, login: &str, db: &str) -> SessionState {
        let mut s = e.new_session();
        s.login_name = login.to_string();
        s.current_db = db.to_string();
        s
    }

    fn run(e: &Engine, s: &mut SessionState, sql: &str) -> Result<Vec<Vec<String>>, (i32, String)> {
        match e.execute_in_session(s, sql) {
            Ok(r) => {
                for ev in &r.events {
                    if let crate::ExecEvent::Error(x) = ev {
                        if x.number != 3621 {
                            return Err((x.number, x.message.clone()));
                        }
                    }
                }
                // todos os result sets, linha a linha (r.rows so guarda o ultimo)
                Ok(r.result_sets
                    .iter()
                    .flat_map(|rs| rs.rows.iter().map(|row| row.iter().map(|v| v.to_string_repr()).collect()))
                    .collect())
            }
            Err(CasError::Sql { number, message }) => Err((number, message)),
            Err(other) => Err((0, other.to_string())),
        }
    }

    // COR-36: com uma CTE do mesmo nome, o SELECT na tabela alvo do MERGE deixava de ser conferido. O SQL Server 2025 também recusa todos
    // os de baixo e não muda a tabela: lá o alvo é a CTE, e o erro é da permissão na tabela de dentro (229) ou da coluna que ela não tem (207).
    // Sem o esquema, o MERGE nem chega à permissão (40517).
    #[test]
    fn sec_merge_com_cte_de_mesmo_nome_confere_a_tabela_alvo() {
        let e = Engine::open(dir("cor36b")).unwrap();
        prepara(&e, "master", &["CREATE TABLE dbo.a (id INT, v INT, segredo INT)", "INSERT dbo.a VALUES (1, 10, 9001), (2, 20, 9002)", "CREATE TABLE dbo.b (id INT, v INT)", "INSERT dbo.b VALUES (1, 100), (2, 200)"]);
        for login in ["nenhuma", "so_id", "leitor"] {
            prepara(&e, "master", &[&format!("CREATE LOGIN {login} WITH PASSWORD = 'Abc12345', CHECK_POLICY = OFF"), &format!("CREATE USER {login} FOR LOGIN {login}"), &format!("GRANT SELECT ON dbo.b TO {login}"), &format!("GRANT INSERT, UPDATE, DELETE ON dbo.a TO {login}")]);
        }
        prepara(&e, "master", &["GRANT SELECT (id) ON dbo.a TO so_id", "GRANT SELECT ON dbo.a TO leitor"]);
        let linhas = || run(&e, &mut sess(&e, "sa", "master"), "SELECT id, v FROM dbo.a ORDER BY id").unwrap().iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ");
        let com_cte = |login: &str, sql: &str| run(&e, &mut sess(&e, login, "master"), &format!("WITH a AS (SELECT id, v FROM dbo.b) {sql}")).err().map_or(0, |x| x.0);
        for (login, sql, erro) in [
            ("nenhuma", "MERGE a USING dbo.b AS s ON s.id = a.id WHEN MATCHED THEN UPDATE SET v = 1;", 229), ("nenhuma", "MERGE a AS t USING dbo.b AS s ON s.id = t.id WHEN MATCHED THEN DELETE;", 229),
            ("nenhuma", "MERGE a USING dbo.b AS s ON 1 = 0 WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, 7);", 229), ("nenhuma", "MERGE a USING dbo.b AS s ON s.id = a.id AND a.segredo = 9001 WHEN MATCHED THEN UPDATE SET v = 1;", 229),
            ("nenhuma", "MERGE dbo.a AS t USING a AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = s.v;", 229),
            ("so_id", "MERGE a USING dbo.b AS s ON s.id = a.id AND a.segredo = 9001 WHEN MATCHED THEN UPDATE SET v = 1;", 230), ("so_id", "MERGE a AS t USING dbo.b AS s ON s.id = t.id WHEN MATCHED AND t.segredo = 9001 THEN DELETE;", 230),
            ("so_id", "MERGE a USING dbo.b AS s ON s.id = a.id WHEN MATCHED THEN UPDATE SET v = a.segredo;", 230), ("so_id", "MERGE a USING dbo.b AS s ON s.id = a.id AND EXISTS (SELECT 1 WHERE a.segredo = 9001) WHEN MATCHED THEN DELETE;", 230),
        ] {
            let recusa = if sql.starts_with("MERGE a ") { 40517 } else { erro };
            assert_eq!((com_cte(login, sql), linhas().as_str()), (recusa, "1,10 2,20"), "{login}: {sql}");
            let com_esquema = sql.replacen("MERGE a ", "MERGE dbo.a ", 1);
            assert_eq!((com_cte(login, &com_esquema), linhas().as_str()), (erro, "1,10 2,20"), "{login}: {com_esquema}");
        }
        // a CTE na origem continua a ser a CTE
        assert_eq!(com_cte("leitor", "MERGE dbo.a AS t USING a AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = s.v;"), 0);
        assert_eq!(linhas(), "1,100 2,200");
    }

    // `WITH a AS (.. FROM b) MERGE a` gravava em `a`; o SQL Server 2025 grava em `b`. Recusado para todo login, sem gravar em nenhuma.
    #[test]
    fn sec_merge_recusa_cte_como_alvo() {
        let e = Engine::open(dir("cor36c")).unwrap();
        prepara(&e, "master", &["CREATE TABLE dbo.a (id INT, v INT)", "CREATE TABLE dbo.b (id INT, v INT)", "CREATE LOGIN comum WITH PASSWORD = 'Abc12345', CHECK_POLICY = OFF", "CREATE USER comum FOR LOGIN comum",
            "CREATE PROCEDURE dbo.recusa AS WITH a AS (SELECT id, v FROM dbo.b) MERGE a AS t USING dbo.b AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = 0;", "CREATE PROCEDURE dbo.aceita AS WITH a AS (SELECT id, v FROM dbo.b) MERGE dbo.a AS t USING a AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = s.v;"]);
        let mut s = sess(&e, "sa", "master");
        run(&e, &mut s, "CREATE TABLE #a (id INT, v INT); INSERT #a VALUES (1, 7), (2, 8)").unwrap();
        const CTE: &str = "WITH a AS (SELECT id, v FROM dbo.b)";
        const GRAVA: &str = "AS t USING dbo.b AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = 0;";
        // (comando, erro, depois em dbo.a); dbo.b e #a nunca mudam
        for (sql, erro, depois) in [
            (format!("{CTE} MERGE a {GRAVA}"), 40517, "1,10 2,20"), (format!("{CTE} MERGE INTO [A] {GRAVA}"), 40517, "1,10 2,20"), (format!("{CTE} MERGE a USING dbo.b AS s ON s.id = a.id WHEN MATCHED THEN DELETE;"), 40517, "1,10 2,20"),
            (format!("{CTE} MERGE a USING dbo.b AS s ON 1 = 0 WHEN NOT MATCHED THEN INSERT (id, v) VALUES (9, 9);"), 40517, "1,10 2,20"), (format!("WITH z AS (SELECT 1 AS x), a AS (SELECT id, v FROM dbo.b) MERGE a {GRAVA}"), 40517, "1,10 2,20"),
            ("EXEC dbo.recusa".into(), 40517, "1,10 2,20"), (format!("EXEC('{CTE} MERGE a {GRAVA}')"), 40517, "1,10 2,20"), (format!("WITH #a AS (SELECT id, v FROM dbo.b) MERGE #a {GRAVA}"), 40517, "1,10 2,20"),
            (format!("{CTE} MERGE dbo.a {GRAVA}"), 0, "1,0 2,0"), (format!("{CTE} MERGE dbo.a AS t USING a AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = s.v;"), 0, "1,100 2,200"), ("EXEC dbo.aceita".into(), 0, "1,100 2,200"),
            ("WITH z AS (SELECT id, v FROM dbo.b) MERGE a AS t USING z AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = s.v;".into(), 0, "1,100 2,200"), ("MERGE dbo.a AS t USING #a AS s ON s.id = t.id WHEN MATCHED THEN UPDATE SET v = s.v;".into(), 0, "1,7 2,8"),
        ] {
            for x in ["DELETE dbo.a", "DELETE dbo.b", "INSERT dbo.a VALUES (1, 10), (2, 20)", "INSERT dbo.b VALUES (1, 100), (2, 200)"] {
                run(&e, &mut s, x).unwrap();
            }
            let r = run(&e, &mut s, &sql);
            assert_eq!(r.as_ref().err().map_or(0, |x| x.0), erro, "{sql}: {r:?}");
            let [a, b, temp] = ["dbo.a", "dbo.b", "#a"].map(|t| run(&e, &mut s, &format!("SELECT id, v FROM {t} ORDER BY id")).unwrap().iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" "));
            assert_eq!([a.as_str(), b.as_str(), temp.as_str()], [depois, "1,100 2,200", "1,7 2,8"], "{sql}");
        }
        // sem permissão nenhuma, a resposta é a mesma para a tabela que existe e para a que não existe
        let [existe, nao_existe] = ["a", "nada"].map(|n| run(&e, &mut sess(&e, "comum", "master"), &format!("WITH {n} AS (SELECT 1 AS id, 2 AS v) MERGE {n} {GRAVA}")).unwrap_err());
        assert_eq!(existe.0, 40517);
        assert_eq!(existe.1.replace("'a'", "'nada'"), nao_existe.1);
    }

    // COR-33: a permissão era conferida na tabela do alias, e a gravação ia para a tabela que tem o nome dele. Os resultados são os
    // do SQL Server 2025, menos o 4405, que lá grava na tabela de dentro.
    #[test]
    fn sec_alias_igual_a_outra_tabela_grava_onde_a_permissao_foi_conferida() {
        let e = Engine::open(dir("cor33")).unwrap();
        let sa = |sql: &str| run(&e, &mut sess(&e, "sa", "master"), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
        for sql in ["CREATE LOGIN comum WITH PASSWORD = 'Abc12345', CHECK_POLICY = OFF", "CREATE USER comum FOR LOGIN comum", "CREATE SCHEMA rh", "CREATE TABLE dbo.minha (id INT PRIMARY KEY, v INT)",
            "CREATE TABLE dbo.secreta (id INT PRIMARY KEY, v INT)", "CREATE TABLE rh.secreta (id INT PRIMARY KEY, v INT)", "CREATE TABLE dbo.reg (id INT, v INT)", "CREATE SYNONYM dbo.sin FOR dbo.minha",
            "CREATE VIEW dbo.vis AS SELECT v AS valor FROM dbo.minha WHERE id > 1", "CREATE VIEW dbo.gat AS SELECT id, v FROM dbo.minha", "CREATE TRIGGER dbo.g1 ON dbo.minha AFTER UPDATE AS INSERT dbo.reg SELECT id, v FROM inserted",
            "CREATE TRIGGER dbo.g2 ON dbo.secreta AFTER UPDATE AS INSERT dbo.reg VALUES (-1, -1)", "CREATE TRIGGER dbo.g3 ON dbo.gat INSTEAD OF DELETE AS INSERT dbo.reg SELECT id, 0 FROM deleted"] {
            sa(sql);
        }
        for tabela in ["dbo.minha", "rh.secreta", "dbo.vis", "dbo.gat"] {
            for perm in ["SELECT", "UPDATE", "DELETE"] {
                sa(&format!("GRANT {perm} ON {tabela} TO comum"));
            }
        }
        let texto = |linhas: Vec<Vec<String>>| linhas.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ");
        const TEMP: &str = "CREATE TABLE #t (id INT, v INT); INSERT #t VALUES (1, 1), (2, 2); ";
        // (comando, erro, o que ele devolve, minha, rh.secreta, reg)
        for (sql, erro, saida, minha, rh, reg) in [
            ("UPDATE secreta SET v = 9 FROM dbo.minha secreta", 0, "", "1,9 2,9", "", "1,9 2,9"),
            ("UPDATE [SECRETA] SET v = v + 5 OUTPUT deleted.v FROM dbo.minha AS secreta WHERE secreta.id = 2", 0, "2", "1,1 2,7", "", "2,7"),
            ("DELETE secreta OUTPUT deleted.id FROM dbo.minha SECRETA WHERE id = 1", 0, "1", "2,2", "", ""),
            ("DELETE TOP (1) secreta FROM dbo.minha secreta", 0, "", "2,2", "", ""),
            ("UPDATE secreta SET v = 9 FROM rh.secreta x JOIN dbo.minha secreta ON x.id = secreta.id AND x.id = 1", 0, "", "1,9 2,2", "", "1,9"),
            ("UPDATE secreta SET v = 9 FROM (rh.secreta x JOIN dbo.minha secreta ON x.id = secreta.id AND x.id = 1)", 0, "", "1,9 2,2", "", "1,9"),
            ("UPDATE secreta SET v = 9 FROM dbo.sin secreta WHERE id = 1", 0, "", "1,9 2,2", "", "1,9"),
            ("UPDATE secreta SET v = 9 FROM rh.secreta", 0, "", "", "1,9 2,9", ""),
            ("DELETE secreta FROM rh.secreta WHERE id = 2", 0, "", "", "1,1", ""),
            // a view não mostra a chave da tabela, e o filtro dela vale
            ("UPDATE secreta SET valor = 9 FROM dbo.vis secreta", 0, "", "1,1 2,9", "", "2,9"),
            ("DELETE secreta FROM dbo.vis secreta JOIN rh.secreta x ON x.v = secreta.valor", 0, "", "1,1", "", ""),
            ("DELETE secreta FROM dbo.gat secreta WHERE secreta.id = 2", 0, "", "", "", "2,0"),
            ("DELETE secreta FROM dbo.gat secreta JOIN rh.secreta x ON x.id = secreta.id", 415, "", "", "", ""),
            ("EXEC('UPDATE secreta SET v = 9 FROM dbo.minha secreta WHERE id = 1')", 0, "", "1,9 2,2", "", "1,9"),
            ("#UPDATE secreta SET v = secreta.v + x.v FROM #t secreta JOIN rh.secreta x ON x.id = secreta.id WHERE x.id = 2; SELECT * FROM #t", 0, "1,1 2,4", "", "", ""),
            ("#DELETE secreta FROM #t secreta WHERE id = 1; SELECT * FROM #t", 0, "2,2", "", "", ""),
            ("#DELETE #t FROM #t JOIN rh.secreta x ON x.id = #t.id AND x.id = 1; SELECT * FROM #t", 0, "2,2", "", "", ""),
            ("#DELETE #t FROM rh.secreta x WHERE x.id = #t.id AND x.id = 1; SELECT * FROM #t", 0, "2,2", "", "", ""),
            ("#UPDATE #t SET v = 9 FROM dbo.minha #t WHERE id = 1; SELECT * FROM #t", 0, "1,1 2,2", "1,9 2,2", "", "1,9"),
            ("DECLARE @t TABLE (id INT, v INT); INSERT @t VALUES (1, 1); UPDATE secreta SET v = 9 FROM @t secreta; SELECT * FROM @t", 0, "1,9", "", "", ""),
            // sem permissão na tabela gravada
            ("UPDATE minha SET v = 9 FROM dbo.secreta minha", 229, "", "", "", ""),
            ("DELETE minha FROM dbo.secreta minha", 229, "", "", "", ""),
            ("UPDATE secreta SET v = 9 FROM dbo.minha x WHERE x.id = 1", 229, "", "", "", ""),
            ("UPDATE secreta SET v = 9", 229, "", "", "", ""),
            ("MERGE dbo.secreta AS minha USING dbo.minha AS o ON minha.id = o.id WHEN MATCHED THEN DELETE;", 229, "", "", "", ""),
            ("MERGE dbo.minha AS secreta USING rh.secreta AS o ON secreta.id = o.id AND o.id = 1 WHEN MATCHED THEN DELETE;", 0, "", "2,2", "", ""),
            // alvo que não dá para saber, ou que o motor não grava
            ("UPDATE dbo.secreta SET v = 9 FROM dbo.minha secreta", 1012, "", "", "", ""),
            ("UPDATE secreta SET v = 9 FROM dbo.minha secreta JOIN rh.secreta secreta ON 1 = 1", 1011, "", "", "", ""),
            ("UPDATE secreta SET v = 9 FROM rh.secreta CROSS JOIN dbo.secreta", 1013, "", "", "", ""),
            ("UPDATE minha SET v = 9 FROM dbo.minha x JOIN dbo.minha y ON x.id = y.id", 8154, "", "", "", ""),
            ("WITH c AS (SELECT id, v FROM dbo.minha) UPDATE secreta SET v = 9 FROM c secreta", 4405, "", "", "", ""),
            ("DELETE secreta FROM (SELECT id, v FROM dbo.minha) secreta", 4405, "", "", "", ""),
        ] {
            for x in ["DISABLE TRIGGER g1 ON dbo.minha", "DELETE dbo.minha", "DELETE dbo.secreta", "DELETE rh.secreta", "DELETE dbo.reg", "INSERT dbo.minha VALUES (1, 1), (2, 2)",
                "INSERT dbo.secreta VALUES (1, 1), (2, 2)", "INSERT rh.secreta VALUES (1, 1), (2, 2)", "ENABLE TRIGGER g1 ON dbo.minha"] {
                sa(x);
            }
            let lote = sql.strip_prefix('#').map_or(sql.to_string(), |resto| format!("{TEMP}{resto}"));
            let feito = run(&e, &mut sess(&e, "comum", "master"), &lote);
            assert_eq!(feito.as_ref().err().map_or(0, |x| x.0), erro, "{sql}: {feito:?}");
            assert_eq!(texto(feito.unwrap_or_default()), saida, "{sql}");
            let le = |tabela: &str| texto(sa(&format!("SELECT id, v FROM {tabela} ORDER BY id")));
            let igual = |x: &str| if x.is_empty() { "1,1 2,2".to_string() } else { x.to_string() };
            assert_eq!(le("dbo.secreta"), "1,1 2,2", "{sql}: gravou sem permissão");
            assert_eq!((le("dbo.minha"), le("rh.secreta"), le("dbo.reg")), (igual(minha), igual(rh), reg.to_string()), "{sql}");
        }
    }

    // COR-33: a coluna que a view esconde não é citável nem devolvida, e o alias do alvo conta na conferência por coluna.
    #[test]
    fn sec_alvo_com_alias_nao_le_coluna_escondida() {
        let e = Engine::open(dir("cor33b")).unwrap();
        prepara(&e, "master", &["CREATE LOGIN comum WITH PASSWORD = 'Abc12345', CHECK_POLICY = OFF", "CREATE USER comum FOR LOGIN comum", "CREATE TABLE dbo.emp (id INT PRIMARY KEY, v INT, salario INT)",
            "CREATE TABLE dbo.t (id INT PRIMARY KEY, v INT, segredo INT)", "CREATE TABLE dbo.b (id INT PRIMARY KEY)", "CREATE VIEW dbo.vis AS SELECT v AS valor FROM dbo.emp", "CREATE VIEW dbo.tudo AS SELECT * FROM dbo.emp",
            "GRANT SELECT, UPDATE, DELETE ON dbo.vis TO comum", "GRANT SELECT, UPDATE ON dbo.tudo TO comum", "GRANT SELECT ON dbo.b TO comum", "GRANT UPDATE, DELETE ON dbo.t TO comum", "GRANT SELECT (id) ON dbo.t TO comum", "GRANT SELECT (v) ON dbo.t TO comum"]);
        let renova = || prepara(&e, "master", &["DELETE dbo.emp", "DELETE dbo.t", "DELETE dbo.b", "INSERT dbo.emp VALUES (1, 10, 7001), (2, 10, 7002)", "INSERT dbo.t VALUES (1, 10, 8001), (2, 20, 8002)", "INSERT dbo.b VALUES (1)"]);
        let tudo = || run(&e, &mut sess(&e, "sa", "master"), "SELECT * FROM dbo.emp ORDER BY id; SELECT * FROM dbo.t ORDER BY id").unwrap();
        renova();
        let antes = tudo();
        for (sql, erros) in [
            ("UPDATE x SET valor = x.[$base$salario] FROM dbo.vis x", &[207, 4104][..]), ("UPDATE x SET valor = [$base$id] FROM dbo.vis x", &[207]),
            ("UPDATE x SET valor = 1 FROM dbo.vis x WHERE x.[$base$salario] = 7001", &[207, 4104]), ("UPDATE x SET valor = 1 OUTPUT x.[$base$salario] FROM dbo.vis x", &[207, 4104]),
            ("UPDATE x SET valor = 1 FROM dbo.vis x JOIN dbo.b ON x.[$base$id] = b.id", &[207, 4104]), ("UPDATE x SET valor = (SELECT x.[$base$salario]) FROM dbo.vis x", &[207, 4104]),
            ("UPDATE x SET valor = 1 FROM dbo.vis x WHERE EXISTS (SELECT 1 FROM dbo.b WHERE x.[$base$salario] = 7001)", &[207, 4104]), ("UPDATE x SET valor = (SELECT x.*) FROM dbo.vis x", &[4104]),
            ("DELETE x FROM dbo.vis x WHERE x.salario = 7001", &[207, 4104]), ("UPDATE x SET valor = salario FROM dbo.vis x", &[207]),
            ("UPDATE x SET salario = 1 FROM dbo.vis x", &[207]), ("UPDATE x SET valor = 1 OUTPUT deleted.salario FROM dbo.vis x", &[207, 4104]), ("DELETE x OUTPUT (SELECT deleted.salario) FROM dbo.vis x", &[10705]),
            ("UPDATE dbo.t SET v = x.segredo FROM dbo.t x", &[230]), ("UPDATE t SET v = x.segredo FROM dbo.t x", &[230]), ("UPDATE dbo.t SET v = 1 FROM dbo.t x WHERE x.segredo = 8001", &[230]),
            ("UPDATE dbo.t SET v = (SELECT x.segredo) FROM dbo.t x", &[230]), ("DELETE dbo.t FROM dbo.t x WHERE x.segredo = 8001", &[230]),
        ] {
            let r = run(&e, &mut sess(&e, "comum", "master"), sql);
            assert!(r.as_ref().is_err_and(|x| erros.contains(&x.0)), "{sql}: {r:?}");
            assert_eq!(tudo(), antes, "{sql}");
        }
        // o que a view mostra vale, com o nome dela; as duas linhas são iguais na view e continuam distintas na tabela
        for (sql, saida, emp) in [
            ("UPDATE x SET valor = x.valor + 1 OUTPUT inserted.valor, deleted.valor FROM dbo.vis x WHERE x.valor = 10", "11,10 11,10", "1,11,7001 2,11,7002"),
            ("UPDATE x SET valor = 5 OUTPUT inserted.* FROM dbo.vis x JOIN dbo.b ON b.id = 1", "5 5", "1,5,7001 2,5,7002"), ("DELETE x OUTPUT deleted.* FROM dbo.vis x", "10 10", ""),
            ("UPDATE x SET salario = x.id OUTPUT deleted.* FROM dbo.tudo x WHERE x.id = 2", "2,10,7002", "1,10,7001 2,10,2"), ("UPDATE vis SET valor = 6 FROM dbo.b WHERE b.id = 1", "", "1,6,7001 2,6,7002"),
        ] {
            renova();
            let texto = |r: Vec<Vec<String>>| r.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ");
            let r = run(&e, &mut sess(&e, "comum", "master"), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
            assert_eq!((texto(r), texto(run(&e, &mut sess(&e, "sa", "master"), "SELECT * FROM dbo.emp ORDER BY id").unwrap())), (saida.to_string(), emp.to_string()), "{sql}");
        }
    }

    // COR-39: pela view sem FROM, o comando citava, gravava e devolvia as colunas que ela esconde. Resultados do SQL Server 2025.
    #[test]
    fn sec_view_sem_from_so_da_acesso_ao_que_mostra() {
        let e = dois_bancos("cor39");
        prepara(&e, "fb", &["CREATE TABLE dbo.alvo (id INT, v INT)", "INSERT dbo.alvo VALUES (1, 10)", "GRANT INSERT, UPDATE, DELETE ON dbo.alvo TO leitora"]);
        prepara(&e, "fa", &["CREATE TABLE dbo.emp (id INT IDENTITY(1,1) PRIMARY KEY, v INT, salario INT DEFAULT 5)", "CREATE TABLE dbo.b (id INT)", "INSERT dbo.b VALUES (1)", "CREATE TABLE dbo.reg (id INT, v INT)",
            "CREATE VIEW dbo.vis AS SELECT v AS valor FROM dbo.emp", "CREATE VIEW dbo.troca AS SELECT id, v AS salario, salario AS v FROM dbo.emp", "CREATE VIEW dbo.filtra AS SELECT e.v AS valor FROM dbo.emp AS e WHERE e.salario = 7001",
            "CREATE VIEW dbo.vchk AS SELECT v AS valor FROM dbo.emp WHERE v < 50 WITH CHECK OPTION", "CREATE VIEW dbo.vio AS SELECT id, v AS valor FROM dbo.emp", "CREATE TRIGGER dbo.g ON dbo.vio INSTEAD OF INSERT AS INSERT dbo.reg SELECT id, valor FROM inserted",
            "CREATE VIEW dbo.vv AS SELECT valor AS x FROM dbo.vis", "CREATE VIEW dbo.longe AS SELECT id, v AS x FROM fb.dbo.alvo", "CREATE USER grava WITHOUT LOGIN", "GRANT SELECT ON dbo.b TO leitora", "GRANT SELECT ON dbo.b TO grava"]);
        for view in ["vis", "troca", "filtra", "vchk", "vio", "vv", "longe"] {
            prepara(&e, "fa", &[&format!("GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.{view} TO leitora"), &format!("GRANT INSERT, UPDATE, DELETE ON dbo.{view} TO grava")]);
        }
        let texto = |r: Vec<Vec<String>>| r.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ");
        const ANTES: &str = "1,10,7001 2,20,7002";
        // (usuário, comando, erros aceitos, saída, dbo.emp depois; vazio = não mudou)
        for (quem, sql, erros, saida, emp) in [
            ("leitora", "UPDATE dbo.vis SET valor = salario", &[207][..], "", ""), ("leitora", "UPDATE dbo.vis SET valor = emp.salario", &[4104], "", ""), ("leitora", "UPDATE dbo.vis SET valor = vis.salario", &[207, 4104], "", ""),
            ("leitora", "UPDATE dbo.vis SET valor = 1 WHERE salario = 7001", &[207], "", ""), ("leitora", "UPDATE dbo.vis SET salario = 1", &[207], "", ""), ("leitora", "UPDATE dbo.vis SET valor = (SELECT salario)", &[207], "", ""),
            ("leitora", "UPDATE dbo.vis SET valor = 1 WHERE EXISTS (SELECT 1 FROM dbo.b WHERE b.id = emp.id)", &[4104], "", ""), ("leitora", "UPDATE dbo.vis SET valor = 1 OUTPUT deleted.salario", &[207, 4104], "", ""),
            ("leitora", "DELETE dbo.vis WHERE id = 1", &[207], "", ""), ("leitora", "DELETE dbo.vis OUTPUT deleted.salario", &[207, 4104], "", ""), ("leitora", "INSERT dbo.vis (salario) VALUES (1)", &[207], "", ""),
            ("leitora", "INSERT dbo.vis (valor) OUTPUT inserted.salario VALUES (8)", &[207, 4104], "", ""), ("leitora", "INSERT dbo.vio (id, salario) VALUES (3, 3)", &[207], "", ""), ("leitora", "UPDATE dbo.vv SET x = 1", &[208], "", ""),
            ("leitora", "UPDATE dbo.vis SET valor = valor + 1 OUTPUT deleted.valor, inserted.valor WHERE vis.valor = 10", &[0], "10,11", "1,11,7001 2,20,7002"), ("leitora", "UPDATE dbo.vis SET valor = 5 OUTPUT inserted.*", &[0], "5 5", "1,5,7001 2,5,7002"),
            ("leitora", "DELETE dbo.vis OUTPUT deleted.* WHERE valor = 20", &[0], "20", "1,10,7001"), ("leitora", "DELETE TOP (1) dbo.vis; SELECT @@ROWCOUNT", &[0], "1", "2,20,7002"),
            ("leitora", "UPDATE dbo.troca SET v = salario OUTPUT deleted.v, inserted.v WHERE salario = 10", &[0], "7001,10", "1,10,10 2,20,7002"), ("leitora", "UPDATE dbo.troca SET salario = v", &[0], "", "1,7001,7001 2,7002,7002"),
            ("leitora", "UPDATE dbo.filtra SET valor += 1 OUTPUT deleted.valor; SELECT @@ROWCOUNT", &[0], "10 1", "1,11,7001 2,20,7002"), ("leitora", "DELETE dbo.filtra WHERE valor = 20; SELECT @@ROWCOUNT", &[0], "0", ""),
            ("leitora", "UPDATE dbo.vchk SET valor = 40 WHERE valor = 10", &[0], "", "1,40,7001 2,20,7002"), ("leitora", "UPDATE dbo.vchk SET valor = 60 WHERE valor = 10", &[550], "", ""),
            ("leitora", "UPDATE dbo.vis SET valor = (SELECT MAX(b.id) FROM dbo.b WHERE b.id < valor)", &[0], "", "1,1,7001 2,1,7002"), ("leitora", "INSERT dbo.vis OUTPUT inserted.* VALUES (8); SELECT @@ROWCOUNT, SCOPE_IDENTITY()", &[0], "8 1,3", "1,10,7001 2,20,7002 3,8,5"),
            // quem só grava: livre enquanto não lê coluna
            ("grava", "UPDATE dbo.vis SET valor = 1", &[0], "", "1,1,7001 2,1,7002"), ("grava", "UPDATE dbo.vis SET valor = 1 WHERE 1 = 1", &[0], "", "1,1,7001 2,1,7002"), ("grava", "DELETE dbo.filtra", &[0], "", "2,20,7002"),
            ("grava", "INSERT dbo.vis VALUES (8)", &[0], "", "1,10,7001 2,20,7002 3,8,5"), ("grava", "UPDATE dbo.vis SET valor = valor + 1", &[229, 230], "", ""), ("grava", "UPDATE dbo.vis SET valor += 1", &[229, 230], "", ""),
            ("grava", "UPDATE dbo.vis SET valor = 1 WHERE valor = 10", &[229, 230], "", ""), ("grava", "UPDATE dbo.vis SET valor = 1 OUTPUT inserted.valor", &[229, 230], "", ""), ("grava", "DELETE dbo.vis WHERE valor = 10", &[229, 230], "", ""),
            ("grava", "DELETE dbo.vis OUTPUT deleted.*", &[229, 230], "", ""), ("grava", "INSERT dbo.vis OUTPUT inserted.valor VALUES (8)", &[229, 230], "", ""), ("grava", "UPDATE dbo.vis SET valor = (SELECT MAX(b.id) FROM dbo.b WHERE b.id < valor)", &[229, 230], "", ""),
        ] {
            prepara(&e, "fa", &["TRUNCATE TABLE dbo.emp", "INSERT dbo.emp (v, salario) VALUES (10, 7001), (20, 7002)"]);
            let mut s = sess(&e, if quem == "grava" { "sa" } else { quem }, "fa");
            if quem == "grava" {
                run(&e, &mut s, "EXECUTE AS USER = 'grava'").unwrap();
            }
            let r = run(&e, &mut s, sql);
            assert!(erros.contains(&r.as_ref().err().map_or(0, |x| x.0)), "{quem}: {sql}: {r:?}");
            assert_eq!(texto(r.unwrap_or_default()), saida, "{sql}");
            assert_eq!(texto(run(&e, &mut sess(&e, "sa", "fa"), "SELECT * FROM dbo.emp ORDER BY id").unwrap()), if emp.is_empty() { ANTES } else { emp }, "{sql}");
        }
        assert_eq!(run(&e, &mut sess(&e, "sa", "fa"), "SELECT COUNT(*) FROM dbo.reg").unwrap(), vec![vec!["0"]]);
        // a tabela de outro banco exige SELECT só nas colunas lidas, com o nome que elas têm lá
        casos(&e, &[
            ("leitora", "fa", "UPDATE dbo.longe SET x = 1", 0), ("leitora", "fa", "INSERT dbo.longe VALUES (2, 2)", 0), ("leitora", "fa", "UPDATE dbo.longe SET x = x + 1", 229), ("leitora", "fa", "UPDATE dbo.longe SET x += 1", 229),
            ("leitora", "fa", "DELETE dbo.longe WHERE x = 1", 229), ("leitora", "fa", "DELETE dbo.longe OUTPUT deleted.x", 229), ("leitora", "fa", "INSERT dbo.longe OUTPUT inserted.x VALUES (3, 3)", 229),
            ("leitora", "fa", "UPDATE dbo.longe SET x = 1 WHERE EXISTS (SELECT 1 FROM dbo.b WHERE b.id = x)", 229), ("leitora", "fa", "UPDATE dbo.longe SET x = 1 WHERE EXISTS (SELECT 1 FROM dbo.b)", 0),
        ]);
        prepara(&e, "fb", &["GRANT SELECT (v) ON dbo.alvo TO leitora"]);
        casos(&e, &[("leitora", "fa", "UPDATE dbo.longe SET x = x + 1", 0), ("leitora", "fa", "DELETE dbo.longe WHERE id = 99", 230), ("leitora", "fa", "DELETE dbo.longe", 0)]);
    }

    // COR-40: com o alvo fora do FROM, só mudavam as linhas dele iguais às do FROM. Resultados do SQL Server 2025.
    #[test]
    fn sec_alvo_fora_do_from_e_produto_cartesiano() {
        let e = Engine::open(dir("cor40")).unwrap();
        prepara(&e, "master", &["CREATE TABLE dbo.a (id INT PRIMARY KEY, v INT)", "CREATE TABLE dbo.b (id INT PRIMARY KEY, v INT)", "INSERT dbo.b VALUES (1, 10), (2, 99)", "CREATE TABLE dbo.b2 (k INT PRIMARY KEY, x INT)", "INSERT dbo.b2 VALUES (1, 1), (2, 2)",
            "CREATE TABLE dbo.dec (k DECIMAL(5,1), x INT)", "INSERT dbo.dec VALUES (2.0, 7), (NULL, 8)", "CREATE VIEW dbo.vis AS SELECT v AS valor FROM dbo.a WHERE id > 1"]);
        let sa = |sql: &str| run(&e, &mut sess(&e, "sa", "master"), sql);
        for (sql, erro, depois) in [
            ("UPDATE a SET v = 9 FROM dbo.b WHERE b.id = 1", 0, "1,9 2,9"), ("UPDATE dbo.a SET v = 9 FROM dbo.b WHERE b.id = 1", 0, "1,9 2,9"), ("UPDATE a SET v = 9 FROM dbo.b2 WHERE b2.k = 1", 0, "1,9 2,9"),
            ("UPDATE a SET v = b.v FROM dbo.b WHERE b.id = 2", 0, "1,99 2,99"), ("UPDATE a SET v = b.v FROM dbo.b WHERE b.id = a.id", 0, "1,10 2,99"), ("UPDATE a SET v = b2.x FROM dbo.b2 WHERE b2.k = a.id", 0, "1,1 2,2"),
            ("UPDATE a SET v = a.v + b.v FROM dbo.b WHERE b.id = a.id AND a.id = 1", 0, "1,20 2,20"), ("UPDATE a SET v = 9 FROM dbo.b WHERE b.id = 77", 0, "1,10 2,20"), ("DELETE a FROM dbo.b WHERE b.id = 1", 0, ""),
            ("DELETE a FROM dbo.b2 WHERE b2.k = a.id AND b2.x = 2", 0, "1,10"), ("DELETE FROM a FROM dbo.b WHERE b.id = a.id AND b.v = 99", 0, "1,10"), ("UPDATE a SET v = 9 FROM dbo.b JOIN dbo.b2 ON b2.k = b.id WHERE b.id = a.id AND b2.x = 1", 0, "1,9 2,20"),
            ("UPDATE TOP (1) a SET v = 9 FROM dbo.b WHERE b.id = 1 AND a.id = 2", 0, "1,10 2,9"), ("UPDATE a SET v = 9 FROM dbo.b WHERE a.v < b.v AND b.id = 2 AND a.id > 1", 0, "1,10 2,9"), ("UPDATE a SET v = 9 FROM dbo.b WHERE id = 1", 209, "1,10 2,20"),
            // chaves de tipos diferentes e NULL
            ("UPDATE a SET v = dec.x FROM dbo.dec WHERE dec.k = a.id", 0, "1,10 2,7"),
            // o alvo presente no FROM continua como antes, e a view segue a mesma regra
            ("UPDATE a SET v = 9 FROM dbo.a JOIN dbo.b ON b.id = a.id WHERE b.v = 99", 0, "1,10 2,9"), ("UPDATE a SET v = 9 FROM dbo.a x WHERE x.id = 1", 0, "1,9 2,20"),
            ("UPDATE vis SET valor = b.v FROM dbo.b WHERE b.id = 2", 0, "1,10 2,99"), ("DELETE vis FROM dbo.b WHERE b.id = 1 AND vis.valor = 20", 0, "1,10"),
        ] {
            sa("DELETE dbo.a").unwrap();
            sa("INSERT dbo.a VALUES (1, 10), (2, 20)").unwrap();
            let r = sa(sql);
            assert_eq!(r.as_ref().err().map_or(0, |x| x.0), erro, "{sql}: {r:?}");
            assert_eq!(sa("SELECT id, v FROM dbo.a ORDER BY id").unwrap().iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" "), depois, "{sql}");
        }
    }

    // COR-40: a busca por chave tem de achar os mesmos pares que o `=`; `NOT (x <> y)` compara par a par.
    #[test]
    fn sec_alvo_fora_do_from_acha_os_mesmos_pares_sem_a_chave() {
        let e = Engine::open(dir("cor40b")).unwrap();
        let sa = |sql: &str| run(&e, &mut sess(&e, "sa", "master"), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
        let mut erradas = Vec::new();
        // (tipo do alvo, tipo no FROM, valores do alvo, valores no FROM, linhas do alvo; `?` = só exige que as duas formas concordem)
        for (alvo, origem, p, f, esperado) in [
            ("VARCHAR(10)", "VARCHAR(10)", &["'a'", "'b  '", "'C'", "'d'"][..], &["'a  '", "'b'", "'c'"][..], "1 2 3"), ("CHAR(6)", "VARCHAR(6)", &["'ab'", "'cd'"], &["'ab'", "'CD '"], "1 2"),
            ("NVARCHAR(10)", "NVARCHAR(10)", &["N'AÇÃO'", "N'Açao'", "N'ΟΔΟΣ'", "N'İ'"], &["N'ação'", "N'οδοσ'", "N'i'"], "1 3"), ("VARCHAR(10)", "NVARCHAR(10)", &["'ação '"], &["N'AÇÃO'"], "1"),
            ("VARCHAR(10) COLLATE Latin1_General_CS_AS", "VARCHAR(10)", &["'a'", "'B'"], &["'A'", "'B'"], "?"), ("VARCHAR(10) COLLATE Latin1_General_BIN2", "VARCHAR(10) COLLATE Latin1_General_BIN2", &["'a'", "'b '"], &["'A'", "'b'"], "?"),
            ("DECIMAL(9,2)", "DECIMAL(9,4)", &["1.50", "-2.00", "0.00", "3.25"], &["1.5000", "-2.0000", "0.0000", "3.2501"], "1 2 3"), ("MONEY", "DECIMAL(9,2)", &["1.50"], &["1.50"], "1"), ("INT", "DECIMAL(9,2)", &["1", "2"], &["1.00", "2.50"], "1"),
            ("FLOAT", "FLOAT", &["-0e0", "1.5e0"], &["0e0", "1.5e0"], "1 2"), ("REAL", "FLOAT", &["0.5", "0.1"], &["0.5", "0.1"], "?"), ("INT", "FLOAT", &["1", "2"], &["1e0", "2.5e0"], "1"), ("INT", "BIGINT", &["1", "-1"], &["1", "-1"], "1 2"), ("BIT", "INT", &["1", "0"], &["1"], "1"),
            ("DATE", "DATETIME", &["'2026-01-02'", "'2026-01-03'"], &["'2026-01-02'", "'2026-01-03 10:00'"], "1"), ("DATETIME2", "DATETIME", &["'2026-01-02 10:00'"], &["'2026-01-02 10:00'"], "1"),
            ("DATETIMEOFFSET", "DATETIMEOFFSET", &["'2026-01-02T10:00:00+00:00'"], &["'2026-01-02T12:00:00+02:00'"], "1"), ("UNIQUEIDENTIFIER", "UNIQUEIDENTIFIER", &["'6f9619ff-8b86-d011-b42d-00c04fc964ff'"], &["'6F9619FF-8B86-D011-B42D-00C04FC964FF'"], "1"),
            ("VARBINARY(4)", "VARBINARY(4)", &["0x01", "0x0100"], &["0x0100"], "?"), ("INT", "VARCHAR(5)", &["1", "2", "3"], &["'1'", "'02'", "'7'"], "1 2"), ("VARCHAR(5)", "INT", &["'1'", "'02'", "'7'"], &["1", "2", "3"], "1 2"), ("INT", "INT", &["NULL", "1"], &["NULL", "1"], "2"),
        ] {
            for x in ["DROP TABLE IF EXISTS dbo.p", "DROP TABLE IF EXISTS dbo.f"] {
                sa(x);
            }
            sa(&format!("CREATE TABLE dbo.p (id INT, x {alvo}, ok INT)"));
            sa(&format!("CREATE TABLE dbo.f (x {origem})"));
            for (i, v) in p.iter().enumerate() {
                sa(&format!("INSERT dbo.p VALUES ({}, {v}, 0)", i + 1));
            }
            for v in f {
                sa(&format!("INSERT dbo.f VALUES ({v})"));
            }
            let achadas = |filtro: &str| {
                sa("UPDATE dbo.p SET ok = 0");
                sa(&format!("UPDATE p SET ok = 1 FROM dbo.f WHERE {filtro}"));
                sa("SELECT id FROM dbo.p WHERE ok = 1 ORDER BY id").iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ")
            };
            let (com, sem) = (achadas("f.x = p.x"), achadas("NOT (f.x <> p.x)"));
            if com != sem || (esperado != "?" && com != esperado) {
                erradas.push(format!("{alvo} e {origem}: com a chave [{com}], par a par [{sem}], esperado [{esperado}]"));
            }
        }
        assert!(erradas.is_empty(), "\n{}", erradas.join("\n"));

        prepara(&e, "master", &["CREATE TABLE dbo.a (id INT, v INT)", "CREATE TABLE dbo.b (id INT, v INT)", "INSERT dbo.b VALUES (1, 10), (2, 99)", "CREATE TABLE dbo.vz (id INT, v INT)"]);
        for (sql, depois) in [
            ("UPDATE a SET v = 9 FROM dbo.b WHERE b.id = 1 AND EXISTS (SELECT 1 FROM dbo.b z WHERE z.id = a.id AND z.v = 99)", "1,10 2,9"), ("UPDATE a SET v = 9 FROM dbo.b WHERE b.id = 2 AND b.v > (SELECT MAX(z.v) FROM dbo.a z WHERE z.id = a.id) + 80", "1,9 2,20"),
            ("UPDATE a SET v = 9 FROM dbo.b WHERE (a.id = 1 AND b.id = 2) OR a.v = b.v + 500", "1,9 2,20"), ("UPDATE a SET v = 9 FROM dbo.b WHERE a.v = b.v OR a.id = b.id - 1", "1,9 2,20"),
            ("WITH c AS (SELECT id, v FROM dbo.b WHERE v = 99) UPDATE a SET v = c.v FROM c WHERE c.id = a.id", "1,10 2,99"), ("WITH c AS (SELECT id FROM dbo.b WHERE v = 99) DELETE a FROM c WHERE c.id = a.id", "1,10"),
            ("UPDATE a SET v = 1 FROM dbo.b", "1,1 2,1"), ("DELETE a FROM dbo.b", ""), ("UPDATE a SET v = 1 FROM dbo.vz", "1,10 2,20"), ("DELETE a FROM dbo.vz", "1,10 2,20"), ("UPDATE vz SET v = 1 FROM dbo.a", "1,10 2,20"),
        ] {
            sa("DELETE dbo.a");
            sa("INSERT dbo.a VALUES (1, 10), (2, 20)");
            sa(sql);
            assert_eq!(sa("SELECT id, v FROM dbo.a ORDER BY id").iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" "), depois, "{sql}");
        }
    }

    // COR-40: o FROM tem menos de 1.024 linhas, e o cancelamento só é visto se a conta dos pares seguir de uma linha do alvo para a outra.
    #[test]
    fn sec_alvo_fora_do_from_para_no_cancelamento_menos_no_raft() {
        use cassql_core::det;
        let e = Engine::open(dir("cor40c")).unwrap();
        let mut s = sess(&e, "sa", "master");
        s.session_id = 32001; // o cancelamento é global no processo, e os outros testes usam os números baixos
        for sql in ["CREATE TABLE dbo.p (id INT, v INT)", "CREATE TABLE dbo.f (id INT)", "INSERT dbo.p SELECT value, 0 FROM GENERATE_SERIES(1, 100)", "INSERT dbo.f SELECT value FROM GENERATE_SERIES(1, 100)"] {
            run(&e, &mut s, sql).unwrap();
        }
        let feitas = |e: &Engine| run(e, &mut sess(e, "sa", "master"), "SELECT COUNT(*) FROM dbo.p WHERE v = 1").unwrap()[0][0].clone();
        const SQL: &str = "UPDATE p SET v = 1 FROM dbo.f WHERE f.id - p.id = 0";
        cassql_types::cancel::request(s.session_id);
        let fora = run(&e, &mut s, SQL);
        let nada = feitas(&e);
        let raft = det::scope(det::DetSeed::fresh(), || run(&e, &mut s, SQL));
        cassql_types::cancel::clear(s.session_id);
        assert_eq!(fora.unwrap_err().0, 3617);
        assert_eq!(nada, "0");
        raft.unwrap();
        assert_eq!(feitas(&e), "100");
    }

    // COR-44: o JOIN entre tipos diferentes não achava par nenhum, e o `LEFT JOIN ... IS NULL` devolvia (ou apagava) a tabela inteira.
    // Os resultados são os do SQL Server 2025.
    #[test]
    fn sec_join_entre_tipos_diferentes_acha_os_pares() {
        let e = Engine::open(dir("cor44")).unwrap();
        let tenta = |sql: &str| run(&e, &mut sess(&e, "sa", "master"), sql).map(|r| r.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" "));
        let sa = |sql: &str| tenta(sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
        let mut erradas = Vec::new();
        // (tipo de p, tipo de f, valores de p, valores de f): só o primeiro de cada lado forma par
        for (tp, tf, p, f) in [
            ("INT", "BIGINT", ["1", "2"], ["1", "3"]), ("INT", "SMALLINT", ["1", "2"], ["1", "3"]), ("INT", "TINYINT", ["200", "2"], ["200", "3"]), ("INT", "BIT", ["1", "2"], ["1", "0"]), ("INT", "INT", ["1", "NULL"], ["1", "NULL"]),
            ("CHAR(6)", "VARCHAR(6)", ["'ab'", "'x'"], ["'AB'", "'y'"]), ("CHAR(6)", "NVARCHAR(6)", ["'ab'", "'x'"], ["N'AB'", "N'y'"]), ("INT", "VARCHAR(10)", ["1", "2"], ["'01'", "'3'"]), ("INT", "NVARCHAR(10)", ["1", "2"], ["N'1'", "N'3'"]),
            ("INT", "VARCHAR(10)", ["1", "NULL"], ["'1'", "NULL"]), ("INT", "DECIMAL(9,2)", ["1", "2"], ["1.00", "2.50"]), ("INT", "FLOAT", ["1", "2"], ["1e0", "2.5e0"]), ("MONEY", "INT", ["3", "2.5"], ["3", "2"]), ("DECIMAL(9,2)", "FLOAT", ["1.5", "2"], ["1.5e0", "3e0"]),
            ("DECIMAL(9,2)", "VARCHAR(10)", ["1.5", "2"], ["'1.5'", "'3'"]), ("DATE", "DATETIME", ["'20260102'", "'20260103'"], ["'20260102'", "'2026-01-03T10:00:00'"]), ("DATE", "DATETIME2", ["'20260102'", "'20260103'"], ["'20260102'", "'20260109'"]),
            ("DATE", "VARCHAR(20)", ["'20260102'", "'20260103'"], ["'2026-01-02'", "'2026-01-09'"]), ("DATETIMEOFFSET", "DATETIMEOFFSET", ["'2026-01-02T10:00:00+00:00'", "'2026-01-02T10:00:00+01:00'"], ["'2026-01-02T12:00:00+02:00'", "'2026-01-02T10:00:00+03:00'"]),
            ("UNIQUEIDENTIFIER", "VARCHAR(40)", ["'6f9619ff-8b86-d011-b42d-00c04fc964ff'", "NULL"], ["'6F9619FF-8B86-D011-B42D-00C04FC964FF'", "NULL"]), ("NVARCHAR(10)", "NVARCHAR(10)", ["N'ΟΔΟΣ'", "N'a'"], ["N'οδοσ'", "N'b'"]),
        ] {
            sa(&format!("DROP TABLE IF EXISTS dbo.p; DROP TABLE IF EXISTS dbo.f; CREATE TABLE dbo.p (id INT, x {tp}); CREATE TABLE dbo.f (id INT, x {tf}); INSERT dbo.p VALUES (1, {}), (2, {})", p[0], p[1]));
            sa(&format!("INSERT dbo.f VALUES (1, {}); INSERT dbo.f VALUES (2, {})", f[0], f[1]));
            for (juncao, esperado) in [("INNER JOIN dbo.f b", "1,1,1"), ("LEFT JOIN dbo.f b", "2,1,2"), ("RIGHT JOIN dbo.f b", "1,2,2"), ("FULL JOIN dbo.f b", "2,2,3")] {
                let veio = sa(&format!("SELECT COUNT(a.id), COUNT(b.id), COUNT(*) FROM dbo.p a {juncao} ON a.x = b.x"));
                if veio != esperado {
                    erradas.push(format!("{tp} e {tf}, {juncao}: {veio}, esperado {esperado}"));
                }
            }
            for (sql, esperado) in [
                ("UPDATE a SET id = a.id + 100 FROM dbo.p a JOIN dbo.f b ON b.x = a.x", "2 101"), ("DELETE a FROM dbo.p a LEFT JOIN dbo.f b ON a.x = b.x WHERE b.id IS NULL", "101"),
                ("MERGE dbo.p AS a USING (SELECT z.id FROM dbo.p z JOIN dbo.f b ON z.x = b.x) AS s ON a.id = s.id WHEN MATCHED THEN UPDATE SET id = 7;", "7"), ("DELETE a FROM dbo.p a JOIN dbo.f b ON a.x = b.x", ""),
            ] {
                sa(sql);
                let veio = sa("SELECT id FROM dbo.p ORDER BY id");
                if veio != esperado {
                    erradas.push(format!("{tp} e {tf}, {sql}: [{veio}], esperado [{esperado}]"));
                }
            }
        }
        assert!(erradas.is_empty(), "\n{}", erradas.join("\n"));

        sa("DROP TABLE dbo.p; DROP TABLE dbo.f; CREATE TABLE dbo.p (id INT, x INT, n VARCHAR(10)); CREATE TABLE dbo.f (id INT, x VARCHAR(10), n VARCHAR(10)); INSERT dbo.p VALUES (1, 1, 'a'), (2, 2, 'b'), (3, 3, 'c')");
        sa("INSERT dbo.f VALUES (1, '1', 'A'), (2, '2', 'z'), (3, '03', 'c ')");
        for (sql, esperado) in [
            ("SELECT a.id, b.id FROM dbo.p a JOIN dbo.f b ON a.x = b.x AND a.n = b.n ORDER BY a.id", "1,1 3,3"), ("SELECT a.id, b.id FROM dbo.p a JOIN dbo.f b ON a.n = b.n AND a.x = b.x ORDER BY a.id", "1,1 3,3"),
            ("SELECT a.id, b.id FROM dbo.p a JOIN dbo.f b ON a.x = b.x AND b.id > 1 ORDER BY a.id", "2,2 3,3"), ("SELECT a.id, b.id, c.id FROM dbo.p a JOIN dbo.f b ON a.x = b.x JOIN dbo.p c ON c.x = b.x ORDER BY a.id", "1,1,1 2,2,2 3,3,3"),
            ("SELECT a.id FROM dbo.p a JOIN (SELECT 1 AS x UNION ALL SELECT CAST(2 AS DECIMAL(5,1)) UNION ALL SELECT CAST(3 AS BIGINT)) u ON a.x = u.x ORDER BY a.id", "1 2 3"),
            ("SELECT a.id FROM (SELECT 1 AS x UNION ALL SELECT CAST(2 AS DECIMAL(5,1))) u JOIN dbo.p a ON a.x = u.x ORDER BY a.id", "1 2"), ("WITH c AS (SELECT x, id FROM dbo.f WHERE id < 3) SELECT a.id, c.id FROM dbo.p a JOIN c ON a.x = c.x ORDER BY a.id", "1,1 2,2"),
            ("WITH c AS (SELECT 1 AS x UNION SELECT 2.0) SELECT a.id FROM dbo.p a LEFT JOIN c ON a.x = c.x WHERE c.x IS NULL", "3"), ("SELECT a.id, s.m FROM dbo.p a JOIN (SELECT x, MAX(id) AS m FROM dbo.f GROUP BY x) s ON s.x = a.x ORDER BY a.id", "1,1 2,2 3,3"),
            ("SELECT a.id FROM dbo.p a WHERE EXISTS (SELECT 1 FROM dbo.f b JOIN dbo.p c ON c.x = b.x WHERE c.id = a.id AND b.id <> 2) ORDER BY a.id", "1 3"),
        ] {
            assert_eq!(sa(sql), esperado, "{sql}");
        }
        sa("UPDATE dbo.f SET x = 'zz' WHERE id = 2");
        assert_eq!(sa("SELECT a.id, b.id FROM dbo.p a JOIN dbo.f b ON b.id <> 2 AND a.x = b.x ORDER BY a.id"), "1,1 3,3");
        for on in ["a.x = b.x AND b.id <> 2", "b.id <> 2 AND a.x = b.x"] {
            for (juncao, esperado) in [("INNER", "2,2,2"), ("LEFT", "3,2,3"), ("RIGHT", "2,3,3"), ("FULL", "3,3,4")] {
                let sql = format!("SELECT COUNT(a.id), COUNT(b.id), COUNT(*) FROM dbo.p a {juncao} JOIN dbo.f b ON {on}");
                assert_eq!(tenta(&sql).as_deref(), Ok(esperado), "{sql}");
            }
        }
        // o texto que não converte está em b.id = 2; só outra parte do ON, falsa ou NULL para o par, dispensa a conversão
        for (on, esperado) in [
            ("a.x = b.x AND b.id = NULLIF(b.id, 2)", Ok("2")), ("b.id = NULLIF(b.id, 2) AND a.x = b.x", Ok("2")), ("a.x = b.x AND NULL = 1", Ok("0")), ("a.x = b.x AND b.id <> 1", Err(245)), ("b.id <> 1 AND a.x = b.x", Err(245)),
            ("a.x = b.x OR b.id <> 2", Err(245)), ("b.id <> 2 OR a.x = b.x", Err(245)), ("a.x = b.x AND (b.id <> 2 OR a.id = 1)", Err(245)), ("(b.id <> 2 OR a.id = 1) AND a.x = b.x", Err(245)), ("NOT (a.x <> b.x OR b.id = 2)", Err(245)),
            // os outros erros aparecem, a não ser que uma parte escrita antes já tenha descartado o par
            ("10 / (b.id - 2) <> 0 AND b.id <> 2", Err(8134)), ("b.id <> 2 AND 10 / (b.id - 2) <> 0", Ok("6")), ("a.x = b.x AND 10 / (b.id - 2) <> 0 AND b.id <> 2", Err(8134)),
            ("b.id * 2147483647 > 0 AND b.id = 1", Err(8115)), ("b.id = 1 AND b.id * 2147483647 > 0", Ok("3")), ("a.x = b.x AND b.id * 2147483647 > 0 AND b.id = 1", Err(8115)),
        ] {
            let sql = format!("SELECT COUNT(*) FROM dbo.p a JOIN dbo.f b ON {on}");
            assert_eq!(tenta(&sql).map_err(|x| x.0), esperado.map(str::to_string), "{sql}");
        }
        assert_eq!(tenta("SELECT a.id FROM dbo.p a JOIN dbo.f b ON a.x = b.x").unwrap_err().0, 245);
        assert_eq!(tenta("DELETE a FROM dbo.p a LEFT JOIN dbo.f b ON a.x = b.x WHERE b.id IS NULL").unwrap_err().0, 245);
        assert_eq!(sa("SELECT COUNT(*) FROM dbo.p"), "3");
        assert_eq!(sa("SELECT a.id, b.id FROM dbo.p a JOIN dbo.f b ON a.x = TRY_CAST(b.x AS INT) ORDER BY a.id"), "1,1 3,3");

        // a cadeia: `a` e `b` do mesmo tipo, `b` e `c` de tipos diferentes; direto, em view e em subconsulta
        for sql in ["CREATE TABLE dbo.a (id INT, k INT)", "CREATE TABLE dbo.b (id INT, k INT, c VARCHAR(10))", "CREATE TABLE dbo.c (id INT, k INT, d DECIMAL(9,2))", "INSERT dbo.a VALUES (1, 1), (2, 2), (3, 3)",
            "INSERT dbo.b VALUES (1, 1, '10'), (2, 2, '020'), (3, 9, '30')", "INSERT dbo.c VALUES (1, 10, 1.00), (2, 20, 2.00), (3, 40, 3.50)",
            "CREATE VIEW dbo.v AS SELECT a.id, b.c, c.id AS cid FROM dbo.a a JOIN dbo.b b ON a.k = b.k JOIN dbo.c c ON b.c = c.k", "CREATE VIEW dbo.vl AS SELECT a.id, b.id AS bid FROM dbo.a a LEFT JOIN dbo.c b ON a.k = b.d"] {
            sa(sql);
        }
        for (sql, esperado) in [
            ("SELECT a.id, b.id, c.id FROM dbo.a a JOIN dbo.b b ON a.k = b.k JOIN dbo.c c ON b.c = c.k ORDER BY a.id", "1,1,1 2,2,2"), ("SELECT c.id, b.id, a.id FROM dbo.c c JOIN dbo.b b ON b.c = c.k JOIN dbo.a a ON a.k = b.k ORDER BY c.id", "1,1,1 2,2,2"),
            ("SELECT COUNT(a.id), COUNT(b.id), COUNT(c.id), COUNT(*) FROM dbo.a a FULL JOIN dbo.b b ON a.k = b.k FULL JOIN dbo.c c ON b.c = c.k", "3,3,3,5"), ("SELECT a.id FROM dbo.a a LEFT JOIN (dbo.b b JOIN dbo.c c ON b.c = c.k) ON a.k = b.k WHERE c.id IS NULL", "3"),
            ("SELECT a.id, z.id FROM dbo.a a JOIN dbo.b b ON a.k = b.k JOIN dbo.c c ON b.c = c.k JOIN dbo.a z ON z.k = c.d ORDER BY a.id", "1,1 2,2"), ("SELECT * FROM dbo.v ORDER BY id", "1,10,1 2,020,2"), ("SELECT id FROM dbo.vl WHERE bid IS NULL", "3"),
            ("SELECT v.id, c.id FROM dbo.v v JOIN dbo.c c ON v.c = c.k ORDER BY v.id", "1,1 2,2"), ("SELECT s.id, c.id FROM (SELECT a.id, b.c FROM dbo.a a JOIN dbo.b b ON a.k = b.k) s JOIN dbo.c c ON s.c = c.k ORDER BY s.id", "1,1 2,2"),
            ("SELECT id FROM dbo.a WHERE k IN (SELECT b.k FROM dbo.b b JOIN dbo.c c ON b.c = c.k) ORDER BY id", "1 2"), ("SELECT a.id FROM dbo.a a WHERE NOT EXISTS (SELECT 1 FROM dbo.b b JOIN dbo.c c ON b.c = c.k WHERE b.k = a.k)", "3"),
            ("SELECT a.id, s.id FROM dbo.a a CROSS APPLY (SELECT c.id FROM dbo.b b JOIN dbo.c c ON b.c = c.k WHERE b.k = a.k) s ORDER BY a.id", "1,1 2,2"),
        ] {
            assert_eq!(sa(sql), esperado, "{sql}");
        }
        sa("DELETE a FROM dbo.a a LEFT JOIN dbo.b b ON a.k = b.k LEFT JOIN dbo.c c ON b.c = c.k WHERE c.id IS NULL");
        assert_eq!(sa("SELECT id FROM dbo.a ORDER BY id"), "1 2");
    }

    // COR-44: o par a par do JOIN para no cancelamento do cliente, menos na aplicação do log do Raft.
    #[test]
    fn sec_join_entre_tipos_diferentes_para_no_cancelamento_menos_no_raft() {
        use cassql_core::det;
        let e = Engine::open(dir("cor44b")).unwrap();
        let mut s = sess(&e, "sa", "master");
        s.session_id = 32002;
        for sql in ["CREATE TABLE dbo.p (x INT, v INT)", "CREATE TABLE dbo.f (x VARCHAR(10))", "INSERT dbo.p SELECT value, 0 FROM GENERATE_SERIES(1, 300)", "INSERT dbo.f SELECT CAST(value AS VARCHAR(10)) FROM GENERATE_SERIES(1, 300)"] {
            run(&e, &mut s, sql).unwrap();
        }
        const CONTA: &str = "SELECT COUNT(*) FROM dbo.p a JOIN dbo.f b ON a.x = b.x";
        const PARES: &str = "SELECT COUNT(*) FROM dbo.p a JOIN dbo.f b ON NOT (a.x <> b.x)";
        const GRAVA: &str = "UPDATE a SET v = 1 FROM dbo.p a JOIN dbo.f b ON a.x = b.x";
        cassql_types::cancel::request(s.session_id);
        let fora = [CONTA, PARES, GRAVA].map(|sql| run(&e, &mut s, sql));
        let nada = run(&e, &mut sess(&e, "sa", "master"), "SELECT SUM(v) FROM dbo.p").unwrap();
        let raft = det::scope(det::DetSeed::fresh(), || [CONTA, PARES, GRAVA].map(|sql| run(&e, &mut s, sql)));
        cassql_types::cancel::clear(s.session_id);
        for r in fora {
            assert_eq!(r.unwrap_err().0, 3617);
        }
        assert_eq!(nada[0][0], "0");
        let [conta, pares, grava] = raft;
        assert_eq!(conta.unwrap()[0][0], "300");
        assert_eq!(pares.unwrap()[0][0], "300");
        grava.unwrap();
        assert_eq!(run(&e, &mut s, "SELECT SUM(v) FROM dbo.p").unwrap()[0][0], "300");
    }

    // COR-36: SELECT em `id` bastava para ler `segredo` pelo FROM. Resultados do SQL Server 2025.
    #[test]
    fn sec_from_de_dml_confere_as_colunas_lidas() {
        let e = Engine::open(dir("cor36")).unwrap();
        prepara(&e, "master", &["CREATE LOGIN comum WITH PASSWORD = 'Abc12345', CHECK_POLICY = OFF", "CREATE USER comum FOR LOGIN comum", "CREATE TABLE dbo.a (id INT PRIMARY KEY, v INT)", "CREATE TABLE dbo.t (id INT PRIMARY KEY, v INT, segredo INT)",
            "CREATE TABLE dbo.s (id INT PRIMARY KEY, segredo INT)", "INSERT dbo.s VALUES (1, 9001), (2, 9002)", "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.a TO comum", "GRANT SELECT (id) ON dbo.s TO comum",
            "GRANT UPDATE, DELETE ON dbo.t TO comum", "GRANT SELECT (id) ON dbo.t TO comum"]);
        let sa = |sql: &str| run(&e, &mut sess(&e, "sa", "master"), sql).unwrap();
        for (sql, erro, depois) in [
            ("UPDATE a SET v = s.segredo FROM dbo.a JOIN dbo.s ON s.id = a.id", 230, ""), ("UPDATE a SET v = segredo FROM dbo.a JOIN dbo.s ON s.id = a.id", 230, ""), ("UPDATE t SET v = s.segredo FROM dbo.t JOIN dbo.s ON s.id = t.id", 230, ""),
            ("UPDATE x SET v = 1 FROM dbo.a x JOIN dbo.s y ON y.id = x.id WHERE y.segredo = 9001", 230, ""), ("UPDATE x SET v = 1 FROM dbo.a x JOIN dbo.s y ON y.id = x.id AND y.segredo = 9001", 230, ""),
            ("UPDATE x SET v = (SELECT y.segredo) FROM dbo.a x JOIN dbo.s y ON y.id = x.id", 230, ""), ("UPDATE x SET v = 1 OUTPUT y.segredo FROM dbo.a x JOIN dbo.s y ON y.id = x.id", 230, ""), ("UPDATE x SET v = 1 OUTPUT y.* FROM dbo.a x JOIN dbo.s y ON y.id = x.id", 230, ""),
            ("UPDATE x SET v = 1 FROM dbo.a x JOIN (dbo.a z JOIN dbo.s y ON y.id = z.id AND y.segredo = 9001) ON z.id = x.id", 230, ""), ("UPDATE a SET v = s.segredo FROM dbo.s WHERE s.id = 1", 230, ""), ("DELETE x FROM dbo.a x JOIN dbo.s y ON y.id = x.id WHERE y.segredo = 9001", 230, ""),
            ("MERGE dbo.a AS x USING dbo.s AS y ON y.id = x.id WHEN MATCHED THEN UPDATE SET v = y.segredo;", 230, ""), ("MERGE dbo.a AS x USING dbo.s AS y ON y.id = x.id AND y.segredo = 9001 WHEN MATCHED THEN DELETE;", 230, ""),
            ("MERGE dbo.a AS x USING dbo.s AS y ON y.id = x.id + 10 WHEN NOT MATCHED THEN INSERT (id, v) VALUES (y.id + 10, y.segredo);", 230, ""), ("MERGE dbo.a AS x USING dbo.s AS y ON y.id = x.id WHEN MATCHED THEN UPDATE SET v = 1 OUTPUT y.segredo;", 230, ""),
            ("MERGE dbo.t AS x USING dbo.s AS y ON y.id = x.id WHEN MATCHED AND x.segredo = 1 THEN DELETE;", 230, ""), ("CREATE TABLE #q (id INT, v INT); INSERT #q VALUES (1, 0); UPDATE #q SET v = y.segredo FROM #q JOIN dbo.s y ON y.id = #q.id", 230, ""),
            // só as colunas liberadas
            ("UPDATE x SET v = y.id FROM dbo.a x JOIN dbo.s y ON y.id = x.id AND y.id = 2", 0, "1,10 2,2"), ("DELETE x FROM dbo.a x JOIN dbo.s y ON y.id = x.id WHERE y.id = 1", 0, "2,20"), ("MERGE dbo.a AS x USING dbo.s AS y ON y.id = x.id WHEN MATCHED THEN UPDATE SET v = y.id;", 0, "1,1 2,2"),
            ("UPDATE x SET v = z.c FROM dbo.a x JOIN (SELECT id AS i, id AS c FROM dbo.s) z ON z.i = x.id", 0, "1,1 2,2"), ("WITH s AS (SELECT id, 5 AS segredo FROM dbo.s) UPDATE x SET v = s.segredo FROM dbo.a x JOIN s ON s.id = x.id", 0, "1,5 2,5"),
        ] {
            for x in ["DELETE dbo.a", "DELETE dbo.t", "INSERT dbo.a VALUES (1, 10), (2, 20)", "INSERT dbo.t VALUES (1, 10, 1), (2, 20, 2)"] {
                sa(x);
            }
            let r = run(&e, &mut sess(&e, "comum", "master"), sql);
            assert_eq!(r.as_ref().err().map_or(0, |x| x.0), erro, "{sql}: {r:?}");
            let a = sa("SELECT id, v FROM dbo.a ORDER BY id").iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ");
            assert_eq!(a, if depois.is_empty() { "1,10 2,20" } else { depois }, "{sql}");
            assert_eq!(sa("SELECT id, v FROM dbo.t ORDER BY id"), vec![vec!["1", "10"], vec!["2", "20"]], "{sql}");
        }
    }

    // O `=`, a chave do JOIN e o JOIN com CAST têm de concordar em toda letra que tem maiúscula e minúscula.
    #[test]
    fn sec_join_e_igual_concordam_em_todas_as_letras() {
        use cassql_types::Collation;
        let e = Engine::open(dir("letras")).unwrap();
        let mut s = sess(&e, "sa", "master");
        let mut pares = vec![('İ', 'i'), ('İ', 'I'), ('ı', 'i'), ('ς', 'σ'), ('ẞ', 'ß')];
        for c in '\u{80}'..=char::MAX {
            pares.extend(c.to_lowercase().chain(c.to_uppercase()).filter(|o| *o != c).map(|o| (c, o)));
        }
        pares.extend(('a'..='z').map(|c| (c, c.to_ascii_uppercase())));
        assert!(pares.len() > 2000, "{}", pares.len());
        run(&e, &mut s, "CREATE TABLE dbo.p (id INT, x NVARCHAR(10)); CREATE TABLE dbo.f (id INT, x NVARCHAR(10))").unwrap();
        for (n, grupo) in pares.chunks(500).enumerate() {
            let linhas = |lado: fn(&(char, char)) -> char| {
                grupo.iter().enumerate().map(|(i, par)| format!("({}, N'{}')", n * 500 + i, lado(par))).collect::<Vec<_>>().join(", ")
            };
            run(&e, &mut s, &format!("INSERT dbo.p VALUES {}", linhas(|par| par.0))).unwrap();
            run(&e, &mut s, &format!("INSERT dbo.f VALUES {}", linhas(|par| par.1))).unwrap();
        }
        for (collation, com_ponto) in [(Collation::SqlLatin1GeneralCp1CiAs, false), (Collation::Utf8CiAs, false), (Collation::SqlLatin1GeneralCp1CiAi, true), (Collation::SqlLatin1GeneralCp1CsAs, false), (Collation::Latin1GeneralBin2, false)] {
            s.collation = collation;
            // no primeiro, a chave é o id, e só o `=` compara as letras
            let [igual, juncao, com_cast] = ["a.id = b.id WHERE a.x = b.x", "a.x = b.x WHERE a.id = b.id", "a.x = CAST(b.x AS NVARCHAR(10)) WHERE a.id = b.id"]
                .map(|on| run(&e, &mut s, &format!("SELECT a.id FROM dbo.p a JOIN dbo.f b ON {on} ORDER BY a.id")).unwrap());
            let falta = |x: &Vec<Vec<String>>| igual.iter().filter(|l| !x.contains(l)).map(|l| pares[l[0].parse::<usize>().unwrap()]).collect::<Vec<_>>();
            assert_eq!(igual, juncao, "{collation:?}: o JOIN perde {:?}", falta(&juncao));
            assert_eq!(igual, com_cast, "{collation:?}: o JOIN com CAST perde {:?}", falta(&com_cast));
            assert_eq!([0, 1].map(|id: usize| igual.contains(&vec![id.to_string()])), [com_ponto; 2], "{collation:?}: İ contra i e I");
        }
    }

    // COR-44: com a chave convertida, o JOIN não compara todos os pares, e a divisão por zero de um par que não casa não aparece.
    #[test]
    fn sec_join_entre_tipos_diferentes_usa_a_chave_convertida() {
        let e = Engine::open(dir("cor44c")).unwrap();
        let mut s = sess(&e, "sa", "master");
        run(&e, &mut s, "CREATE TABLE dbo.p (id INT, x INT); CREATE TABLE dbo.f (id INT, x VARCHAR(10)); INSERT dbo.p VALUES (1, 1), (2, 2); INSERT dbo.f VALUES (1, '1'), (2, '02')").unwrap();
        const SQL: &str = "SELECT COUNT(*) FROM dbo.p a JOIN dbo.f b ON 10 / (a.id - b.id + 1) > 0 AND a.x = b.x";
        assert_eq!(run(&e, &mut s, SQL).unwrap()[0][0], "2");
        // um texto que não converte leva a tabela inteira de volta ao par a par
        run(&e, &mut s, "INSERT dbo.f VALUES (9, 'x')").unwrap();
        assert_eq!(run(&e, &mut s, SQL).unwrap_err().0, 8134);
        assert_eq!(run(&e, &mut s, "SELECT COUNT(*) FROM dbo.p a JOIN dbo.f b ON a.x = b.x").unwrap_err().0, 245);
    }

    // COR-44: em cada par de tipos, a igualdade (com chave) e `NOT (<>)` (par a par) dão as mesmas linhas e apagam as mesmas.
    #[test]
    fn sec_join_entre_tipos_diferentes_apaga_so_as_sem_par() {
        let e = Engine::open(dir("cor44d")).unwrap();
        let sa = |sql: &str| run(&e, &mut sess(&e, "sa", "master"), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}")).iter().map(|l| l.join(",")).collect::<Vec<_>>().join(" ");
        let int = ["1", "2", "0", "NULL", "100", "2147483647", "-5"];
        let dec = ["1.00", "2.50", "0.00", "NULL", "100.00", "-5.00", "7.25"];
        let texto = ["'1'", "' 02 '", "''", "NULL", "'1e2'", "'2147483647'", "'-5.0'"];
        let datas = ["'20260102'", "'20260103'", "NULL", "'19000101'"];
        let horas = ["'2026-01-02T00:00:00'", "'2026-01-03T10:00:00.003'", "NULL", "'1900-01-01T00:00:00'"];
        let guid = ["'6f9619ff-8b86-d011-b42d-00c04fc964ff'", "'00000000-0000-0000-0000-000000000000'", "NULL"];
        let guid2 = ["'6F9619FF-8B86-D011-B42D-00C04FC964FF'", "'6f9619ff-8b86-d011-b42d-00c04fc964fe'", "NULL"];
        let bit = ["1", "0", "NULL"];
        let mut apagadas = Vec::new();
        for (ta, tb, a, b) in [
            ("INT", "VARCHAR(20)", &int[..], &texto[..]), ("BIGINT", "NVARCHAR(20)", &int, &texto), ("DECIMAL(12,2)", "VARCHAR(20)", &dec, &texto), ("FLOAT", "VARCHAR(20)", &dec, &texto), ("MONEY", "VARCHAR(20)", &dec, &texto), ("BIT", "VARCHAR(20)", &bit, &["'1'", "'0'", "NULL"]),
            ("INT", "DECIMAL(12,2)", &int, &dec), ("INT", "FLOAT", &int, &dec), ("BIGINT", "REAL", &int, &dec), ("DECIMAL(12,2)", "FLOAT", &dec, &dec), ("MONEY", "INT", &dec, &int), ("BIT", "DECIMAL(12,2)", &bit, &dec),
            ("DATE", "DATETIME", &datas, &horas), ("DATE", "DATETIME2", &datas, &horas), ("DATE", "VARCHAR(30)", &datas, &datas), ("DATETIME2", "VARCHAR(30)", &horas, &horas), ("DATETIMEOFFSET", "VARCHAR(40)", &["'2026-01-02T10:00:00+00:00'", "'2026-01-02T10:00:00+01:00'", "NULL"], &["'2026-01-02T12:00:00+02:00'", "NULL"]),
            ("TIME", "VARCHAR(20)", &["'10:00:00'", "'10:00:01'", "NULL"], &["'10:00'", "NULL"]), ("UNIQUEIDENTIFIER", "VARCHAR(40)", &guid, &guid2),
        ] {
            for (tp, tf, p, f) in [(ta, tb, a, b), (tb, ta, b, a)] {
                sa(&format!("DROP TABLE IF EXISTS dbo.p; DROP TABLE IF EXISTS dbo.f; CREATE TABLE dbo.p (id INT, x {tp}); CREATE TABLE dbo.f (id INT, x {tf})"));
                let enche = |t: &str, valores: &[&str]| {
                    sa(&format!("DELETE dbo.{t}"));
                    for (i, v) in valores.iter().enumerate() {
                        sa(&format!("INSERT dbo.{t} VALUES ({}, {v})", i + 1));
                    }
                };
                enche("f", f);
                enche("p", p);
                let formas = ["a.x = b.x", "NOT (a.x <> b.x)"];
                for juncao in ["INNER", "LEFT", "RIGHT", "FULL"] {
                    let [com, sem] = formas.map(|on| sa(&format!("SELECT a.id, b.id FROM dbo.p a {juncao} JOIN dbo.f b ON {on} ORDER BY a.id, b.id")));
                    assert_eq!(com, sem, "{tp} e {tf}, {juncao}");
                }
                for (com_par, where_) in [(false, "WHERE b.id IS NULL"), (true, "WHERE b.id IS NOT NULL")] {
                    let [com, sem] = formas.map(|on| {
                        enche("p", p);
                        let n = sa(&format!("DELETE a FROM dbo.p a LEFT JOIN dbo.f b ON {on} {where_}; SELECT @@ROWCOUNT"));
                        (n, sa("SELECT id FROM dbo.p ORDER BY id"))
                    });
                    assert_eq!(com, sem, "{tp} e {tf}, DELETE {where_}");
                    assert_ne!(com.0, "0", "{tp} e {tf}, DELETE {where_}: nada apagado, o caso não prova nada");
                    assert_ne!(com.1, "", "{tp} e {tf}, DELETE {where_}: tudo apagado, o caso não prova nada");
                    if !com_par {
                        apagadas.push(format!("{tp} e {tf}: {} de {}", com.0, p.len()));
                    }
                }
            }
        }
        println!("APAGADAS sem par\n{}", apagadas.join("\n"));
    }

    #[test]
    fn raft_alter_server_role_aplica_a_politica_de_autoridade() {
        use cassql_core::det::{self, DetSeed};

        let path = std::env::temp_dir().join(format!("cassql_raft_server_roles_{}", uuid::Uuid::new_v4()));
        let engine = Engine::open(path).unwrap();
        let auth = &engine.auth;
        let password = cassql_auth::AuthManager::generate_random_sa_password();
        let id = auth.create_login_with_options("gestor", &password, None, false).unwrap();
        auth.create_login_with_options("membro", &password, None, false).unwrap();
        auth.create_server_role("operacao", Some("gestor")).unwrap();
        auth.create_server_role("administracao", None).unwrap();
        let admin = Caller::login("sa");
        auth.apply_server_permission(&admin, "administracao", Permission::ControlServer, None,
            PermVerb::Grant { with_grant_option: false }).unwrap();
        auth.add_server_role_member_ex(&admin, "administracao", "membro", true).unwrap();

        let mut gestor = sess(&engine, "gestor", "master");
        gestor.cluster_principal_id = Some(id);
        let stmt = Statement::AlterServerRole { name: "operacao".into(), action: AlterRoleAction::AddMember("membro".into()) };
        let result = det::scope(DetSeed::fresh(), || exec_security(&engine, &mut gestor, &stmt, &mut ExecResult::default()));
        assert!(matches!(result, Err(CasError::Sql { number: 15247, .. })));
        assert_eq!(auth.is_server_role_member("operacao", "membro"), Some(false));

        let mut sa = sess(&engine, "sa", "master");
        det::scope(DetSeed::fresh(), || exec_security(&engine, &mut sa, &stmt, &mut ExecResult::default())).unwrap();
        assert_eq!(auth.is_server_role_member("operacao", "membro"), Some(true));
    }

    #[test]
    fn raft_alter_role_exige_dbo_para_heranca_de_papel_fixo() {
        use cassql_core::det::{self, DetSeed};

        let path = std::env::temp_dir().join(format!("cassql_raft_roles_{}", uuid::Uuid::new_v4()));
        let engine = Engine::open(path).unwrap();
        let password = cassql_auth::AuthManager::generate_random_sa_password();
        let auth = &engine.auth;
        let id = auth.create_login_with_options("gestor", &password, None, false).unwrap();
        auth.create_user_ex("master", "gestor", "gestor", None).unwrap();
        auth.create_user_ex("master", "membro", "", None).unwrap();
        for role in ["direto", "indireto", "comum"] {
            auth.create_role("master", role).unwrap();
        }
        auth.add_role_member("master", "db_securityadmin", "gestor").unwrap();
        auth.add_role_member("master", "db_datareader", "direto").unwrap();
        auth.add_role_member("master", "direto", "indireto").unwrap();

        let mut gestor = sess(&engine, "gestor", "master");
        gestor.cluster_principal_id = Some(id);
        let mut dbo = sess(&engine, "sa", "master");
        let alter = |session: &mut SessionState, name: &str, action| {
            exec_security(&engine, session, &Statement::AlterRole { name: name.into(), action }, &mut ExecResult::default())
        };
        let assert_denied = |result| assert!(matches!(result, Err(CasError::Sql { number: 15247, .. })));
        det::scope(DetSeed::fresh(), || {
            alter(&mut gestor, "comum", AlterRoleAction::AddMember("membro".into())).unwrap();
            for role in ["db_datareader", "DIRETO", "indireto"] {
                assert_denied(alter(&mut gestor, role, AlterRoleAction::AddMember("membro".into())));
            }
            assert_denied(alter(&mut gestor, "indireto", AlterRoleAction::NewName("relatorios".into())));
            alter(&mut dbo, "indireto", AlterRoleAction::NewName("relatorios".into())).unwrap();
            alter(&mut dbo, "relatorios", AlterRoleAction::AddMember("membro".into())).unwrap();
            assert_denied(alter(&mut gestor, "relatorios", AlterRoleAction::DropMember("membro".into())));
        });
        let caller = Caller::login("sa");
        assert_eq!(auth.is_db_role_member(&caller, "master", "db_datareader", Some("membro")), Some(true));
        alter(&mut gestor, "relatorios", AlterRoleAction::DropMember("membro".into())).unwrap();
        assert_eq!(auth.is_db_role_member(&caller, "master", "db_datareader", Some("membro")), Some(false));
    }

    // Revisão auth: login removido não vira login interno; DROP LOGIN com sessão aberta dá 15434; ALTER USER WITH LOGIN
    // exige CONTROL e recusa troca de tipo ou login já mapeado.
    #[test]
    fn sec_login_removido_e_remapeamento() {
        let d = dir("drop_remap");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in [
            "CREATE DATABASE t_rm",
            "CREATE LOGIN rm_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "CREATE LOGIN rm_b WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "CREATE LOGIN rm_c WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_rm");
        for sql in [
            "CREATE TABLE dbo.t(id int)",
            "CREATE USER rm_a FOR LOGIN rm_a",
            "CREATE USER rm_b FOR LOGIN rm_b",
            "CREATE USER rm_c FOR LOGIN rm_c",
            "CREATE USER rm_sem WITHOUT LOGIN",
            "ALTER ROLE db_accessadmin ADD MEMBER rm_b",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }

        // db_accessadmin sem CONTROL não remapeia
        let mut b = sess(&e, "rm_b", "t_rm");
        assert_eq!(run(&e, &mut b, "ALTER USER rm_c WITH LOGIN = rm_a").unwrap_err().0, 15247);
        // login já mapeado a outro usuário, usuário sem login
        assert_eq!(run(&e, &mut sa, "ALTER USER rm_c WITH LOGIN = rm_a").unwrap_err().0, 15063);
        assert_eq!(run(&e, &mut sa, "ALTER USER rm_sem WITH LOGIN = rm_a").unwrap_err().0, 33016);

        // DROP LOGIN com a sessão registrada como o servidor TDS faz: 15434
        let mut a = sess(&e, "rm_a", "t_rm");
        let mut info = e.diag.list_sessions().into_iter().find(|s| s.session_id == a.session_id as i32).unwrap();
        info.login_name = "rm_a".into();
        e.diag.register_session(info.clone());
        assert_eq!(run(&e, &mut sa, "DROP LOGIN rm_a").unwrap_err().0, 15434);
        info.login_name = "sa".into();
        e.diag.register_session(info);

        // login removido (sessão já fora do registro): a sessão restante é conferida, não liberada
        run(&e, &mut sa, "DROP USER rm_a").unwrap();
        run(&e, &mut sa, "DROP LOGIN rm_a").unwrap();
        assert!(run(&e, &mut a, "SELECT * FROM dbo.t").is_err());
        assert!(run(&e, &mut a, "DBCC CHECKIDENT('dbo.t')").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    // SEC ponta a ponta: login real sem GRANT nao le/insere; DENY vence; roles, view (ownership chaining),
    // EXECUTE AS/REVERT, CREATE DATABASE por dbcreator e catalogos refletindo o estado.
    #[test]
    fn sec_end_to_end() {
        let d = dir("e2e");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in [
            "CREATE DATABASE t_sec",
            "CREATE LOGIN tsec_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_sec");
        for sql in [
            "CREATE TABLE dbo.seg(id int, nome varchar(10), seg varchar(10))",
            "INSERT dbo.seg VALUES (1,'a','s')",
            "CREATE USER tsec_a FOR LOGIN tsec_a",
            "CREATE VIEW dbo.v AS SELECT id FROM dbo.seg",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut a = sess(&e, "tsec_a", "t_sec");

        // 1. sem GRANT: 229 (SELECT/INSERT); texto exato do SQL Server
        let (n, m) = run(&e, &mut a, "SELECT * FROM dbo.seg").unwrap_err();
        assert_eq!(n, 229);
        assert_eq!(m, "The SELECT permission was denied on the object 'seg', database 't_sec', schema 'dbo'.");
        assert_eq!(run(&e, &mut a, "INSERT dbo.seg VALUES (2,'b','t')").unwrap_err().0, 229);

        // 2. GRANT SELECT -> le; DENY vence; REVOKE tira
        run(&e, &mut sa, "GRANT SELECT ON dbo.seg TO tsec_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT id FROM dbo.seg").unwrap(), vec![vec!["1".to_string()]]);
        run(&e, &mut sa, "DENY SELECT ON dbo.seg TO tsec_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT id FROM dbo.seg").unwrap_err().0, 229);
        run(&e, &mut sa, "REVOKE SELECT ON dbo.seg FROM tsec_a").unwrap();

        // 3. coluna: GRANT SELECT (id) -> 230 em outra coluna
        run(&e, &mut sa, "GRANT SELECT (id) ON dbo.seg TO tsec_a").unwrap();
        assert!(run(&e, &mut a, "SELECT id FROM dbo.seg").is_ok());
        let (n, m) = run(&e, &mut a, "SELECT seg FROM dbo.seg").unwrap_err();
        assert_eq!(n, 230, "{m}");
        run(&e, &mut sa, "REVOKE SELECT (id) ON dbo.seg FROM tsec_a").unwrap();

        // 4. role: IS_MEMBER, GRANT via role, HAS_PERMS_BY_NAME
        run(&e, &mut sa, "CREATE ROLE r1").unwrap();
        run(&e, &mut sa, "ALTER ROLE r1 ADD MEMBER tsec_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT IS_MEMBER('r1'), IS_MEMBER('db_owner')").unwrap()[0], vec!["1", "0"]);
        run(&e, &mut sa, "GRANT SELECT ON dbo.seg TO r1").unwrap();
        assert!(run(&e, &mut a, "SELECT id FROM dbo.seg").is_ok());
        assert_eq!(run(&e, &mut a, "SELECT HAS_PERMS_BY_NAME('t_sec.dbo.seg','OBJECT','SELECT')").unwrap()[0][0], "1");
        run(&e, &mut sa, "REVOKE SELECT ON dbo.seg FROM r1").unwrap();

        // 5. ownership chaining: view sem permissao na tabela subjacente
        run(&e, &mut sa, "GRANT SELECT ON dbo.v TO tsec_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT id FROM dbo.v").unwrap(), vec![vec!["1".to_string()]]);
        assert_eq!(run(&e, &mut a, "SELECT id FROM dbo.seg").unwrap_err().0, 229);

        // 6. DDL: CREATE TABLE sem permissao -> 262
        assert_eq!(run(&e, &mut a, "CREATE TABLE dbo.x(i int)").unwrap_err().0, 262);
        // R15-C2: o caminho procedural não conferia permissão. Sem SELECT em `seg`, cursor e subconsulta em DECLARE/SET/IF/
        // WHILE/RETURN liam a tabela; ALTER DATABASE e RECONFIGURE rodavam para qualquer login (e deixavam o banco OFFLINE)
        // cursor: o OPEN dá 229 e o FETCH seguinte não lê nada (cursor fechado, 16917)
        run(&e, &mut a, "DECLARE c CURSOR FOR SELECT seg FROM dbo.seg").unwrap();
        assert_eq!(run(&e, &mut a, "OPEN c").map_err(|x| x.0), Err(229));
        assert_eq!(run(&e, &mut a, "FETCH NEXT FROM c").map_err(|x| x.0), Err(16917));
        run(&e, &mut a, "DEALLOCATE c").unwrap();
        for q in [
            "DECLARE @v varchar(10) = (SELECT TOP 1 seg FROM dbo.seg)",
            "DECLARE @v varchar(10); SET @v = (SELECT TOP 1 seg FROM dbo.seg)",
            "IF EXISTS (SELECT 1 FROM dbo.seg WHERE seg LIKE 's%') SELECT 'vazou'",
            "WHILE EXISTS (SELECT 1 FROM dbo.seg) BEGIN SELECT 'vazou'; BREAK; END",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(229), "{q}");
        }
        for session in [&mut a, &mut sa] {
            let err = run(&e, session, "PRINT CONCAT('n=', (SELECT COUNT(*) FROM dbo.seg))").unwrap_err();
            assert_eq!(err, (1046, "Subqueries are not allowed in this context. Only scalar expressions are allowed.".into()));
        }
        assert_eq!(run(&e, &mut a, "ALTER DATABASE t_sec SET OFFLINE").unwrap_err().0, 5011);
        assert_eq!(run(&e, &mut a, "ALTER DATABASE t_sec SET RECOVERY SIMPLE").unwrap_err().0, 5011);
        assert_eq!(run(&e, &mut a, "RECONFIGURE").unwrap_err().0, 5812);
        assert_eq!(
            run(&e, &mut sa, "SELECT state_desc, recovery_model_desc FROM sys.databases WHERE name = 't_sec'").unwrap(),
            vec![vec!["ONLINE".to_string(), "FULL".to_string()]]
        );
        // o que o usuário pode ler segue funcionando por esses caminhos (a view tem GRANT mais abaixo; aqui, sem tabela)
        assert_eq!(run(&e, &mut a, "DECLARE @n int = (SELECT 7); SELECT @n").unwrap(), vec![vec!["7".to_string()]]);
        // NEO2A r16: caminhos que o R15-C2 não cobriu (mensagem de THROW/RAISERROR, VALUES, INSERT ... VALUES, função de tabela,
        // TOP, WAITFOR, origem e cláusulas do MERGE, CTE de INSERT, SET do UPDATE) liam a tabela sem SELECT. `dst` é uma tabela em
        // que o usuário pode gravar: sem a conferência da origem, o MERGE copiava `seg` para ela.
        for sql in ["CREATE TABLE dbo.dst (s varchar(10))", "GRANT SELECT ON dbo.dst TO tsec_a", "GRANT INSERT ON dbo.dst TO tsec_a"] {
            run(&e, &mut sa, sql).unwrap();
        }
        for q in [
            "THROW 50000, (SELECT TOP 1 seg FROM dbo.seg), 1",
            "RAISERROR((SELECT TOP 1 seg FROM dbo.seg), 16, 1)",
            "RAISERROR('%s', 16, 1, (SELECT TOP 1 seg FROM dbo.seg))",
            "SELECT x FROM (VALUES ((SELECT TOP 1 seg FROM dbo.seg))) v(x)",
            "CREATE TABLE #n1 (s varchar(10)); INSERT #n1 VALUES ((SELECT TOP 1 seg FROM dbo.seg))",
            "DECLARE @t TABLE (s varchar(10)); INSERT @t VALUES ((SELECT TOP 1 seg FROM dbo.seg))",
            "SELECT value FROM STRING_SPLIT((SELECT TOP 1 seg FROM dbo.seg), ',')",
            "SELECT [key] FROM OPENJSON((SELECT TOP 1 seg FROM dbo.seg))",
            "SELECT TOP ((SELECT COUNT(*) FROM dbo.seg)) 1 AS x",
            "WAITFOR DELAY (SELECT TOP 1 '00:00:00' FROM dbo.seg)",
            "MERGE dbo.dst AS t USING dbo.seg AS s ON 1 = 0 WHEN NOT MATCHED THEN INSERT (s) VALUES (s.seg);",
            "DECLARE @t2 TABLE (s varchar(10)); WITH c AS (SELECT seg FROM dbo.seg) INSERT @t2 SELECT seg FROM c",
            "DECLARE @t3 TABLE (s varchar(10)); INSERT @t3 VALUES ('x'); UPDATE @t3 SET s = (SELECT TOP 1 seg FROM dbo.seg)",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(229), "{q}");
        }
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.dst").unwrap()[0][0], "0");
        assert_eq!(
            run(&e, &mut a, "DECLARE @t4 TABLE (s int); INSERT @t4 VALUES ((SELECT 7)); SELECT s FROM @t4").unwrap(),
            vec![vec!["7".to_string()]]
        );
        // NEO2A r16: KILL exige ALTER ANY CONNECTION (6102); antes o login comum derrubava a sessão do sa
        assert_eq!(run(&e, &mut a, &format!("KILL {}", sa.session_id)).map_err(|x| x.0), Err(6102));
        assert!(e.diag.list_sessions().iter().any(|s| s.session_id == sa.session_id as i32));
        assert_eq!(run(&e, &mut sa, "KILL 32000").map_err(|x| x.0), Err(6106));

        // NEO3A r17 (anteriores à missão, corrigidos a pedido do usuário): mais caminhos que liam ou gravavam sem permissão.
        // `seg3`: o login insere, atualiza e apaga, mas não lê; `dst2`: lê e insere; `sink`: nada.
        for sql in [
            "CREATE TABLE dbo.seg3 (id int, seg varchar(10))",
            "INSERT dbo.seg3 VALUES (1, 'segredo3')",
            "GRANT INSERT ON dbo.seg3 TO tsec_a",
            "GRANT UPDATE ON dbo.seg3 TO tsec_a",
            "GRANT DELETE ON dbo.seg3 TO tsec_a",
            "CREATE TABLE dbo.sink (s varchar(10))",
            "CREATE TABLE dbo.dst2 (s varchar(10))",
            "GRANT SELECT ON dbo.dst2 TO tsec_a",
            "GRANT INSERT ON dbo.dst2 TO tsec_a",
            "GRANT UPDATE ON dbo.dst2 TO tsec_a",
            "CREATE PROCEDURE dbo.p_echo @s varchar(10) AS SELECT @s AS s",
            "GRANT EXECUTE ON dbo.p_echo TO tsec_a",
            "CREATE FUNCTION dbo.f_scalar() RETURNS varchar(10) AS BEGIN RETURN (SELECT TOP 1 seg FROM dbo.seg) END",
            "CREATE FUNCTION dbo.f_tvf() RETURNS TABLE AS RETURN SELECT seg FROM dbo.seg",
            "CREATE TABLE dbo.idt (id int IDENTITY(1,1), v int)",
            "INSERT dbo.idt (v) VALUES (1)",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        for q in [
            // EXEC: argumento, texto dinâmico, sp_executesql e INSERT .. EXEC avaliavam a subconsulta sem conferir SELECT
            "EXEC dbo.p_echo (SELECT TOP 1 seg FROM dbo.seg)",
            "EXEC ('SELECT ''' + (SELECT TOP 1 seg FROM dbo.seg) + '''')",
            "EXEC sp_executesql N'SELECT @p AS p', N'@p varchar(10)', @p = (SELECT TOP 1 seg FROM dbo.seg)",
            "INSERT dbo.dst2 EXEC dbo.p_echo (SELECT TOP 1 seg FROM dbo.seg)",
            // OUTPUT: INSERT na tabela do INTO
            "INSERT dbo.dst2 (s) OUTPUT inserted.s INTO dbo.sink (s) VALUES ('w')",
            // função de usuário: EXECUTE na escalar, SELECT na de tabela
            "SELECT dbo.f_scalar() AS v",
            "SELECT * FROM dbo.f_tvf()",
            "SELECT d.s FROM dbo.dst2 d CROSS APPLY dbo.f_tvf() x",
            "UPDATE d SET s = x.seg FROM dbo.dst2 d CROSS APPLY dbo.f_tvf() x",
            "INSERT dbo.dst2 (s) VALUES (dbo.f_scalar())",
            "DECLARE @fx varchar(10) = dbo.f_scalar()",
            // OFFSET, estilo do CONVERT, WITHIN GROUP, limite do frame, FETCH ABSOLUTE e argumento de DBCC
            "SELECT id FROM dbo.v ORDER BY id OFFSET (SELECT TOP 1 id FROM dbo.seg) ROWS",
            "SELECT id FROM dbo.v ORDER BY id OFFSET 0 ROWS FETCH NEXT (SELECT TOP 1 id FROM dbo.seg) ROWS ONLY",
            "SELECT CONVERT(varchar(10), 'x', (SELECT TOP 1 id FROM dbo.seg))",
            "SELECT STRING_AGG(CAST(id AS varchar(5)), ',') WITHIN GROUP (ORDER BY (SELECT TOP 1 id FROM dbo.seg)) FROM dbo.v",
            "SELECT MAX(x) FROM (SELECT SUM(id) OVER (ORDER BY id ROWS BETWEEN (SELECT TOP 1 id FROM dbo.seg) PRECEDING AND CURRENT ROW) AS x FROM dbo.v) q",
            "DECLARE c4 CURSOR SCROLL STATIC FOR SELECT id FROM dbo.v ORDER BY id; OPEN c4; FETCH ABSOLUTE (SELECT TOP 1 id FROM dbo.seg) FROM c4",
            "DBCC CHECKIDENT((SELECT TOP 1 seg FROM dbo.seg))",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(229), "{q}");
        }
        let _ = run(&e, &mut a, "DEALLOCATE c4");
        // subconsulta no OUTPUT: recusada para qualquer login
        for q in [
            "INSERT dbo.dst2 (s) OUTPUT (SELECT TOP 1 seg FROM dbo.seg) VALUES ('x')",
            "UPDATE dbo.seg3 SET id = id OUTPUT (SELECT TOP 1 seg FROM dbo.seg)",
            "MERGE dbo.dst2 AS t USING (SELECT 1 AS x) AS s ON 1 = 0 WHEN NOT MATCHED THEN INSERT (s) VALUES ('m') OUTPUT (SELECT TOP 1 seg FROM dbo.seg);",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(10705), "{q}");
        }
        // OUTPUT de coluna da tabela sem SELECT: 229 (tabela inteira) ou 230 (coluna)
        for q in [
            "DELETE dbo.seg3 OUTPUT deleted.seg",
            "UPDATE dbo.seg3 SET id = id OUTPUT inserted.seg",
            "DELETE dbo.seg3 OUTPUT deleted.*",
            "UPDATE dbo.seg3 SET id = id OUTPUT inserted.*",
        ] {
            let r = run(&e, &mut a, q).map_err(|x| x.0);
            assert!(matches!(r, Err(229) | Err(230)), "{q}: {r:?}");
        }
        // nada foi apagado, gravado nem copiado pelos statements recusados
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.seg3").unwrap()[0][0], "1");
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.sink").unwrap()[0][0], "0");
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.dst2").unwrap()[0][0], "0");
        // o que o login pode fazer segue funcionando
        assert_eq!(run(&e, &mut a, "EXEC dbo.p_echo (SELECT 7)").unwrap(), vec![vec!["7".to_string()]]);
        assert_eq!(
            run(&e, &mut a, "INSERT dbo.dst2 (s) OUTPUT inserted.s VALUES ('ok')").unwrap(),
            vec![vec!["ok".to_string()]]
        );
        run(&e, &mut sa, "DELETE FROM dbo.dst2").unwrap();
        // CTE com o nome de uma tabela sem SELECT é a CTE, não a tabela (229 falso no v28, achado do NEO3B r17); o nome qualificado
        // (`dbo.seg`) segue sendo a tabela
        run(&e, &mut sa, "GRANT DELETE ON dbo.dst2 TO tsec_a").unwrap();
        for q in [
            "WITH seg AS (SELECT 1 AS c) UPDATE dbo.dst2 SET s = (SELECT TOP 1 c FROM seg)",
            "WITH seg AS (SELECT 'x' AS id) DELETE dbo.dst2 WHERE s IN (SELECT id FROM seg)",
            "WITH seg AS (SELECT 'x' AS id) UPDATE d SET s = 'y' FROM dbo.dst2 d JOIN seg ON seg.id = d.s",
            "WITH seg AS (SELECT 'x' AS id) INSERT dbo.dst2 (s) VALUES ((SELECT TOP 1 id FROM seg))",
            "WITH seg AS (SELECT 'x' AS id) UPDATE d SET s = 'y' FROM dbo.dst2 d JOIN (SELECT id FROM seg) z ON z.id = d.s",
            "WITH seg AS (SELECT 'm' AS id) MERGE dbo.dst2 AS t USING seg AS s ON 1 = 0 WHEN NOT MATCHED THEN INSERT (s) VALUES (s.id);",
        ] {
            let r = run(&e, &mut a, q);
            assert!(r.is_ok(), "{q}: {r:?}");
        }
        assert_eq!(
            run(&e, &mut a, "WITH seg AS (SELECT 1 AS c) UPDATE dbo.dst2 SET s = (SELECT TOP 1 seg FROM dbo.seg)").map_err(|x| x.0),
            Err(229)
        );
        run(&e, &mut sa, "DELETE FROM dbo.dst2").unwrap();
        run(&e, &mut sa, "GRANT EXECUTE ON dbo.f_scalar TO tsec_a").unwrap();
        run(&e, &mut sa, "GRANT SELECT ON dbo.f_tvf TO tsec_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT dbo.f_scalar()").unwrap(), vec![vec!["s".to_string()]]);
        assert_eq!(run(&e, &mut a, "SELECT * FROM dbo.f_tvf()").unwrap(), vec![vec!["s".to_string()]]);
        run(&e, &mut sa, "DENY EXECUTE ON dbo.f_scalar TO tsec_a").unwrap();
        run(&e, &mut sa, "DENY SELECT ON dbo.f_tvf TO tsec_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT dbo.f_scalar()").map_err(|x| x.0), Err(229));
        assert_eq!(run(&e, &mut a, "SELECT * FROM dbo.f_tvf()").map_err(|x| x.0), Err(229));
        assert_eq!(run(&e, &mut a, "INSERT dbo.dst2 (s) OUTPUT dbo.f_scalar() VALUES ('x')").map_err(|x| x.0), Err(229));
        // view e função temporárias não existem no SQL Server (4103 e 1074), nem para o sysadmin; a procedure `#p` existe, mas o
        // corpo não lê o que o login não lê
        for (q, n) in [
            ("CREATE VIEW #v AS SELECT seg FROM dbo.seg", 4103),
            ("CREATE FUNCTION #g() RETURNS TABLE AS RETURN SELECT seg FROM dbo.seg", 1074),
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(n), "{q}");
            assert_eq!(run(&e, &mut sa, q).map_err(|x| x.0), Err(n), "{q} (sa)");
        }
        let _ = run(&e, &mut a, "CREATE PROCEDURE #p AS SELECT seg FROM dbo.seg");
        let r = run(&e, &mut a, "EXEC #p");
        assert!(!matches!(&r, Ok(rows) if rows.iter().flatten().any(|v| v == "s")), "{r:?}");
        // subconsulta correlata, WITHIN GROUP e limite do frame com permissão só na coluna `id`
        run(&e, &mut sa, "GRANT SELECT (id) ON dbo.seg TO tsec_a").unwrap();
        assert!(run(&e, &mut a, "SELECT id, (SELECT t.id) FROM dbo.seg t").is_ok());
        for q in [
            "SELECT id, (SELECT t.seg) AS v FROM dbo.seg t",
            "SELECT id, (SELECT seg) AS v FROM dbo.seg",
            "SELECT id FROM dbo.seg t WHERE EXISTS (SELECT 1 WHERE t.seg = 's')",
            "SELECT t.id, z.q FROM dbo.seg t CROSS APPLY (SELECT t.seg AS q) z",
            "SELECT STRING_AGG(CAST(id AS varchar(5)), ',') WITHIN GROUP (ORDER BY seg) FROM dbo.seg",
            "SELECT MAX(x) FROM (SELECT SUM(id) OVER (ORDER BY id ROWS BETWEEN (SELECT TOP 1 LEN(seg) FROM dbo.seg) PRECEDING AND CURRENT ROW) AS x FROM dbo.v) q",
        ] {
            let r = run(&e, &mut a, q).map_err(|x| x.0);
            assert!(matches!(r, Err(229) | Err(230)), "{q}: {r:?}");
        }
        run(&e, &mut sa, "REVOKE SELECT (id) ON dbo.seg FROM tsec_a").unwrap();
        // DBCC: CHECKDB, CHECKTABLE e SHRINKDATABASE exigem sysadmin ou db_owner; CHECKIDENT, dono, db_owner ou db_ddladmin
        for (q, n) in [
            ("DBCC CHECKTABLE('dbo.seg')", 2571),
            ("DBCC CHECKDB(t_sec)", 2571),
            ("DBCC SHRINKDATABASE(t_sec)", 2571),
            ("DBCC CHECKIDENT('dbo.idt', RESEED, 1000)", 2557),
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(n), "{q}");
        }
        assert_eq!(run(&e, &mut sa, "SELECT IDENT_CURRENT('dbo.idt')").unwrap()[0][0], "1");
        run(&e, &mut sa, "DBCC CHECKIDENT('dbo.idt', RESEED, 1000)").unwrap();
        assert_eq!(run(&e, &mut sa, "SELECT IDENT_CURRENT('dbo.idt')").unwrap()[0][0], "1000");
        run(&e, &mut sa, "DBCC CHECKTABLE('dbo.seg')").unwrap();
        // revisão de código: `SELECT .. INTO` simples e dentro de uma união também exigem CREATE TABLE (na união o INTO fica no
        // ramo mais à esquerda e a checagem olhava só o SELECT simples: a tabela era criada sem permissão)
        assert_eq!(run(&e, &mut a, "SELECT id INTO dbo.h1 FROM dbo.v").unwrap_err().0, 262);
        assert_eq!(run(&e, &mut a, "SELECT id INTO dbo.h2 FROM dbo.v UNION ALL SELECT 2").unwrap_err().0, 262);
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM sys.tables WHERE name IN ('h1', 'h2')").unwrap()[0][0], "0");

        // 7. EXECUTE AS USER: sysadmin perde o bypass; REVERT restaura
        let r = run(&e, &mut sa, "EXECUTE AS USER='tsec_a'; SELECT USER_NAME(); REVERT; SELECT USER_NAME()").unwrap();
        assert_eq!(r.concat(), vec!["tsec_a", "dbo"]);
        assert_eq!(run(&e, &mut sa, "EXECUTE AS USER='tsec_a'; SELECT id FROM dbo.seg").unwrap_err().0, 229);
        run(&e, &mut sa, "REVERT").unwrap();
        assert_eq!(run(&e, &mut sa, "EXECUTE AS USER='nao_existe'").unwrap_err().0, 15517);

        // 8. CREATE DATABASE: negado sem dbcreator (262); ok com dbcreator; dono vira dbo
        let mut am = sess(&e, "tsec_a", "master");
        assert_eq!(run(&e, &mut am, "CREATE DATABASE t_sec_b").unwrap_err().0, 262);
        run(&e, &mut sa, "EXEC sp_addsrvrolemember 'tsec_a','dbcreator'").unwrap();
        run(&e, &mut am, "CREATE DATABASE t_sec_b").unwrap();
        let mut ab = sess(&e, "tsec_a", "t_sec_b");
        assert_eq!(run(&e, &mut ab, "SELECT USER_NAME()").unwrap()[0][0], "dbo");
        run(&e, &mut am, "DROP DATABASE t_sec_b").unwrap();

        // 9. catalogos refletem GRANT/DENY e membros
        run(&e, &mut sa, "GRANT SELECT ON dbo.seg TO tsec_a; DENY DELETE ON dbo.seg TO tsec_a").unwrap();
        let rows = run(&e, &mut sa, "SELECT permission_name+':'+state_desc FROM sys.database_permissions p JOIN sys.database_principals u ON u.principal_id=p.grantee_principal_id WHERE u.name='tsec_a' AND p.class=1 AND p.major_id=OBJECT_ID('dbo.seg') ORDER BY 1").unwrap();
        assert_eq!(rows.concat(), vec!["DELETE:DENY", "SELECT:GRANT"]);
        let m = run(&e, &mut sa, "SELECT COUNT(*) FROM sys.database_role_members m JOIN sys.database_principals r ON r.principal_id=m.role_principal_id WHERE r.name='r1'").unwrap();
        assert_eq!(m[0][0], "1");
        let m = run(&e, &mut sa, "SELECT COUNT(*) FROM sys.server_role_members m JOIN sys.server_principals r ON r.principal_id=m.role_principal_id WHERE r.name='dbcreator'").unwrap();
        assert_eq!(m[0][0], "1");

        // 10. criptografia: frase-senha + chave simetrica
        assert_eq!(
            run(&e, &mut sa, "SELECT CAST(DECRYPTBYPASSPHRASE('p', ENCRYPTBYPASSPHRASE('p','abc')) AS varchar(10))").unwrap()[0][0],
            "abc"
        );
        run(&e, &mut sa, "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'Mk!Senha12345'").unwrap();
        run(&e, &mut sa, "CREATE SYMMETRIC KEY k1 WITH ALGORITHM = AES_256 ENCRYPTION BY PASSWORD = 'Mk!Senha12345'").unwrap();
        let r = run(&e, &mut sa, "OPEN SYMMETRIC KEY k1 DECRYPTION BY PASSWORD = 'Mk!Senha12345'; SELECT CAST(DECRYPTBYKEY(ENCRYPTBYKEY(KEY_GUID('k1'), 'segredo')) AS varchar(20)); CLOSE SYMMETRIC KEY k1").unwrap();
        assert_eq!(r[0][0], "segredo");
        e.close_session(&mut a);
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn revoke_grant_option_preserva_permissoes_ao_reabrir() {
        let d = dir("revoke_grant_option");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE LOGIN rev_login WITH PASSWORD='Abc12345', CHECK_POLICY=OFF; CREATE USER rev_user WITHOUT LOGIN").unwrap();
        for sql in ["CREATE SCHEMA rev_schema", "CREATE TABLE rev_schema.t(a int, b int)",
            "CREATE QUEUE dbo.rev_q", "CREATE SERVICE [revService] ON QUEUE dbo.rev_q"] {
            run(&e, &mut sa, sql).unwrap();
        }
        for (grant, revoke) in [
            ("CREATE TABLE", "CREATE TABLE"),
            ("UPDATE ON rev_schema.t", "UPDATE ON rev_schema.t"),
            ("SELECT (a,b) ON rev_schema.t", "SELECT (a) ON rev_schema.t"),
            ("SELECT ON SCHEMA::rev_schema", "SELECT ON SCHEMA::rev_schema"),
            ("SEND ON SERVICE::[revService]", "SEND ON SERVICE::[revService]"),
        ] {
            run(&e, &mut sa, &format!("GRANT {grant} TO rev_user WITH GRANT OPTION")).unwrap();
            assert_eq!(run(&e, &mut sa, &format!("REVOKE GRANT OPTION FOR {revoke} FROM rev_user")).unwrap_err().0, 4611);
            assert_eq!(run(&e, &mut sa, &format!("DENY {revoke} TO rev_user")).unwrap_err().0, 4611);
            run(&e, &mut sa, &format!("REVOKE GRANT OPTION FOR {revoke} FROM rev_user CASCADE")).unwrap();
        }
        run(&e, &mut sa, "GRANT VIEW SERVER STATE TO rev_login WITH GRANT OPTION").unwrap();
        assert_eq!(run(&e, &mut sa, "REVOKE GRANT OPTION FOR VIEW SERVER STATE FROM rev_login").unwrap_err().0, 4611);
        run(&e, &mut sa, "REVOKE GRANT OPTION FOR VIEW SERVER STATE FROM rev_login CASCADE").unwrap();
        e.close_session(&mut sa);
        drop(e);
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        let rows = run(&e, &mut sa, "SELECT p.state FROM sys.database_permissions p JOIN sys.database_principals u \
            ON p.grantee_principal_id=u.principal_id WHERE u.name='rev_user' AND p.permission_name <> 'CONNECT' ORDER BY 1").unwrap();
        assert_eq!(rows.concat(), ["G", "G", "G", "G", "G", "W"]);
        let rows = run(&e, &mut sa, "SELECT p.state FROM sys.server_permissions p JOIN sys.server_principals s \
            ON p.grantee_principal_id=s.principal_id WHERE s.name='rev_login' AND p.permission_name='VIEW SERVER STATE'").unwrap();
        assert_eq!(rows.concat(), ["G"]);
        assert!(std::fs::read_to_string(d.join("security_audit.log")).unwrap().contains("REVOKE GRANT OPTION FOR"));
        run(&e, &mut sa, "REVOKE GRANT OPTION FOR CREATE TABLE FROM rev_user; \
            REVOKE GRANT OPTION FOR SELECT (a) ON rev_schema.t FROM rev_user; \
            REVOKE GRANT OPTION FOR VIEW SERVER STATE FROM rev_login").unwrap();
        let events = e.auth.read_audit_log().unwrap();
        for permission in [Permission::CreateTable, Permission::Select, Permission::ViewServerState] {
            assert!(events.iter().any(|e| matches!(e, cassql_auth::AuditEvent::PermissionChange { action, permission: p, .. }
                if action == "REVOKE" && *p == permission)));
        }
        assert!(!e.auth.database_permission_rows("master").iter().any(|p| p.permission == Permission::CreateTable
            || p.permission == Permission::Select && p.column.as_deref() == Some("a")));
        assert!(!e.auth.server_permission_rows().iter().any(|p| p.permission == Permission::ViewServerState));
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn administrador_concede_em_nome_do_dono_do_securavel() {
        let d = dir("concedente_dono");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE LOGIN adm WITH PASSWORD='Abc12345', CHECK_POLICY=OFF; CREATE USER adm FOR LOGIN adm; \
            ALTER ROLE db_owner ADD MEMBER adm; CREATE USER titular WITHOUT LOGIN; CREATE USER leitor WITHOUT LOGIN").unwrap();
        run(&e, &mut sa, "CREATE SCHEMA privado AUTHORIZATION titular").unwrap();
        run(&e, &mut sa, "CREATE TABLE privado.t(a int); CREATE TABLE dbo.t(a int)").unwrap();
        let mut adm = sess(&e, "adm", "master");
        run(&e, &mut adm, "GRANT SELECT ON privado.t TO leitor; GRANT SELECT ON dbo.t TO leitor; DENY UPDATE ON dbo.t TO leitor; DENY DELETE ON dbo.t TO leitor").unwrap();
        let query = "SELECT OBJECT_NAME(p.major_id), p.permission_name, g.name FROM sys.database_permissions p \
            JOIN sys.database_principals g ON p.grantor_principal_id=g.principal_id WHERE p.class=1 ORDER BY 2,3";
        assert_eq!(run(&e, &mut sa, query).unwrap().concat(), ["t", "DELETE", "dbo", "t", "SELECT", "dbo", "t", "SELECT", "titular", "t", "UPDATE", "dbo"]);
        run(&e, &mut sa, "REVOKE SELECT ON privado.t FROM leitor; REVOKE SELECT, UPDATE ON dbo.t FROM leitor; GRANT DELETE ON dbo.t TO leitor").unwrap();
        assert_eq!(run(&e, &mut sa, query).unwrap().concat(), ["t", "DELETE", "dbo"]);
        assert!(e.auth.database_permission_rows("master").iter().any(|p| p.permission == Permission::Delete && p.state == PermissionState::Grant));
        e.close_session(&mut adm);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn destinatarios_reservados_so_avisam() {
        let d = dir("perm_reservados");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE USER u WITHOUT LOGIN; CREATE USER v WITHOUT LOGIN; CREATE USER titular WITHOUT LOGIN; CREATE ROLE r; \
            ALTER ROLE r ADD MEMBER u; CREATE TABLE dbo.t(a int)").unwrap();
        run(&e, &mut sa, "CREATE SCHEMA s AUTHORIZATION titular").unwrap();
        run(&e, &mut sa, "CREATE TABLE s.t(a int)").unwrap();
        run(&e, &mut sa, "GRANT SELECT ON dbo.t TO u WITH GRANT OPTION").unwrap();
        let avisos = |s: &mut SessionState, sql: &str| e.execute_in_session(s, sql).unwrap().info_messages
            .iter().filter(|m| m.ends_with("sys, or yourself.")).count();
        for sql in ["GRANT SELECT ON dbo.t TO dbo", "DENY SELECT ON dbo.t TO sys", "REVOKE SELECT ON dbo.t FROM INFORMATION_SCHEMA",
            "GRANT CREATE TABLE TO dbo", "GRANT SELECT ON s.t TO titular", "GRANT VIEW SERVER STATE TO sa"] {
            assert_eq!(avisos(&mut sa, sql), 1, "{sql}");
        }
        for sql in ["GRANT SELECT ON dbo.t TO db_owner", "GRANT SELECT ON dbo.t TO v, db_datareader", "GRANT VIEW SERVER STATE TO sysadmin"] {
            assert_eq!(run(&e, &mut sa, sql).unwrap_err().0, 4617, "{sql}");
        }
        assert_eq!(avisos(&mut sa, "GRANT SELECT ON dbo.t TO v, dbo"), 1);
        assert_eq!(avisos(&mut sa, "GRANT SELECT ON dbo.t TO public"), 0);
        run(&e, &mut sa, "EXECUTE AS USER='u'").unwrap();
        for sql in ["GRANT SELECT ON dbo.t TO u", "DENY SELECT ON dbo.t TO u", "REVOKE SELECT ON dbo.t FROM u"] {
            assert_eq!(avisos(&mut sa, sql), 1, "{sql}");
        }
        assert_eq!(avisos(&mut sa, "GRANT SELECT ON dbo.t TO r"), 0);
        run(&e, &mut sa, "REVERT; EXECUTE AS USER='v'").unwrap();
        assert_eq!(run(&e, &mut sa, "GRANT SELECT ON dbo.t TO dbo").unwrap_err().0, 15151);
        assert_eq!(run(&e, &mut sa, "GRANT CREATE TABLE TO v").unwrap_err().0, 15247);
        run(&e, &mut sa, "REVERT").unwrap();
        let rows = run(&e, &mut sa, "SELECT USER_NAME(grantee_principal_id) FROM sys.database_permissions \
            WHERE major_id=OBJECT_ID('dbo.t') ORDER BY 1").unwrap().concat();
        assert_eq!(rows, ["public", "r", "u", "v"]);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn destinatarios_reservados_no_formato_antigo_do_raft_gravam_como_antes() {
        use cassql_core::det;
        let d = dir("perm_reservados_raft");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE dbo.t(a int)").unwrap();
        for sql in ["GRANT SELECT ON dbo.t TO dbo", "GRANT SELECT ON dbo.t TO db_datareader"] {
            det::scope(det::DetSeed::fresh(), || run(&e, &mut sa, sql)).unwrap();
        }
        let rows = run(&e, &mut sa, "SELECT USER_NAME(grantee_principal_id) FROM sys.database_permissions \
            WHERE major_id=OBJECT_ID('dbo.t') ORDER BY 1").unwrap().concat();
        assert_eq!(rows, ["db_datareader", "dbo"]);
        let mut v2 = |sql: &str| det::raft_sql_v2_scope(1, || det::scope(det::DetSeed::fresh(), || e.execute_in_session(&mut sa, sql)));
        assert!(v2("GRANT SELECT ON dbo.t TO dbo").unwrap().info_messages.iter().any(|m| m.ends_with("sys, or yourself.")));
        assert!(matches!(v2("GRANT SELECT ON dbo.t TO db_datareader"), Err(CasError::Sql { number: 4617, .. })));
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn permissao_da_tabela_substitui_colunas_so_do_mesmo_concedente() {
        let d = dir("perm_tabela_colunas");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE t(a int,z int); CREATE USER u WITHOUT LOGIN; CREATE USER b WITHOUT LOGIN; \
            GRANT SELECT ON t TO b WITH GRANT OPTION; GRANT SELECT(a) ON t TO u AS b").unwrap();
        let query = "SELECT g.name, p.minor_id, p.state FROM sys.database_permissions p JOIN sys.database_principals g \
            ON g.principal_id=p.grantor_principal_id WHERE p.major_id=OBJECT_ID('dbo.t') \
            AND p.grantee_principal_id=USER_ID('u') ORDER BY 1,2";
        for (setup, sql, expected) in [
            ("GRANT SELECT(z) ON t TO u", "REVOKE SELECT ON t FROM u", &[["b", "1", "G"]][..]),
            ("DENY SELECT(z) ON t TO u", "GRANT SELECT ON t TO u", &[["b", "1", "G"], ["dbo", "0", "G"]]),
            ("GRANT SELECT(z) ON t TO u", "DENY SELECT ON t TO u", &[["b", "1", "G"], ["dbo", "0", "D"]]),
        ] {
            run(&e, &mut sa, setup).unwrap();
            run(&e, &mut sa, sql).unwrap();
            assert_eq!(run(&e, &mut sa, query).unwrap(), expected, "{sql}");
        }
        run(&e, &mut sa, "REVOKE SELECT ON t FROM u; GRANT SELECT(z) ON t TO u WITH GRANT OPTION").unwrap();
        assert_eq!(run(&e, &mut sa, "REVOKE SELECT ON t FROM u").unwrap_err().0, 4611);
        assert_eq!(run(&e, &mut sa, query).unwrap(), [["b", "1", "G"], ["dbo", "2", "W"]]);
        run(&e, &mut sa, "REVOKE GRANT OPTION FOR SELECT ON t FROM u CASCADE").unwrap();
        assert_eq!(run(&e, &mut sa, query).unwrap(), [["b", "1", "G"], ["dbo", "2", "G"]]);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn revoke_na_coluna_suprime_so_a_concessao_da_tabela_correspondente() {
        let d = dir("perm_revoke_coluna");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE t(a int,z int); INSERT t VALUES(1,2); CREATE USER u WITHOUT LOGIN; \
            GRANT SELECT ON t TO u; REVOKE SELECT(a) ON t FROM u").unwrap();
        let query = "SELECT minor_id,state,state_desc FROM sys.database_permissions WHERE major_id=OBJECT_ID('dbo.t') \
            AND grantee_principal_id=USER_ID('u') AND permission_name='SELECT' ORDER BY minor_id";
        assert_eq!(run(&e, &mut sa, query).unwrap(), [["0", "G", "GRANT"], ["1", "R", "REVOKE"]]);
        let mut u = sess(&e, "sa", "master");
        run(&e, &mut u, "EXECUTE AS USER='u'").unwrap();
        for sql in ["SELECT a FROM t", "SELECT * FROM t"] {
            assert_eq!(run(&e, &mut u, sql).unwrap_err().0, 230, "{sql}");
        }
        assert_eq!(run(&e, &mut u, "SELECT z FROM t").unwrap(), [["2"]]);
        let has = "SELECT HAS_PERMS_BY_NAME('dbo.t','OBJECT','SELECT'), \
            HAS_PERMS_BY_NAME('dbo.t','OBJECT','SELECT','a','COLUMN'), HAS_PERMS_BY_NAME('dbo.t','OBJECT','SELECT','z','COLUMN')";
        assert_eq!(run(&e, &mut u, has).unwrap(), [["0", "0", "1"]]);
        assert_eq!(run(&e, &mut u, "SELECT subentity_name FROM sys.fn_my_permissions('dbo.t','OBJECT') WHERE permission_name='SELECT'").unwrap(), [["z"]]);
        run(&e, &mut sa, "GRANT SELECT ON t TO public").unwrap();
        assert_eq!(run(&e, &mut u, "SELECT a FROM t").unwrap(), [["1"]]);
        assert_eq!(run(&e, &mut u, has).unwrap(), [["1", "1", "1"]]);
        run(&e, &mut sa, "REVOKE SELECT ON t FROM public; GRANT SELECT(a) ON t TO u").unwrap();
        assert_eq!(run(&e, &mut sa, query).unwrap(), [["0", "G", "GRANT"]]);
        run(&e, &mut sa, "REVOKE SELECT(a) ON t FROM u; GRANT SELECT ON t TO u").unwrap();
        assert_eq!(run(&e, &mut sa, query).unwrap(), [["0", "G", "GRANT"]]);
        run(&e, &mut sa, "REVOKE SELECT(a) ON t FROM u; REVOKE SELECT ON t FROM u; \
            GRANT SELECT(a) ON t TO u; REVOKE SELECT(a) ON t FROM u").unwrap();
        assert!(run(&e, &mut sa, query).unwrap().is_empty());
        run(&e, &mut sa, "DENY SELECT ON t TO u; REVOKE SELECT(a) ON t FROM u").unwrap();
        assert_eq!(run(&e, &mut sa, query).unwrap(), [["0", "D", "DENY"], ["1", "R", "REVOKE"]]);
        assert_eq!(run(&e, &mut u, "SELECT a FROM t").unwrap_err().0, 229);
        assert!(e.auth.read_audit_log().unwrap().iter().any(|event| matches!(event,
            cassql_auth::AuditEvent::PermissionChange { action, object: Some(object), .. } if action == "REVOKE" && object == "dbo.t")));
        e.close_session(&mut u);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn grant_de_coluna_vem_antes_do_deny_da_tabela() {
        let e = Engine::open(dir("perm_grant_coluna_deny")).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE t(a int,z int); INSERT t VALUES(1,2); CREATE USER u WITHOUT LOGIN; \
            DENY SELECT ON t TO u; GRANT SELECT(a) ON t TO u; EXECUTE AS USER='u'").unwrap();
        assert_eq!(run(&e, &mut sa, "SELECT a FROM t").unwrap(), [["1"]]);
        assert_eq!(run(&e, &mut sa, "SELECT z FROM t").unwrap_err().0, 230);
    }

    #[test]
    fn as_exige_opcao_do_proprio_principal() {
        let e = Engine::open(dir("perm_as_direto")).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE t3(a int); CREATE ROLE r; CREATE USER u WITHOUT LOGIN; CREATE USER c WITHOUT LOGIN; \
            ALTER ROLE r ADD MEMBER u; GRANT SELECT ON t3 TO r WITH GRANT OPTION").unwrap();
        let sql = "GRANT SELECT ON t3 TO c AS u";
        let expected = (15151, "Cannot find the object 't3', because it does not exist or you do not have permission.".to_string());
        assert_eq!(run(&e, &mut sa, sql).unwrap_err(), expected);
        run(&e, &mut sa, "EXECUTE AS USER='u'").unwrap();
        assert_eq!(run(&e, &mut sa, sql).unwrap_err(), expected);
        run(&e, &mut sa, "GRANT SELECT ON t3 TO c AS r; REVERT").unwrap();
        let rows = run(&e, &mut sa, "SELECT USER_NAME(grantor_principal_id) FROM sys.database_permissions \
            WHERE major_id=OBJECT_ID('dbo.t3') AND grantee_principal_id=USER_ID('c')").unwrap();
        assert_eq!(rows, [["r"]]);
    }

    #[test]
    fn opcao_de_concessao_nao_autoriza_deny() {
        let e = Engine::open(dir("perm_deny_delegado")).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE m1(a int); CREATE USER b WITHOUT LOGIN; CREATE USER c WITHOUT LOGIN; \
            GRANT SELECT ON m1 TO b WITH GRANT OPTION; EXECUTE AS USER='b'").unwrap();
        for sql in ["DENY SELECT ON m1 TO c", "DENY SELECT ON m1 TO c AS b"] {
            assert_eq!(run(&e, &mut sa, sql).unwrap_err().0, 15151);
        }
        run(&e, &mut sa, "GRANT SELECT ON m1 TO c; REVOKE SELECT ON m1 FROM c; REVERT").unwrap();
        assert_eq!(run(&e, &mut sa, "DENY SELECT ON m1 TO c AS b").unwrap_err().0, 15151);
        let rows = run(&e, &mut sa, "SELECT USER_NAME(grantee_principal_id),state FROM sys.database_permissions WHERE major_id=OBJECT_ID('dbo.m1')").unwrap();
        assert_eq!(rows, [["b", "W"]]);
    }

    #[test]
    fn deny_cascade_nega_so_o_beneficiario() {
        let e = Engine::open(dir("perm_deny_cascade_public")).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE t(a int); INSERT t VALUES(1); CREATE USER b WITHOUT LOGIN; CREATE USER c WITHOUT LOGIN; \
            GRANT SELECT ON t TO b WITH GRANT OPTION; GRANT SELECT ON t TO c AS b; GRANT SELECT ON t TO public; DENY SELECT ON t TO b CASCADE").unwrap();
        let rows = run(&e, &mut sa, "SELECT USER_NAME(grantee_principal_id),state FROM sys.database_permissions WHERE major_id=OBJECT_ID('dbo.t') ORDER BY 1").unwrap();
        assert_eq!(rows, [["b", "D"], ["public", "G"]]);
        run(&e, &mut sa, "EXECUTE AS USER='c'").unwrap();
        assert_eq!(run(&e, &mut sa, "SELECT * FROM t").unwrap(), [["1"]]);
    }

    #[test]
    fn cascade_percorre_ciclo_e_preserva_concedente_independente_por_coluna() {
        let d = dir("cascade_permissoes");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE TABLE dbo.rev_t(a int, b int); CREATE USER rev_a WITHOUT LOGIN; CREATE USER rev_b WITHOUT LOGIN; \
            CREATE USER rev_c WITHOUT LOGIN; CREATE USER rev_d WITHOUT LOGIN; CREATE USER rev_alt WITHOUT LOGIN").unwrap();
        for (to, as_) in [("rev_a", "dbo"), ("rev_b", "rev_a"), ("rev_c", "rev_b"), ("rev_a", "rev_c"), ("rev_d", "rev_c")] {
            run(&e, &mut sa, &format!("GRANT SELECT (a,b) ON dbo.rev_t TO {to} WITH GRANT OPTION AS {as_}")).unwrap();
        }
        run(&e, &mut sa, "GRANT SELECT (b) ON dbo.rev_t TO rev_alt WITH GRANT OPTION; \
            GRANT SELECT (b) ON dbo.rev_t TO rev_b WITH GRANT OPTION AS rev_alt").unwrap();
        for sql in ["REVOKE SELECT (a) ON dbo.rev_t FROM rev_a", "DENY SELECT (a) ON dbo.rev_t TO rev_a"] {
            assert_eq!(run(&e, &mut sa, sql).unwrap_err().0, 4611);
        }
        run(&e, &mut sa, "REVOKE GRANT OPTION FOR SELECT (a) ON dbo.rev_t FROM rev_a CASCADE; \
            REVOKE SELECT (b) ON dbo.rev_t FROM rev_a CASCADE AS dbo").unwrap();
        let sql = "SELECT u.name, g.name, p.minor_id, p.state FROM sys.database_permissions p \
            JOIN sys.database_principals u ON p.grantee_principal_id=u.principal_id \
            JOIN sys.database_principals g ON p.grantor_principal_id=g.principal_id \
            WHERE p.major_id=OBJECT_ID('dbo.rev_t') AND p.permission_name='SELECT' ORDER BY 1,2,3";
        let rows = run(&e, &mut sa, sql).unwrap();
        assert_eq!(rows.concat(), ["rev_a", "dbo", "1", "G", "rev_a", "rev_c", "2", "W", "rev_alt", "dbo", "2", "W",
            "rev_b", "rev_a", "2", "W", "rev_b", "rev_alt", "2", "W", "rev_c", "rev_b", "2", "W", "rev_d", "rev_c", "2", "W"]);
        run(&e, &mut sa, "DENY SELECT (b) ON dbo.rev_t TO rev_a CASCADE").unwrap();
        let rows = run(&e, &mut sa, sql).unwrap();
        assert_eq!(rows.concat(), ["rev_a", "dbo", "1", "G", "rev_a", "dbo", "2", "D", "rev_a", "rev_c", "2", "W",
            "rev_alt", "dbo", "2", "W", "rev_b", "rev_alt", "2", "W", "rev_c", "rev_b", "2", "W", "rev_d", "rev_c", "2", "W"]);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broker_exige_references_no_contrato_e_limpa_permissoes_ao_apagar() {
        let d = dir("broker_references");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE DATABASE d; CREATE LOGIN dlg WITH PASSWORD='Abc12345', CHECK_POLICY=OFF").unwrap();
        e.close_session(&mut sa);
        let mut sa = sess(&e, "sa", "d");
        run(&e, &mut sa, "CREATE USER dlg FOR LOGIN dlg; CREATE MESSAGE TYPE [Pedido] VALIDATION = NONE; \
            CREATE CONTRACT [Acordo] ([Pedido] SENT BY ANY); CREATE QUEUE dbo.origem; CREATE SERVICE s1 ON QUEUE dbo.origem").unwrap();
        let mut dlg = sess(&e, "dlg", "d");
        let sql = "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2' ON CONTRACT [Acordo]";
        run(&e, &mut sa, "GRANT REFERENCES ON MESSAGE TYPE::[pedido] TO dlg").unwrap();
        assert_eq!(run(&e, &mut dlg, sql).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT RECEIVE ON dbo.origem TO dlg").unwrap();
        assert_eq!(run(&e, &mut dlg, sql).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT REFERENCES ON CONTRACT::[acordo] TO dlg; GRANT VIEW DEFINITION ON MESSAGE TYPE::[Pedido] TO dlg").unwrap();
        assert_eq!(run(&e, &mut sa, "GRANT SEND ON CONTRACT::[Acordo] TO dlg").unwrap_err().0, 4606);
        assert_eq!(run(&e, &mut sa, "GRANT SELECT ON MESSAGE TYPE::[Pedido] TO dlg").unwrap_err().0, 4606);
        run(&e, &mut dlg, sql).unwrap();
        let default = "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2'";
        assert_eq!(run(&e, &mut dlg, default).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT REFERENCES ON CONTRACT::[DEFAULT] TO dlg").unwrap();
        run(&e, &mut dlg, default).unwrap();
        run(&e, &mut sa, "REVOKE REFERENCES ON CONTRACT::[DEFAULT] FROM dlg").unwrap();
        let rows = run(&e, &mut sa, "SELECT p.class, p.class_desc, p.permission_name FROM sys.database_permissions p \
            JOIN sys.database_principals u ON p.grantee_principal_id=u.principal_id WHERE u.name='dlg' AND p.class IN (15,16) ORDER BY 1,3").unwrap();
        assert_eq!(rows.concat(), ["15", "MESSAGE_TYPE", "REFERENCES", "15", "MESSAGE_TYPE", "VIEW DEFINITION", "16", "SERVICE_CONTRACT", "REFERENCES"]);
        run(&e, &mut sa, "DENY REFERENCES ON CONTRACT::[Acordo] TO dlg").unwrap();
        assert_eq!(run(&e, &mut dlg, sql).unwrap_err().0, 229);
        run(&e, &mut sa, "BEGIN TRAN; DROP CONTRACT [ACORDO]; DROP MESSAGE TYPE [PEDIDO]; ROLLBACK").unwrap();
        assert_eq!(e.auth.database_permission_rows("d").iter().filter(|p| matches!(p.class, PermClass::Contract | PermClass::MessageType)).count(), 3);
        run(&e, &mut sa, "DROP CONTRACT [ACORDO]; DROP MESSAGE TYPE [PEDIDO]; \
            CREATE MESSAGE TYPE [Pedido]; CREATE CONTRACT [Acordo] ([Pedido] SENT BY ANY)").unwrap();
        assert!(e.auth.database_permission_rows("d").iter().all(|p| !matches!(p.class, PermClass::Contract | PermClass::MessageType)));
        assert_eq!(run(&e, &mut dlg, sql).unwrap_err().0, 229);
        e.close_session(&mut dlg);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broker_create_confere_references_nos_objetos_referenciados() {
        let d = dir("broker_create_references");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE LOGIN autor WITH PASSWORD='Abc12345', CHECK_POLICY=OFF; CREATE USER autor FOR LOGIN autor; \
            GRANT CREATE CONTRACT, CREATE SERVICE TO autor; CREATE MESSAGE TYPE pedido; CREATE MESSAGE TYPE retorno; \
            CREATE QUEUE dbo.fila; CREATE CONTRACT acordo (pedido SENT BY ANY); CREATE MESSAGE TYPE proprio AUTHORIZATION autor").unwrap();
        let mut autor = sess(&e, "autor", "master");
        let contract = "CREATE CONTRACT criado (pedido SENT BY INITIATOR, retorno SENT BY TARGET)";
        let service = "CREATE SERVICE criado ON QUEUE dbo.fila (acordo)";
        assert_eq!(run(&e, &mut autor, contract).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT REFERENCES ON MESSAGE TYPE::pedido TO autor").unwrap();
        assert_eq!(run(&e, &mut autor, contract).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT REFERENCES ON MESSAGE TYPE::retorno TO autor").unwrap();
        run(&e, &mut autor, contract).unwrap();
        run(&e, &mut autor, "CREATE CONTRACT meu (proprio SENT BY ANY)").unwrap();
        assert_eq!(run(&e, &mut autor, service).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT REFERENCES ON dbo.fila TO autor").unwrap();
        assert_eq!(run(&e, &mut autor, service).unwrap_err().0, 229);
        run(&e, &mut sa, "GRANT REFERENCES ON CONTRACT::acordo TO autor").unwrap();
        run(&e, &mut autor, service).unwrap();
        run(&e, &mut autor, "CREATE SERVICE meu ON QUEUE dbo.fila (meu)").unwrap();
        e.close_session(&mut autor);
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Só dois casos: o ALTER TABLE esperado foi desfeito, ou veio outro na mesma transação. Neles a definição lida deixou de existir, o
    /// SELECT recomeça e confere a permissão de novo (229 se foi retirada na espera); a view na frente da tabela continua bastando. Os
    /// outros comandos não recomeçam: 1222.
    #[test]
    fn sec_select_que_recomeca_por_alter_desfeito_ou_repetido_confere_a_permissao() {
        let d = dir("espera");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE DATABASE t_esp", "CREATE LOGIN esp_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_esp");
        // A permissão é a do schema: o ROLLBACK do ALTER TABLE devolve a da tabela como era.
        for sql in ["CREATE SCHEMA s", "CREATE TABLE s.u(id int NOT NULL PRIMARY KEY, v int)", "INSERT s.u VALUES (1, 7)",
            "CREATE USER esp_a FOR LOGIN esp_a", "CREATE VIEW dbo.vis AS SELECT id, v FROM s.u", "GRANT SELECT ON dbo.vis TO esp_a"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut other = sess(&e, "sa", "t_esp");
        let mut wrong = Vec::new();
        let seven = || Ok(vec![vec!["7".to_string()]]);
        for (sql, granted, denied) in [
            ("SELECT MAX(v) FROM s.u", seven(), Err(229)),
            ("SELECT v FROM s.u WHERE id = 1", seven(), Err(229)),
            ("SELECT (SELECT MAX(v) FROM s.u)", seven(), Err(229)),
            ("SELECT MAX(v) FROM dbo.vis", seven(), seven()),
            ("IF EXISTS (SELECT 1 FROM s.u) SELECT 7", Err(1222), Err(1222)),
            ("DECLARE @i int = 0; WHILE @i < (SELECT MAX(v) FROM s.u) SET @i = 7", Err(1222), Err(1222)),
            ("DECLARE @v int = (SELECT MAX(v) FROM s.u)", Err(1222), Err(1222)),
            ("DECLARE @v int; SET @v = (SELECT MAX(v) FROM s.u)", Err(1222), Err(1222)),
        ] {
            for (deny, end) in [(false, "ROLLBACK"), (true, "ROLLBACK"), (false, "ALTER TABLE s.u DROP COLUMN n; COMMIT"),
                (true, "ALTER TABLE s.u DROP COLUMN n; COMMIT")]
            {
                for begin in ["", "BEGIN TRANSACTION; "] {
                    run(&e, &mut other, "GRANT SELECT ON SCHEMA::s TO esp_a").unwrap();
                    run(&e, &mut sa, "BEGIN TRANSACTION; ALTER TABLE s.u ADD n int NOT NULL DEFAULT 3").unwrap();
                    let (waited, got) = std::thread::scope(|scope| {
                        let reader = scope.spawn(|| {
                            let mut a = sess(&e, "esp_a", "t_esp");
                            let got = run(&e, &mut a, &format!("SET LOCK_TIMEOUT 60000; {begin}{sql}")).map_err(|x| x.0);
                            e.close_session(&mut a);
                            got
                        });
                        let waited = crate::tests::entrou_na_fila(&e, || reader.is_finished());
                        if deny {
                            run(&e, &mut other, "DENY SELECT ON SCHEMA::s TO esp_a").unwrap();
                        }
                        run(&e, &mut sa, end).unwrap();
                        (waited, reader.join().unwrap())
                    });
                    if !waited || got != if deny { denied.clone() } else { granted.clone() } {
                        wrong.push(format!("{begin}{sql} | {end}, negada {deny}: esperou {waited}, deu {got:?}"));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Permissão mudada durante a espera pela tabela (ALTER TABLE aberto em outra sessão) vale para quem esperava, e a gravação recusada
    /// não deixa nada. Na espera por linha ou chave o comando segue com a permissão que tinha. As duas coisas como no SQL Server 2025.
    #[test]
    fn sec_permissao_mudada_durante_a_espera_vale_para_quem_esperava() {
        const VER: &str = "SELECT id, v FROM s.u ORDER BY id; SELECT id FROM s.u WHERE v = 7; SELECT v FROM s.w; SELECT COUNT(*) FROM dbo.diario";
        let d = dir("espera_perm");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE LOGIN perm_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", "CREATE DATABASE t_alheio"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut n = 0;
        let mut wrong = Vec::new();
        // Cada caso num banco novo. `open` fica aberta em outra sessão enquanto `sql` espera e `change` é feita.
        let mut case = |open: &str, sql: &str, change: &str, end: &str, expected: Result<(), i32>, left: Option<&str>| {
            n += 1;
            let db = format!("t_perm{n}");
            run(&e, &mut sess(&e, "sa", "master"), &format!("CREATE DATABASE {db}")).unwrap();
            let (mut sa, mut other) = (sess(&e, "sa", &db), sess(&e, "sa", &db));
            for sql in ["CREATE SCHEMA s", "CREATE TABLE s.u(id int NOT NULL PRIMARY KEY, v int)", "CREATE INDEX ix ON s.u(v)", "INSERT s.u VALUES (1, 7)",
                "CREATE TABLE s.w(v int)", "INSERT s.w VALUES (1)", "CREATE TABLE dbo.diario(id int)",
                "CREATE TRIGGER s.gu ON s.u AFTER INSERT, UPDATE, DELETE AS INSERT dbo.diario VALUES (1)",
                "CREATE TRIGGER s.gw ON s.w AFTER UPDATE AS INSERT dbo.diario VALUES (1)",
                "CREATE VIEW dbo.vis AS SELECT id, v FROM s.u", "CREATE PROCEDURE dbo.le AS SELECT MAX(v) FROM s.u",
                "CREATE PROCEDURE dbo.linhas AS SELECT 5, 99", "CREATE FUNCTION dbo.um() RETURNS int AS BEGIN RETURN 1 END",
                "CREATE USER perm_a FOR LOGIN perm_a", "CREATE ROLE gente", "ALTER ROLE gente ADD MEMBER perm_a",
                "GRANT SELECT, INSERT, UPDATE, DELETE ON SCHEMA::s TO gente", "GRANT SELECT ON dbo.vis TO gente",
                "GRANT EXECUTE ON dbo.le TO gente", "GRANT EXECUTE ON dbo.linhas TO gente", "GRANT EXECUTE ON dbo.um TO gente"]
            {
                run(&e, &mut sa, sql).unwrap();
            }
            for begin in ["", "BEGIN TRANSACTION; "] {
                if !begin.is_empty() && (expected.is_ok() || change.starts_with("DROP USER")) { continue; }
                run(&e, &mut sa, &format!("BEGIN TRANSACTION; {open}")).unwrap();
                let (waited, got) = std::thread::scope(|scope| {
                    let waiter = scope.spawn(|| {
                        let mut a = sess(&e, "perm_a", &db);
                        let got = run(&e, &mut a, &format!("SET LOCK_TIMEOUT 60000; {begin}{sql}")).map(|_| ()).map_err(|x| x.0);
                        e.close_session(&mut a);
                        got
                    });
                    let waited = crate::tests::entrou_na_fila(&e, || waiter.is_finished());
                    for sql in change.split("; ").filter(|sql| !sql.is_empty()) {
                        run(&e, &mut other, sql).unwrap();
                    }
                    run(&e, &mut sa, end).unwrap();
                    (waited, waiter.join().unwrap())
                });
                let mut rows = Vec::new();
                for sql in VER.split("; ") {
                    rows.push(run(&e, &mut sa, sql).unwrap().iter().map(|row| row.join(",")).collect::<Vec<_>>().join("|"));
                }
                let rows = rows.join("/");
                if !waited || got != expected || rows != left.unwrap_or("1,7/1/1/0") {
                    wrong.push(format!("{begin}{sql} | {change}: esperou {waited}, deu {got:?} em vez de {expected:?}, ficou {rows}"));
                }
                // De volta, para a rodada dentro de transação.
                if expected.is_err() && begin.is_empty() && !change.starts_with("DROP USER") {
                    for sql in ["ALTER TABLE s.u DROP COLUMN n", "REVOKE SELECT, INSERT, UPDATE, DELETE ON SCHEMA::s FROM perm_a", "GRANT SELECT, INSERT, UPDATE, DELETE ON SCHEMA::s TO gente",
                        "ALTER ROLE gente ADD MEMBER perm_a", "ALTER ROLE db_denydatareader DROP MEMBER perm_a", "ALTER ROLE db_denydatawriter DROP MEMBER perm_a"] {
                        let _ = run(&e, &mut other, sql);
                    }
                }
            }
            for s in [&mut sa, &mut other] { e.close_session(s); }
        };

        const ALTER: &str = "ALTER TABLE s.u ADD n int NULL";
        const DENY: &str = "DENY SELECT, INSERT, UPDATE, DELETE ON SCHEMA::s TO perm_a";
        let commands = [
            ("SELECT MAX(v) FROM s.u", "1,7/1/1/0"),
            ("SELECT v FROM s.u WHERE id = 1", "1,7/1/1/0"),
            ("UPDATE s.u SET v = 99 WHERE id = 1", "1,99//1/1"),
            ("DELETE s.u WHERE id = 1", "//1/1"),
            ("INSERT s.u(id, v) VALUES (5, 99)", "1,7|5,99/1/1/1"),
            ("MERGE s.u AS t USING (SELECT 1 AS id) x ON t.id = x.id WHEN MATCHED THEN UPDATE SET v = 99;", "1,99//1/1"),
            // Espera pela tabela só depois de já ter alterado outra.
            ("UPDATE s.w SET v = 99 OUTPUT 5, inserted.v INTO s.u(id, v)", "1,7|5,99/1/99/1"),
        ];
        for (i, (sql, done)) in commands.into_iter().enumerate() {
            let changes = [DENY, "REVOKE SELECT, INSERT, UPDATE, DELETE ON SCHEMA::s FROM gente", "ALTER ROLE gente DROP MEMBER perm_a",
                "ALTER ROLE db_denydatareader ADD MEMBER perm_a; ALTER ROLE db_denydatawriter ADD MEMBER perm_a"];
            // Todas as mudanças na leitura e no UPDATE; nos demais, o DENY.
            for change in &changes[..if i % 2 == 0 && i < 4 { 4 } else { 1 }] {
                case(ALTER, sql, change, "COMMIT", Err(229), None);
            }
            for change in ["", "GRANT REFERENCES ON SCHEMA::s TO perm_a"] {
                case(ALTER, sql, change, "COMMIT", Ok(()), Some(done));
            }
        }
        case(ALTER, "SELECT MAX(v) FROM s.u", "DROP USER perm_a", "COMMIT", Err(916), None);
        // View e procedure continuam bastando.
        for sql in ["SELECT MAX(v) FROM dbo.vis", "EXEC dbo.le"] {
            case(ALTER, sql, DENY, "COMMIT", Ok(()), None);
        }
        // O que já causou efeito não recomeça: 1222, e só quando a mudança alcança o banco do comando.
        for (sql, done) in [("INSERT s.u(id, v) EXEC dbo.linhas", "1,7|5,99/1/1/1"), ("SELECT (SELECT dbo.um()) + (SELECT MAX(v) FROM s.u)", "1,7/1/1/0"),
            ("IF EXISTS (SELECT 1 FROM s.u) SELECT 7", "1,7/1/1/0"), ("IF EXISTS (SELECT 1 FROM dbo.vis) SELECT 7", "1,7/1/1/0")] {
            case(ALTER, sql, DENY, "COMMIT", Err(1222), None);
            case(ALTER, sql, "USE t_alheio; CREATE ROLE outra; GRANT CONNECT TO outra; DROP ROLE outra", "COMMIT", Ok(()), Some(done));
        }
        // Espera por linha ou chave.
        for (open, sql, end, done) in [
            ("UPDATE s.u SET v = 8 WHERE id = 1", "UPDATE s.u SET v = 99 WHERE id = 1", "COMMIT", "1,99//1/2"),
            ("UPDATE s.u SET v = 8 WHERE id = 1", "DELETE s.u WHERE id = 1", "COMMIT", "//1/2"),
            ("INSERT s.u VALUES (5, 0)", "INSERT s.u VALUES (5, 99)", "ROLLBACK", "1,7|5,99/1/1/1"),
        ] {
            case(open, sql, DENY, end, Ok(()), Some(done));
        }
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// O DDL que esperava uma trava (da tabela ou do nome) confere a permissão de novo depois dela, e recusado não muda nada.
    #[test]
    fn sec_ddl_confere_a_permissao_de_novo_depois_da_espera() {
        const UPDATE: &str = "UPDATE s.u SET v = 8";
        let d = dir("espera_ddl");
        let e = Engine::open(d.clone()).unwrap();
        // Longe dos spids dos testes em paralelo.
        e.next_spid.store(29_000, std::sync::atomic::Ordering::Relaxed);
        run(&e, &mut sess(&e, "sa", "master"), "CREATE LOGIN rev_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF").unwrap();
        let tables = |db: &str| {
            let cat = e.catalog.lock().unwrap();
            let mut all: Vec<String> = cat.tables_in_db(db).map(|t| format!("{}.{}:{}:{}", t.schema, t.name, t.columns.len(), t.indexes.len())).collect();
            all.sort();
            all.join("|")
        };
        // (DDL, erro de quem perdeu a permissão)
        let commands = [("DROP TABLE s.u", 3701), ("CREATE INDEX ix ON s.u(v)", 1088), ("ALTER TABLE s.u ADD n int NULL", 4902),
            ("ALTER SCHEMA s2 TRANSFER s.u", 15151), ("EXEC sp_rename 's.u', 'u2'", 15247)];
        let mut n = 0;
        let mut wrong = Vec::new();
        for (sql, denied) in commands {
            // O UPDATE aberto segura a tabela; o GRANT aberto, só o nome (o ALTER TABLE não trava o nome).
            let opens: &[&str] = if sql.starts_with("ALTER TABLE") { &[UPDATE] } else { &[UPDATE, "GRANT SELECT ON s.u TO public"] };
            for open in opens {
                for (change, ok) in [("REVOKE CONTROL ON SCHEMA::s FROM rev_a", false), ("", true), ("GRANT REFERENCES ON SCHEMA::s TO public", true)] {
                    for begin in ["", "BEGIN TRANSACTION; "] {
                        n += 1;
                        let db = format!("t_ddl{n}");
                        run(&e, &mut sess(&e, "sa", "master"), &format!("CREATE DATABASE {db}")).unwrap();
                        let (mut sa, mut other) = (sess(&e, "sa", &db), sess(&e, "sa", &db));
                        for sql in ["CREATE SCHEMA s", "CREATE SCHEMA s2", "CREATE TABLE s.u(id int NOT NULL PRIMARY KEY, v int)", "INSERT s.u VALUES (1, 7)",
                            "CREATE USER rev_a FOR LOGIN rev_a", "GRANT CONTROL ON SCHEMA::s TO rev_a", "GRANT ALTER ON SCHEMA::s2 TO rev_a"]
                        {
                            run(&e, &mut sa, sql).unwrap();
                        }
                        let before = tables(&db);
                        run(&e, &mut sa, &format!("BEGIN TRANSACTION; {open}")).unwrap();
                        let (waited, got) = std::thread::scope(|scope| {
                            let waiter = scope.spawn(|| {
                                let mut a = sess(&e, "rev_a", &db);
                                let got = run(&e, &mut a, &format!("SET LOCK_TIMEOUT 60000; {begin}{sql}")).map(|_| ()).map_err(|x| x.0);
                                if got.is_ok() && !begin.is_empty() {
                                    run(&e, &mut a, "COMMIT").unwrap();
                                }
                                // Recusado fora de transação, o DDL não fica com trava: outra sessão mexe na tabela sem esperar.
                                if got.is_err() && begin.is_empty() {
                                    run(&e, &mut sess(&e, "sa", &db), "SET LOCK_TIMEOUT 0; BEGIN TRANSACTION; ALTER TABLE s.u ADD z int NULL; ROLLBACK").unwrap();
                                }
                                e.close_session(&mut a);
                                got
                            });
                            let waited = crate::tests::entrou_na_fila(&e, || waiter.is_finished());
                            if !change.is_empty() {
                                run(&e, &mut other, change).unwrap();
                            }
                            run(&e, &mut sa, "COMMIT").unwrap();
                            (waited, waiter.join().unwrap())
                        });
                        let after = tables(&db);
                        let expected = if ok { Ok(()) } else { Err(denied) };
                        if !waited || got != expected || (after != before) != ok {
                            wrong.push(format!("{begin}{sql} | {open} | {change}: esperou {waited}, deu {got:?} em vez de {expected:?}, ficou {after}"));
                        }
                        for s in [&mut sa, &mut other] { e.close_session(s); }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{} casos errados:\n{}", wrong.len(), wrong.join("\n"));
        drop(e);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sec_procedure_temporaria_nao_encadeia_propriedade() {
        // `#p` vive no tempdb: o corpo roda com a permissão de quem chama. Com EXECUTE no banco ou no schema (grant comum de
        // aplicação), `CREATE PROCEDURE #p AS SELECT seg ..` lia a tabela sem SELECT (NEO3A r17, hipótese confirmada em teste).
        let d = dir("tmpproc");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE DATABASE t_tp", "CREATE LOGIN tp_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_tp");
        for sql in ["CREATE TABLE dbo.seg(id int, seg varchar(10))", "INSERT dbo.seg VALUES (1,'s')", "CREATE USER tp_a FOR LOGIN tp_a"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut a = sess(&e, "tp_a", "t_tp");
        assert!(run(&e, &mut a, "CREATE PROCEDURE #p2 AS SELECT seg FROM dbo.seg").is_ok());
        // a função escalar do usuário exige EXECUTE (229 sem ele) e passa com o EXECUTE do banco: sem 229 falso para quem tem a permissão
        run(&e, &mut sa, "CREATE FUNCTION dbo.f1() RETURNS int AS BEGIN RETURN 1 END").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT dbo.f1()").map_err(|x| x.0), Err(229));
        run(&e, &mut sa, "GRANT EXECUTE TO tp_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT dbo.f1()").unwrap(), vec![vec!["1".to_string()]]);
        assert_eq!(run(&e, &mut a, "EXEC #p2").map_err(|x| x.0), Err(229));
        run(&e, &mut sa, "GRANT EXECUTE ON SCHEMA::dbo TO tp_a").unwrap();
        assert_eq!(run(&e, &mut a, "EXEC #p2").map_err(|x| x.0), Err(229));
        // `#p` que chama procedure permanente: confere o EXECUTE nela, e o corpo dela encadeia (lê a tabela sem SELECT do chamador)
        run(&e, &mut sa, "CREATE PROCEDURE dbo.q AS SELECT seg FROM dbo.seg").unwrap();
        assert!(run(&e, &mut a, "CREATE PROCEDURE #p4 AS EXEC dbo.q").is_ok());
        assert_eq!(run(&e, &mut a, "EXEC #p4").unwrap(), vec![vec!["s".to_string()]]);
        run(&e, &mut sa, "DENY EXECUTE ON dbo.q TO tp_a").unwrap();
        assert_eq!(run(&e, &mut a, "EXEC #p4").map_err(|x| x.0), Err(229));
        run(&e, &mut sa, "REVOKE EXECUTE ON dbo.q FROM tp_a").unwrap();
        // o que o login pode ler segue funcionando pela procedure temporária, e com SELECT concedido ela lê a tabela
        assert!(run(&e, &mut a, "CREATE PROCEDURE #p3 AS SELECT 7").is_ok());
        assert_eq!(run(&e, &mut a, "EXEC #p3").unwrap(), vec![vec!["7".to_string()]]);
        run(&e, &mut sa, "GRANT SELECT ON dbo.seg TO tp_a").unwrap();
        assert_eq!(run(&e, &mut a, "EXEC #p2").unwrap(), vec![vec!["s".to_string()]]);
        // sysadmin cria e executa sem restrição
        run(&e, &mut sa, "CREATE PROCEDURE #ps AS SELECT seg FROM dbo.seg").unwrap();
        assert_eq!(run(&e, &mut sa, "EXEC #ps").unwrap(), vec![vec!["s".to_string()]]);
        e.close_session(&mut a);
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sec_dbcc_passa_para_db_owner_e_ddladmin() {
        // o lado permitido da conferência de DBCC (NEO3A r17): db_owner roda tudo; db_ddladmin roda CHECKIDENT, mas não o que
        // verifica ou encolhe o banco inteiro (o CHECKTABLE do casSQL devolve a contagem de linhas de todas as tabelas)
        let d = dir("dbccown");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in [
            "CREATE DATABASE t_dbcc",
            "CREATE LOGIN dbc_o WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "CREATE LOGIN dbc_d WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_dbcc");
        for sql in [
            "CREATE USER dbc_o FOR LOGIN dbc_o",
            "CREATE USER dbc_d FOR LOGIN dbc_d",
            "ALTER ROLE db_owner ADD MEMBER dbc_o",
            "ALTER ROLE db_ddladmin ADD MEMBER dbc_d",
            "CREATE TABLE dbo.idt (id int IDENTITY(1,1), v int)",
            "INSERT dbo.idt (v) VALUES (1)",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut o = sess(&e, "dbc_o", "t_dbcc");
        let mut dd = sess(&e, "dbc_d", "t_dbcc");
        run(&e, &mut o, "DBCC CHECKTABLE('dbo.idt')").unwrap();
        run(&e, &mut o, "DBCC SHRINKDATABASE(t_dbcc)").unwrap();
        run(&e, &mut o, "DBCC CHECKIDENT('dbo.idt', RESEED, 100)").unwrap();
        run(&e, &mut dd, "DBCC CHECKIDENT('dbo.idt', RESEED, 200)").unwrap();
        assert_eq!(run(&e, &mut dd, "DBCC CHECKTABLE('dbo.idt')").map_err(|x| x.0), Err(2571));
        assert_eq!(run(&e, &mut dd, "DBCC SHRINKDATABASE(t_dbcc)").map_err(|x| x.0), Err(2571));
        e.close_session(&mut o);
        e.close_session(&mut dd);
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sec_permissoes_de_banco_do_ddladmin() {
        let d = dir("permedida");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE DATABASE permedida", "USE permedida", "CREATE SCHEMA s9", "CREATE TABLE s9.t (id int)", "CREATE USER ddl WITHOUT LOGIN",
            "ALTER ROLE db_ddladmin ADD MEMBER ddl", "EXECUTE AS USER = 'ddl'"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let query = "SELECT permission_name FROM sys.fn_my_permissions(NULL, 'DATABASE') ORDER BY permission_name";
        assert_eq!(run(&e, &mut sa, query).unwrap(), [
            ["ALTER ANY ASSEMBLY"], ["ALTER ANY CONTRACT"], ["ALTER ANY MESSAGE TYPE"], ["ALTER ANY REMOTE SERVICE BINDING"],
            ["ALTER ANY ROUTE"], ["ALTER ANY SCHEMA"], ["ALTER ANY SERVICE"], ["ALTER LEDGER"], ["CONNECT"],
            ["CREATE AGGREGATE"], ["CREATE ASSEMBLY"],
            ["CREATE CONTRACT"], ["CREATE FUNCTION"], ["CREATE MESSAGE TYPE"], ["CREATE PROCEDURE"],
            ["CREATE QUEUE"], ["CREATE REMOTE SERVICE BINDING"], ["CREATE ROUTE"], ["CREATE SCHEMA"],
            ["CREATE SERVICE"], ["CREATE TABLE"], ["CREATE TYPE"], ["CREATE VIEW"], ["ENABLE LEDGER"], ["REFERENCES"],
        ]);
        for sql in ["CREATE TABLE dbo.l9 (id int) WITH (LEDGER=ON (APPEND_ONLY=ON))", "DROP TABLE dbo.l9",
            "CREATE TABLE dbo.t (id int)", "ALTER TABLE dbo.t ADD v int", "DROP TABLE dbo.t", "DROP TABLE s9.t", "DROP SCHEMA s9", "REVERT"] {
            run(&e, &mut sa, sql).unwrap();
        }
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn sec_ddladmin_enxerga_objetos_sem_view_definition() {
        let d = dir("ddladmin_metadados");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE DATABASE permedida", "USE permedida", "CREATE SCHEMA s9", "CREATE TABLE s9.t (id int)",
            "CREATE VIEW s9.v AS SELECT id FROM s9.t", "CREATE USER ddl9 WITHOUT LOGIN",
            "ALTER ROLE db_ddladmin ADD MEMBER ddl9", "EXECUTE AS USER = 'ddl9'"] {
            run(&e, &mut sa, sql).unwrap();
        }
        assert_eq!(run(&e, &mut sa, "SELECT permission_name FROM sys.fn_my_permissions('s9', 'SCHEMA') ORDER BY 1").unwrap(),
            [["ALTER"], ["CREATE SEQUENCE"], ["REFERENCES"]]);
        assert_eq!(run(&e, &mut sa, "SELECT permission_name FROM sys.fn_my_permissions('s9.t', 'OBJECT') WHERE subentity_name = '' ORDER BY 1").unwrap(),
            [["ALTER"], ["REFERENCES"]]);
        assert_eq!(run(&e, &mut sa, "SELECT name FROM sys.objects WHERE name IN ('t', 'v') ORDER BY 1").unwrap(), [["t"], ["v"]]);
        assert!(run(&e, &mut sa, "SELECT OBJECT_DEFINITION(OBJECT_ID('s9.v'))").unwrap()[0][0].contains("SELECT id FROM s9.t"));
        assert!(run(&e, &mut sa, "EXEC sp_helptext 's9.v'").unwrap().concat().concat().contains("SELECT id FROM s9.t"));
        e.close_session(&mut sa);
        drop(e);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn sec_cte_com_o_nome_de_uma_tabela() {
        // Numa CTE comum o nome dentro do corpo é a TABELA (a execução só registra a CTE depois de calcular o corpo): `WITH seg AS
        // (SELECT * FROM seg) SELECT * FROM seg` lia `seg` sem SELECT, porque a conferência registrava o nome da CTE antes do corpo.
        // Na CTE recursiva a âncora também lê a tabela e só o ramo recursivo enxerga a CTE (NEO3B r17, revisão da correção do 229 falso).
        let d = dir("ctebind");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE DATABASE t_cb", "CREATE LOGIN cb_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_cb");
        for sql in [
            "CREATE TABLE dbo.seg(id int, nome varchar(10), seg varchar(10))",
            "INSERT dbo.seg VALUES (1,'a','SEGREDO')",
            "CREATE TABLE dbo.dst2(s varchar(10))",
            "CREATE USER cb_a FOR LOGIN cb_a",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.dst2 TO cb_a",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut a = sess(&e, "cb_a", "t_cb");
        for q in [
            "WITH seg AS (SELECT * FROM seg) SELECT * FROM seg",
            "WITH seg AS (SELECT id, seg FROM seg) SELECT seg FROM seg",
            "WITH seg AS (SELECT seg FROM seg UNION ALL SELECT seg FROM seg) SELECT * FROM seg",
            "WITH seg AS (SELECT seg FROM seg UNION ALL SELECT seg FROM seg WHERE 1 = 0) SELECT * FROM seg",
            "WITH seg AS (SELECT seg FROM seg) INSERT dbo.dst2 SELECT seg FROM seg",
            "WITH seg AS (SELECT seg FROM seg) UPDATE dbo.dst2 SET s = (SELECT TOP 1 seg FROM seg)",
            "WITH seg AS (SELECT seg FROM seg) DELETE dbo.dst2 WHERE s IN (SELECT seg FROM seg)",
        ] {
            let r = run(&e, &mut a, q).map_err(|x| x.0);
            assert!(matches!(r, Err(229) | Err(230)), "{q}: {r:?}");
        }
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.dst2").unwrap()[0][0], "0");
        // quem pode ler continua lendo: sysadmin, CTE em cadeia, CTE com o nome de uma tabela legível e CTE recursiva
        assert_eq!(
            run(&e, &mut sa, "WITH seg AS (SELECT * FROM seg) SELECT seg FROM seg").unwrap(),
            vec![vec!["SEGREDO".to_string()]]
        );
        run(&e, &mut sa, "INSERT dbo.dst2 VALUES ('x')").unwrap();
        for (q, esperado) in [
            ("WITH a AS (SELECT 1 AS x), b AS (SELECT x FROM a) SELECT x FROM b", vec![vec!["1".to_string()]]),
            ("WITH dst2 AS (SELECT 'c' AS s) SELECT s FROM dst2", vec![vec!["c".to_string()]]),
            (
                "WITH r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r ORDER BY n",
                vec![vec!["1".to_string()], vec!["2".to_string()], vec!["3".to_string()]],
            ),
            // CTE recursiva com o nome de uma tabela sem SELECT: o ramo recursivo lê a CTE, não a tabela
            (
                "WITH seg AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM seg WHERE n < 3) SELECT n FROM seg ORDER BY n",
                vec![vec!["1".to_string()], vec!["2".to_string()], vec!["3".to_string()]],
            ),
            ("WITH r AS (SELECT s FROM dbo.dst2 UNION ALL SELECT s FROM r WHERE 1 = 0) SELECT s FROM r", vec![vec!["x".to_string()]]),
        ] {
            assert_eq!(run(&e, &mut a, q).unwrap(), esperado, "{q}");
        }
        e.close_session(&mut a);
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sec_neo4_permissoes_da_rodada_r18() {
        // NEO4A e NEO4B r18 (anteriores à missão, corrigidos a pedido do usuário, salvo o 230 falso do ORDER BY, que é da missão)
        let d = dir("neo4");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in [
            "CREATE DATABASE t_n4",
            "CREATE LOGIN n4_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "CREATE LOGIN n4_d WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_n4");
        for sql in [
            "CREATE TABLE dbo.seg(id int, nome varchar(10), seg varchar(10))",
            "INSERT dbo.seg VALUES (1,'a','SEGREDO')",
            "CREATE TABLE dbo.u3(id int, seg varchar(10))",
            "INSERT dbo.u3 VALUES (1,'s3')",
            "CREATE TABLE dbo.dst(s varchar(10))",
            "CREATE USER n4_a FOR LOGIN n4_a",
            "CREATE USER n4_d FOR LOGIN n4_d",
            "ALTER ROLE db_ddladmin ADD MEMBER n4_d",
            "GRANT UPDATE, DELETE, INSERT ON dbo.u3 TO n4_a",
            "GRANT SELECT, INSERT ON dbo.dst TO n4_a",
            "CREATE FUNCTION dbo.f_s() RETURNS varchar(10) AS BEGIN RETURN (SELECT TOP 1 seg FROM dbo.seg) END",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut a = sess(&e, "n4_a", "t_n4");
        let mut dd = sess(&e, "n4_d", "t_n4");
        let nega = |r: Result<Vec<Vec<String>>, (i32, String)>, q: &str| {
            assert!(matches!(r, Err((229, _)) | Err((230, _))), "{q}: {r:?}");
        };

        // 1. UPDATE/DELETE: SELECT nas colunas que o SET e o WHERE leem, também dentro de subconsulta correlata
        for q in [
            "UPDATE dbo.u3 SET id = CASE WHEN seg LIKE 's%' THEN 1/0 ELSE 1 END",
            "UPDATE dbo.u3 SET id = (SELECT 1 WHERE u3.seg = 's3')",
        ] {
            nega(run(&e, &mut a, q), q);
        }
        assert!(run(&e, &mut a, "UPDATE dbo.u3 SET id = 5").is_ok());
        run(&e, &mut sa, "GRANT SELECT (id) ON dbo.u3 TO n4_a").unwrap();
        nega(run(&e, &mut a, "DELETE dbo.u3 WHERE seg = 'x'"), "DELETE WHERE seg");
        assert!(run(&e, &mut a, "DELETE dbo.u3 WHERE id = 99").is_ok());
        assert!(run(&e, &mut a, "UPDATE dbo.u3 SET id = id + 1").is_ok());
        assert_eq!(run(&e, &mut sa, "SELECT id, seg FROM dbo.u3").unwrap(), vec![vec!["6".to_string(), "s3".to_string()]]);

        // 2. função de usuário em DEFAULT, CHECK e coluna computada de #temp e de @t: EXECUTE de quem cria
        for q in [
            "CREATE TABLE #q (a int, b AS dbo.f_s())",
            "CREATE TABLE #d (a varchar(10) DEFAULT dbo.f_s(), b int)",
            "CREATE TABLE #c (a varchar(10) CHECK (dbo.f_s() LIKE 'X%'))",
            "DECLARE @t TABLE (a varchar(10) DEFAULT dbo.f_s(), b int)",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(229), "{q}");
        }
        // no lote, o 229 do DECLARE não declara `@t` e o INSERT seguinte dá 208: o segredo não sai
        let r = run(&e, &mut a, "DECLARE @t TABLE (a varchar(10) DEFAULT dbo.f_s(), b int); INSERT @t (b) VALUES (1); SELECT a FROM @t");
        assert!(!matches!(&r, Ok(rows) if rows.iter().flatten().any(|v| v == "SEGREDO")), "{r:?}");
        assert!(run(&e, &mut a, "CREATE TABLE #ok (a int DEFAULT 7, b AS a + 1)").is_ok());
        assert_eq!(
            run(&e, &mut a, "ALTER TABLE #ok ADD c varchar(10) DEFAULT dbo.f_s()").map_err(|x| x.0),
            Err(229)
        );
        run(&e, &mut sa, "GRANT EXECUTE ON dbo.f_s TO n4_a").unwrap();
        assert_eq!(
            run(&e, &mut a, "CREATE TABLE #q2 (a int, b AS dbo.f_s()); INSERT #q2 (a) VALUES (1); SELECT b FROM #q2").unwrap(),
            vec![vec!["SEGREDO".to_string()]]
        );
        run(&e, &mut sa, "REVOKE EXECUTE ON dbo.f_s FROM n4_a").unwrap();

        // 3. sp_addextendedproperty: ALTER no objeto, db_owner ou db_ddladmin
        let prop = |t: &str| format!("EXEC sp_addextendedproperty 'p_{t}', 'v', 'SCHEMA', 'dbo', 'TABLE', '{t}'");
        assert_eq!(run(&e, &mut a, &prop("seg")).map_err(|x| x.0), Err(15247));
        run(&e, &mut dd, &prop("seg")).unwrap();
        run(&e, &mut sa, "GRANT ALTER ON dbo.dst TO n4_a").unwrap();
        run(&e, &mut a, &prop("dst")).unwrap();

        // 4. `#p` de quem a criou roda sem EXECUTE no banco, com a permissão de quem chama
        run(&e, &mut a, "CREATE PROCEDURE #p7 AS SELECT 7").unwrap();
        assert_eq!(run(&e, &mut a, "EXEC #p7").unwrap(), vec![vec!["7".to_string()]]);
        run(&e, &mut a, "CREATE PROCEDURE #p8 AS SELECT seg FROM dbo.seg").unwrap();
        assert_eq!(run(&e, &mut a, "EXEC #p8").map_err(|x| x.0), Err(229));

        // 5. DBCC com a permissão do Learn
        for (q, n) in [
            ("DBCC TRACEON(3604)", 2571),
            ("DBCC OPENTRAN", 2571),
            ("DBCC FREEPROCCACHE", 2571),
            ("DBCC UPDATEUSAGE(0)", 2571),
            ("DBCC SHOWCONTIG('dbo.seg')", 2557),
            ("DBCC SHOW_STATISTICS('dbo.seg', ix)", 2557),
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(n), "{q}");
        }
        for q in ["DBCC USEROPTIONS", "DBCC TRACESTATUS(-1)", "DBCC SHOW_STATISTICS('dbo.dst', ix)"] {
            assert!(run(&e, &mut a, q).is_ok(), "{q}");
        }
        assert!(run(&e, &mut dd, "DBCC SHOWCONTIG('dbo.seg')").is_ok());
        assert_eq!(run(&e, &mut dd, "DBCC OPENTRAN").map_err(|x| x.0), Err(2571));
        // OPENTRAN e CHECKCONSTRAINTS conferem o banco CITADO (NEO5A r19): db_owner só de `t_n4o`, conectado em `t_n4`
        let mut sm = sess(&e, "sa", "master");
        run(&e, &mut sm, "CREATE DATABASE t_n4o").unwrap();
        let mut so = sess(&e, "sa", "t_n4o");
        for sql in ["CREATE TABLE dbo.k(id int CHECK (id > 0))", "CREATE USER n4_a FOR LOGIN n4_a", "ALTER ROLE db_owner ADD MEMBER n4_a"] {
            run(&e, &mut so, sql).unwrap();
        }
        assert!(run(&e, &mut a, "DBCC OPENTRAN('t_n4o')").is_ok());
        assert!(run(&e, &mut a, "DBCC CHECKCONSTRAINTS('t_n4o.dbo.k')").is_ok());
        assert_eq!(run(&e, &mut a, "DBCC OPENTRAN").map_err(|x| x.0), Err(2571));
        let mut ao = sess(&e, "n4_a", "t_n4o");
        assert_eq!(run(&e, &mut ao, "DBCC CHECKCONSTRAINTS('t_n4.dbo.seg')").map_err(|x| x.0), Err(2571));
        assert_eq!(run(&e, &mut ao, "DBCC OPENTRAN('t_n4')").map_err(|x| x.0), Err(2571));
        e.close_session(&mut ao);
        e.close_session(&mut so);
        e.close_session(&mut sm);
        run(&e, &mut sa, "DBCC TRACEON(3604)").unwrap();

        // 6. o log de erros: securityadmin, VIEW ANY ERROR LOG ou VIEW SERVER STATE
        assert_eq!(run(&e, &mut a, "EXEC xp_readerrorlog 0, 1").map_err(|x| x.0), Err(229));
        for (sql, number) in [("EXEC sp_readerrorlog 0", 27219), ("EXEC sp_enumerrorlogs", 27219), ("EXEC sp_cycle_errorlog", 229), ("EXEC msdb.dbo.sp_cycle_agent_errorlog", 229)] {
            assert_eq!(run(&e, &mut a, sql).map_err(|x| x.0), Err(number), "{sql}");
        }
        assert!(run(&e, &mut sa, "EXEC xp_readerrorlog 0, 1").is_ok());
        // ALTER SERVER STATE implica VIEW SERVER STATE: direto ou pelo processadmin, o log e o INPUTBUFFER de outra sessão passam
        // (229 e 2571 falsos no v31, NEO5B r19)
        let mut sm = sess(&e, "sa", "master");
        for sql in [
            "CREATE LOGIN n4_ass WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "GRANT ALTER SERVER STATE TO n4_ass",
            "CREATE LOGIN n4_pa WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "EXEC sp_addsrvrolemember 'n4_pa', 'processadmin'",
        ] {
            run(&e, &mut sm, sql).unwrap();
        }
        for login in ["n4_ass", "n4_pa"] {
            let mut s = sess(&e, login, "master");
            for q in ["EXEC xp_readerrorlog 0, 1", "DBCC INPUTBUFFER(1)"] {
                let r = run(&e, &mut s, q);
                assert!(r.is_ok(), "{login} {q}: {r:?}");
            }
            e.close_session(&mut s);
        }
        e.close_session(&mut sm);

        // 7 e 8. permissão de coluna: CHECKSUM(*) lê todas; ORDER BY por apelido da projeção não lê a coluna de mesmo nome
        run(&e, &mut sa, "GRANT SELECT (id, nome) ON dbo.seg TO n4_a").unwrap();
        nega(run(&e, &mut a, "SELECT nome, CHECKSUM(*) FROM dbo.seg"), "CHECKSUM(*)");
        nega(run(&e, &mut a, "SELECT BINARY_CHECKSUM(*) FROM dbo.seg"), "BINARY_CHECKSUM(*)");
        assert!(run(&e, &mut a, "SELECT id AS seg FROM dbo.seg ORDER BY seg").is_ok());
        assert!(run(&e, &mut a, "SELECT nome, (SELECT TOP 1 s AS seg FROM dbo.dst ORDER BY seg) AS q FROM dbo.seg").is_ok());
        nega(run(&e, &mut a, "SELECT id FROM dbo.seg ORDER BY seg"), "ORDER BY seg");

        e.close_session(&mut a);
        e.close_session(&mut dd);
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sec_neo5_declarados_corrigidos() {
        // declarados na 0.2.0 (anteriores à missão), corrigidos a pedido do usuário (2026-12-12)
        let d = dir("neo5");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        for sql in ["CREATE DATABASE t_n5", "CREATE LOGIN n5_a WITH PASSWORD='Abc12345', CHECK_POLICY=OFF"] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa = sess(&e, "sa", "t_n5");
        for sql in [
            "CREATE TABLE dbo.seg(id int, nome varchar(10), seg varchar(10))",
            "INSERT dbo.seg VALUES (1,'a','SEGREDO')",
            "CREATE TABLE dbo.aud(s varchar(10))",
            "CREATE TABLE dbo.tg(v int)",
            "CREATE TRIGGER dbo.tr_tg ON dbo.tg AFTER INSERT AS INSERT dbo.aud SELECT 'x' FROM inserted",
            "CREATE USER n5_a FOR LOGIN n5_a",
            "GRANT SELECT (id, nome) ON dbo.seg TO n5_a",
            "GRANT UPDATE, DELETE ON dbo.seg TO n5_a",
            "GRANT INSERT ON dbo.tg TO n5_a",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut a = sess(&e, "n5_a", "t_n5");
        // 1. SELECT em só algumas colunas vale como "alguma coluna"
        for q in [
            "SELECT COUNT(*) FROM dbo.seg",
            "DELETE dbo.seg WHERE 1 = 0",
            "UPDATE dbo.seg SET nome = 'w' WHERE 1 = 0",
            "UPDATE s SET nome = 'a' FROM dbo.seg s WHERE s.id = 1",
            "MERGE dbo.seg AS t USING (SELECT 1 AS k) AS s ON t.id = s.k WHEN MATCHED THEN UPDATE SET nome = 'a'",
            // 2. ORDER BY da união pelo apelido
            "SELECT id AS seg FROM dbo.seg UNION SELECT id FROM dbo.seg ORDER BY seg",
        ] {
            assert!(run(&e, &mut a, q).is_ok(), "{q}: {:?}", run(&e, &mut a, q));
        }
        // a coluna sem SELECT segue negada, inclusive na união
        for q in ["SELECT seg FROM dbo.seg", "SELECT seg FROM dbo.seg UNION SELECT nome FROM dbo.seg ORDER BY seg"] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(230), "{q}");
        }
        // DENY na única coluna com GRANT: nenhuma coluna sobra
        run(&e, &mut sa, "DENY SELECT (id, nome) ON dbo.seg TO n5_a").unwrap();
        assert_eq!(run(&e, &mut a, "SELECT COUNT(*) FROM dbo.seg").map_err(|x| x.0), Err(230));
        run(&e, &mut sa, "REVOKE SELECT (id, nome) ON dbo.seg FROM n5_a").unwrap();
        run(&e, &mut sa, "GRANT SELECT (id, nome) ON dbo.seg TO n5_a").unwrap();
        // 3. DBCC sem a permissão do Learn
        for q in [
            "DBCC CLONEDATABASE(t_n5, t_n5_c)",
            "DBCC FREESESSIONCACHE",
            "DBCC SQLPERF(LOGSPACE)",
            "DBCC FLUSHAUTHCACHE",
            "DBCC LOGINFO",
            "DBCC DBINFO",
            "DBCC MEMORYSTATUS",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(2571), "{q}");
        }
        // 4. trigger encadeia: a auditoria é gravada sem INSERT do login nela
        assert!(run(&e, &mut a, "INSERT dbo.tg VALUES (1)").is_ok());
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.aud").unwrap()[0][0], "1");
        // 5. `SET @v = coluna = expressão` grava a coluna e a variável
        let r = run(&e, &mut sa, "CREATE TABLE #z(id int, s varchar(5)); INSERT #z VALUES (1,'a'); DECLARE @v int, @w varchar(5); UPDATE #z SET @v = id = 5; UPDATE #z SET @w = s = 'b'; SELECT @v, @w, id, s FROM #z").unwrap();
        assert_eq!(r.last().unwrap(), &vec!["5".to_string(), "b".into(), "5".into(), "b".into()]);
        // 6. WITH EXECUTE AS em procedure e WITH ... em trigger
        run(&e, &mut sa, "CREATE PROCEDURE dbo.p_ea WITH EXECUTE AS OWNER AS SELECT 1 AS um").unwrap();
        assert_eq!(run(&e, &mut sa, "EXEC dbo.p_ea").unwrap(), vec![vec!["1".to_string()]]);
        run(&e, &mut sa, "CREATE TRIGGER dbo.tr_ea ON dbo.aud WITH EXECUTE AS OWNER AFTER INSERT AS SELECT 1 AS um").unwrap();
        // 8. ALTER TABLE em #temp: ADD coluna (com DEFAULT NOT NULL nas linhas existentes), ADD CONSTRAINT DEFAULT, DROP COLUMN
        let r = run(
            &e,
            &mut sa,
            "CREATE TABLE #at(a int); INSERT #at VALUES (1); ALTER TABLE #at ADD b int NULL; ALTER TABLE #at ADD c int NOT NULL DEFAULT 7; \
             ALTER TABLE #at ADD CONSTRAINT df_at DEFAULT 6 FOR a; INSERT #at (b, c) VALUES (2, 3); ALTER TABLE #at DROP COLUMN b; \
             SELECT a, c FROM #at ORDER BY c",
        )
        .unwrap();
        assert_eq!(r, vec![vec!["6".to_string(), "3".into()], vec!["1".to_string(), "7".into()]]);
        assert_eq!(run(&e, &mut sa, "ALTER TABLE #at ADD a int").map_err(|x| x.0), Err(2705));
        // 9. OUTPUT INTO: pelas colunas citadas e convertido ao tipo do destino
        for sql in ["CREATE TABLE dbo.lg(n int, s varchar(3))", "CREATE TABLE dbo.src(id int)"] {
            run(&e, &mut sa, sql).unwrap();
        }
        run(&e, &mut sa, "INSERT dbo.src (id) OUTPUT inserted.id INTO dbo.lg(s) VALUES (12)").unwrap();
        assert_eq!(run(&e, &mut sa, "SELECT n, s FROM dbo.lg WHERE s = '12'").unwrap(), vec![vec!["NULL".to_string(), "12".into()]]);
        assert_eq!(
            run(&e, &mut sa, "INSERT dbo.src (id) OUTPUT 'abcdef' INTO dbo.lg(s) VALUES (1)").map_err(|x| x.0),
            Err(2628)
        );
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.lg").unwrap()[0][0], "1");
        // 10. CTE como alvo de UPDATE/DELETE: só as linhas da CTE; com o nome da própria tabela, 252
        for sql in ["CREATE TABLE dbo.ct(id int, v varchar(5))", "INSERT dbo.ct VALUES (1,'a'),(2,'b'),(3,'c')"] {
            run(&e, &mut sa, sql).unwrap();
        }
        run(&e, &mut sa, "WITH c AS (SELECT id, v AS w FROM dbo.ct WHERE id = 2) UPDATE c SET w = 'X'").unwrap();
        run(&e, &mut sa, "WITH c AS (SELECT * FROM dbo.ct WHERE id = 3) DELETE c").unwrap();
        assert_eq!(
            run(&e, &mut sa, "SELECT id, v FROM dbo.ct ORDER BY id").unwrap(),
            vec![vec!["1".to_string(), "a".into()], vec!["2".to_string(), "X".into()]]
        );
        assert_eq!(run(&e, &mut sa, "WITH ct AS (SELECT * FROM ct WHERE id = 2) UPDATE ct SET v = 'Y'").map_err(|x| x.0), Err(252));
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM dbo.ct WHERE v = 'Y'").unwrap()[0][0], "0");
        // a CTE não fura a permissão: UPDATE na tabela base continua exigido
        assert_eq!(
            run(&e, &mut a, "WITH c AS (SELECT id FROM dbo.ct) UPDATE c SET id = 9").map_err(|x| x.0),
            Err(229)
        );
        // 11. `#p` só na sessão que a criou; outra sessão recebe 2812 e o catálogo não a guarda
        run(&e, &mut sa, "CREATE PROCEDURE #pt AS SELECT 5 AS v").unwrap();
        assert_eq!(run(&e, &mut sa, "EXEC #pt").unwrap(), vec![vec!["5".to_string()]]);
        let mut sa2 = sess(&e, "sa", "t_n5");
        assert_eq!(run(&e, &mut sa2, "EXEC #pt").map_err(|x| x.0), Err(2812));
        run(&e, &mut sa2, "CREATE PROCEDURE #pt AS SELECT 6 AS v").unwrap();
        assert_eq!(run(&e, &mut sa2, "EXEC #pt").unwrap(), vec![vec!["6".to_string()]]);
        assert_eq!(run(&e, &mut sa, "SELECT COUNT(*) FROM sys.procedures WHERE name LIKE '#%'").unwrap()[0][0], "0");
        run(&e, &mut sa2, "DROP PROCEDURE #pt").unwrap();
        assert_eq!(run(&e, &mut sa, "EXEC #pt").unwrap(), vec![vec!["5".to_string()]]);
        e.close_session(&mut sa2);
        // 12. metadados: o login vê só os objetos com alguma permissão (ou VIEW DEFINITION) e só a própria sessão
        for sql in [
            "CREATE TABLE dbo.oculta(x int)",
            "CREATE VIEW dbo.v_oc AS SELECT x FROM dbo.oculta",
            "CREATE PROCEDURE dbo.p_oc AS SELECT 1 AS um",
        ] {
            run(&e, &mut sa, sql).unwrap();
        }
        let mut sa3 = sess(&e, "sa", "t_n5");
        let um = |r: Result<Vec<Vec<String>>, (i32, String)>| r.unwrap()[0][0].clone();
        for (q, n) in [
            ("SELECT COUNT(*) FROM sys.tables WHERE name = 'oculta'", "0"),
            ("SELECT COUNT(*) FROM sys.tables WHERE name = 'seg'", "1"),
            ("SELECT COUNT(*) FROM sys.objects WHERE name IN ('v_oc', 'p_oc', 'oculta')", "0"),
            ("SELECT COUNT(*) FROM sys.columns WHERE name = 'x'", "0"),
            ("SELECT COUNT(*) FROM sys.sql_modules WHERE definition LIKE '%oculta%'", "0"),
            ("SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_NAME IN ('oculta', 'v_oc')", "0"),
            ("SELECT COUNT(*) FROM INFORMATION_SCHEMA.ROUTINES WHERE ROUTINE_NAME = 'p_oc'", "0"),
            ("SELECT COUNT(*) FROM sys.dm_exec_sessions", "1"),
        ] {
            assert_eq!(um(run(&e, &mut a, q)), n, "{q}");
        }
        assert_eq!(um(run(&e, &mut a, "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.v_oc'))")), "NULL");
        assert_eq!(run(&e, &mut a, "EXEC sp_helptext 'dbo.v_oc'").map_err(|x| x.0), Err(15009));
        // o sysadmin vê tudo; VIEW DEFINITION libera o texto
        assert_eq!(um(run(&e, &mut sa, "SELECT COUNT(*) FROM sys.objects WHERE name IN ('v_oc', 'p_oc', 'oculta')")), "3");
        assert_ne!(um(run(&e, &mut sa, "SELECT COUNT(*) FROM sys.dm_exec_sessions")), "1");
        run(&e, &mut sa, "GRANT VIEW DEFINITION ON dbo.v_oc TO n5_a").unwrap();
        assert_ne!(um(run(&e, &mut a, "SELECT OBJECT_DEFINITION(OBJECT_ID('dbo.v_oc'))")), "NULL");
        assert!(run(&e, &mut a, "EXEC sp_helptext 'dbo.v_oc'").is_ok());
        e.close_session(&mut sa3);
        // 7. subconsulta em DEFAULT, CHECK e computada: 1046
        for q in [
            "CREATE TABLE #t1(a int, b varchar(10) DEFAULT (SELECT TOP 1 seg FROM dbo.seg))",
            "CREATE TABLE dbo.t2(a int CHECK (a > (SELECT 1)))",
            "CREATE TABLE dbo.t3(a int, b AS (SELECT 1))",
        ] {
            assert_eq!(run(&e, &mut sa, q).map_err(|x| x.0), Err(1046), "{q}");
        }
        e.close_session(&mut a);
        e.close_session(&mut sa);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sec_tde_and_login_lockout_rules() {
        assert_eq!(tde_action("SET ENCRYPTION ON"), Some(true));
        assert_eq!(tde_action("SET ENCRYPTION OFF"), Some(false));
        assert_eq!(tde_action("SET RECOVERY FULL"), None);
        assert_eq!(tde_action("MODIFY NAME EQ ENCRYPTION"), None);
        let d = dir("lock");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        // Sem cifra real, o servidor não pode se declarar cifrado, nem com a marca gravada por versão anterior.
        run(&e, &mut sa, "CREATE DATABASE tde_x").unwrap();
        assert_eq!(run(&e, &mut sa, "ALTER DATABASE tde_x SET ENCRYPTION ON").map_err(|x| x.0), Err(33106));
        for option in ["= ON", "SUSPEND", "RESUME"] {
            assert_eq!(run(&e, &mut sa, &format!("ALTER DATABASE tde_x SET ENCRYPTION {option}")).map_err(|x| x.0), Err(33106), "{option}");
        }
        assert!(e.auth.encrypted_databases().is_empty());
        e.auth.set_database_encryption("tde_x", true).unwrap();
        let keys = e.execute_in_session(&mut sa, "SELECT * FROM sys.dm_database_encryption_keys").unwrap();
        assert!(keys.rows.is_empty());
        run(&e, &mut sa, "ALTER DATABASE tde_x SET ENCRYPTION OFF").unwrap();
        assert!(e.auth.encrypted_databases().is_empty());
        run(&e, &mut sa, "CREATE LOGIN tsec_off WITH PASSWORD='Abc12345', CHECK_POLICY=OFF").unwrap();
        for _ in 0..8 {
            assert!(e.auth.authenticate("tsec_off", "x").unwrap_err().to_string().contains("18456"));
        }
        assert!(e.auth.authenticate("tsec_off", "Abc12345").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Confere cada `(login, banco, comando, erro)`; erro 0 = funciona. Sessão nova por caso, todos avaliados antes de falhar.
    fn casos(e: &Engine, lista: &[(&str, &str, &str, i32)]) {
        let erradas: Vec<String> = lista
            .iter()
            .filter_map(|(login, db, sql, esperado)| {
                let r = run(e, &mut sess(e, login, db), sql);
                let n = r.as_ref().map_or_else(|x| x.0, |_| 0);
                (n != *esperado).then(|| format!("{login}@{db}: {sql}\n   esperado {esperado}, veio {r:?}"))
            })
            .collect();
        assert!(erradas.is_empty(), "\n{}", erradas.join("\n"));
    }

    fn prepara(e: &Engine, db: &str, comandos: &[&str]) {
        for sql in comandos {
            run(e, &mut sess(e, "sa", db), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
        }
    }

    /// `fa` e `fb` do mesmo dono: `dona` é db_owner de `fa` e não entra em `fb`; `leitora` só tem EXECUTE em `fa` e o que se
    /// concede a ela em `fb`. Resultados medidos no SQL Server 2025 com TRUSTWORTHY e DB_CHAINING desligados.
    fn dois_bancos(tag: &str) -> Engine {
        let e = Engine::open(dir(tag)).unwrap();
        prepara(&e, "master", &[
            "CREATE DATABASE fa", "CREATE DATABASE fb",
            "CREATE LOGIN dona WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "CREATE LOGIN leitora WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "CREATE LOGIN ddl WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
        ]);
        prepara(&e, "fa", &[
            "CREATE USER dona FOR LOGIN dona", "ALTER ROLE db_owner ADD MEMBER dona", "CREATE USER leitora FOR LOGIN leitora",
            "CREATE USER ddl FOR LOGIN ddl", "ALTER ROLE db_ddladmin ADD MEMBER ddl",
            "CREATE TABLE dbo.t (id int, v int)", "INSERT dbo.t VALUES (1, 7)",
            "GRANT EXECUTE ON SCHEMA::dbo TO leitora",
        ]);
        prepara(&e, "fb", &[
            "CREATE USER leitora FOR LOGIN leitora", "CREATE TABLE dbo.t (id int, v int)", "INSERT dbo.t VALUES (1, 20)",
            "CREATE TABLE dbo.priv (id int, v int)", "INSERT dbo.priv VALUES (1, 99)", "CREATE PROCEDURE dbo.p AS SELECT 1",
        ]);
        prepara(&e, "msdb", &["CREATE TABLE dbo.xq (id int, v int)", "INSERT dbo.xq VALUES (1, 10)", "CREATE PROCEDURE dbo.pxq AS SELECT 1"]);
        e
    }

    // Permissão em tipo de tabela e tipo apelido, medida no SQL Server 2025.
    #[test]
    fn sec_permissao_em_tipo_de_tabela_e_apelido() {
        let e = Engine::open(dir("tipo_perm")).unwrap();
        prepara(&e, "master", &["CREATE DATABASE tp", "CREATE LOGIN u WITH PASSWORD='Abc12345', CHECK_POLICY=OFF"]);
        let sa = |sql: &str| prepara(&e, "tp", &[sql]);
        for sql in [
            "CREATE USER u FOR LOGIN u", "CREATE SCHEMA s", "CREATE TYPE s.lista AS TABLE(a int)", "CREATE TYPE s.apelido FROM int",
            "CREATE TABLE s.tab(c s.apelido)", "CREATE PROCEDURE s.p_interno AS BEGIN DECLARE @x s.lista; INSERT @x VALUES (1) END",
            "CREATE PROCEDURE s.p_param @l s.lista READONLY AS SELECT COUNT(*) FROM @l",
            "CREATE PROCEDURE s.p_apelido @l s.apelido AS SELECT @l",
            "CREATE FUNCTION s.f_param(@l s.lista READONLY) RETURNS int AS BEGIN RETURN (SELECT COUNT(*) FROM @l) END",
            "CREATE PROCEDURE s.p_dinamico AS EXEC('DECLARE @x s.lista')",
            "GRANT EXECUTE ON OBJECT::s.p_interno TO u; GRANT EXECUTE ON OBJECT::s.p_param TO u; GRANT EXECUTE ON OBJECT::s.p_apelido TO u",
            "GRANT EXECUTE ON OBJECT::s.f_param TO u; GRANT EXECUTE ON OBJECT::s.p_dinamico TO u; GRANT SELECT ON s.tab TO u",
        ] {
            sa(sql);
        }
        const DECLARA: &str = "DECLARE @x s.lista";
        let declara = |erro: i32| casos(&e, &[("u", "tp", DECLARA, erro)]);
        casos(&e, &[
            ("u", "tp", DECLARA, 229), ("sa", "tp", DECLARA, 0), ("u", "tp", "EXEC s.p_interno", 0), ("u", "tp", "EXEC s.p_param", 0),
            ("u", "tp", "EXEC s.p_apelido 1", 0), ("u", "tp", "SELECT s.f_param(DEFAULT)", 0), ("u", "tp", "DECLARE @a s.apelido", 0),
            ("u", "tp", "SELECT c FROM s.tab", 0), ("u", "tp", "DECLARE @t TABLE(c s.apelido)", 0), ("u", "tp", "EXEC s.p_dinamico", 229),
        ]);
        for tipo in ["s.lista", "s.apelido"] {
            for perm in ["EXECUTE", "REFERENCES", "CONTROL", "TAKE OWNERSHIP", "VIEW DEFINITION"] {
                for verbo in ["GRANT", "DENY", "REVOKE"] {
                    sa(&format!("{verbo} {perm} ON TYPE::{tipo} TO u"));
                }
            }
        }
        for (concede, erro) in [
            ("GRANT REFERENCES ON TYPE::s.lista", 229), ("GRANT EXECUTE ON TYPE::s.lista", 0), ("GRANT CONTROL ON TYPE::s.lista", 0),
            ("GRANT EXECUTE ON SCHEMA::s", 0), ("GRANT CONTROL ON SCHEMA::s", 0), ("GRANT ALTER ON SCHEMA::s", 229),
            ("GRANT REFERENCES ON SCHEMA::s", 229), ("GRANT EXECUTE", 0),
        ] {
            sa(&format!("{concede} TO u"));
            declara(erro);
            sa(&format!("{} TO u", concede.replace("GRANT", "REVOKE")));
        }
        for (concede, nega) in [
            ("GRANT EXECUTE ON TYPE::s.lista", "DENY EXECUTE ON SCHEMA::s"), ("GRANT EXECUTE ON SCHEMA::s", "DENY EXECUTE ON TYPE::s.lista"),
            ("GRANT EXECUTE", "DENY EXECUTE ON SCHEMA::s"), ("GRANT EXECUTE ON TYPE::s.lista", "DENY CONTROL ON SCHEMA::s"),
        ] {
            sa(&format!("{concede} TO u; {nega} TO u"));
            declara(229);
            sa(&format!("{} TO u; {} TO u", concede.replace("GRANT", "REVOKE"), nega.replace("DENY", "REVOKE")));
        }
        sa("ALTER AUTHORIZATION ON SCHEMA::s TO u");
        declara(0);
        sa("DENY EXECUTE ON TYPE::s.lista TO public");
        declara(229);
        sa("REVOKE EXECUTE ON TYPE::s.lista TO public");
        sa("ALTER AUTHORIZATION ON SCHEMA::s TO dbo");

        sa("CREATE FUNCTION s.f_linha(@l s.lista READONLY) RETURNS TABLE AS RETURN (SELECT COUNT(*) n FROM @l)");
        sa("CREATE FUNCTION s.f_multi(@l s.lista READONLY) RETURNS @r TABLE(n int) AS BEGIN INSERT @r SELECT COUNT(*) FROM @l RETURN END");
        for sql in ["SELECT s.f_param(DEFAULT)", "SELECT n FROM s.f_linha(DEFAULT)", "SELECT n FROM s.f_multi(DEFAULT)"] {
            assert_eq!(run(&e, &mut sess(&e, "sa", "tp"), sql).unwrap(), vec![vec!["0".to_string()]], "{sql}");
        }
        // A função recebe as linhas da variável passada, seja qual for o nome dela; `DEFAULT` é a tabela vazia.
        sa("CREATE FUNCTION s.f_h(@l s.lista READONLY) RETURNS int AS BEGIN RETURN s.f_param(@l) * 10 + s.f_param(DEFAULT) END");
        sa("CREATE FUNCTION s.f_dois(@a s.lista READONLY, @l s.lista READONLY) RETURNS int AS BEGIN RETURN (SELECT COUNT(*) FROM @a) * 10 + (SELECT COUNT(*) FROM @l) END");
        sa("CREATE FUNCTION s.f_erro(@l s.lista READONLY) RETURNS int AS BEGIN RETURN 1 / 0 END");
        sa("CREATE TABLE s.t3(id int); INSERT s.t3 VALUES(1),(2),(3); GRANT EXECUTE ON OBJECT::s.f_param TO u; GRANT SELECT ON OBJECT::s.f_linha TO u; GRANT SELECT ON OBJECT::s.f_multi TO u");
        const LISTAS: &str = "DECLARE @l s.lista, @o s.lista; INSERT @l VALUES(1); INSERT @o VALUES(1),(2),(3); ";
        let linhas = |login: &str, sql: &str| run(&e, &mut sess(&e, login, "tp"), &format!("{LISTAS}{sql}"))
            .map(|r| r.into_iter().map(|row| row.join(",")).collect::<Vec<_>>().join(";")).map_err(|x| x.0);
        for (sql, esperado) in [
            ("SELECT s.f_param(@l), s.f_param(@o), s.f_param(DEFAULT)", "1,3,0"),
            ("SELECT (SELECT n FROM s.f_linha(@l)), (SELECT n FROM s.f_linha(@o))", "1,3"),
            ("SELECT (SELECT n FROM s.f_multi(@l)), (SELECT n FROM s.f_multi(@o))", "1,3"),
            ("SELECT s.f_h(@o), s.f_dois(@l, @o), s.f_dois(@o, @o), (SELECT COUNT(*) FROM @l), (SELECT COUNT(*) FROM @o)", "30,13,33,1,3"),
            ("SELECT id, s.f_param(@o) FROM s.t3 ORDER BY id", "1,3;2,3;3,3"),
            ("SELECT a, s.f_param(@o) FROM @o ORDER BY a", "1,3;2,3;3,3"),
            ("UPDATE @o SET a = s.f_param(@o); SELECT SUM(a), COUNT(*) FROM @o", "9,3"),
            ("BEGIN TRY SELECT s.f_erro(@o) x INTO #e END TRY BEGIN CATCH END CATCH; SELECT COUNT(*), (SELECT COUNT(*) FROM @l) FROM @o", "3,1"),
        ] {
            assert_eq!(linhas("sa", sql), Ok(esperado.to_string()), "{sql}");
        }
        // O mesmo vale para parâmetro escalar: o resultado de uma chamada não serve para a outra.
        sa("CREATE FUNCTION s.f_ate(@n int) RETURNS int AS BEGIN RETURN (SELECT COUNT(*) FROM s.t3 WHERE id <= @n) END");
        assert_eq!(linhas("sa", "SELECT id, s.f_ate(id) FROM s.t3 ORDER BY id"), Ok("1,1;2,2;3,3".to_string()));
        for sql in ["SELECT s.f_param(NULL)", "SELECT s.f_param(1)", "DECLARE @t TABLE(a int); SELECT s.f_param(@t)", "DECLARE @t TABLE(a int); SELECT n FROM s.f_linha(@t)"] {
            assert_eq!(linhas("sa", sql), Err(206), "{sql}");
        }
        for (sql, esperado) in [("SELECT s.f_param(@o)", Err(229)), ("SELECT n FROM s.f_linha(@o)", Ok("3".to_string())), ("SELECT n FROM s.f_multi(@o)", Err(229))] {
            assert_eq!(linhas("sa", &format!("EXECUTE AS USER='u'; {sql}")), esperado, "u: {sql}");
        }

        // Passar valor a parâmetro de tabela pede EXECUTE no tipo, mesmo com a variável declarada antes do EXECUTE AS.
        let passa = |erro: i32| {
            casos(&e, &[
                ("sa", "tp", "DECLARE @l s.lista; EXECUTE AS USER='u'; EXEC s.p_param @l", erro),
                ("sa", "tp", "DECLARE @l s.lista; EXECUTE AS USER='u'; EXEC sp_executesql N'SELECT 1', N'@l s.lista READONLY', @l", erro),
                ("u", "tp", "EXEC sp_executesql N'SELECT 1', N'@l s.lista READONLY'", erro),
                ("u", "tp", "EXEC s.p_param", 0),
                ("u", "tp", "EXEC s.p_passa", 0),
            ])
        };
        sa("CREATE PROCEDURE s.p_passa AS BEGIN DECLARE @l s.lista; EXEC s.p_param @l END");
        sa("GRANT EXECUTE ON OBJECT::s.p_passa TO u; GRANT EXECUTE ON OBJECT::s.p_param TO u");
        passa(229);
        sa("GRANT EXECUTE ON TYPE::s.lista TO u");
        passa(0);
        sa("REVOKE EXECUTE ON TYPE::s.lista TO u");

        // TVP pela rede, para procedure e para texto SQL.
        let tvp = || SqlValue::Bytes(b"\x01CASTVP\x01\x01\x00\x01\x01\x02\x00\x00\x0023\x00".to_vec());
        let rede = [
            ("s.p_param", vec![(Some("@l".to_string()), tvp(), false)]),
            ("sp_executesql", vec![
                (Some("@stmt".to_string()), SqlValue::String("SELECT COUNT(*) FROM @l".into()), false),
                (Some("@params".to_string()), SqlValue::String("@l s.lista READONLY".into()), false),
                (Some("@l".to_string()), tvp(), false),
            ]),
        ];
        for erro in [229, 0] {
            sa(if erro == 0 { "GRANT EXECUTE ON TYPE::s.lista TO u" } else { "REVOKE EXECUTE ON TYPE::s.lista TO u" });
            for (nome, args) in &rede {
                let veio = e.execute_rpc(&mut sess(&e, "u", "tp"), nome, args).map(|r| r.rows.len()).map_err(|x| crate::classify_error(&x).0);
                assert_eq!(veio, if erro == 0 { Ok(1) } else { Err(erro) }, "{nome}");
            }
        }
        sa("REVOKE EXECUTE ON TYPE::s.lista TO u");

        // Sem permissão o tipo não aparece; com ela, aparece inteiro.
        let vistos = |sql: &str| run(&e, &mut sess(&e, "u", "tp"), sql).unwrap()[0][0].clone();
        const CATALOGO: &str = "SELECT (SELECT COUNT(*) FROM sys.types WHERE name IN ('lista','apelido','int')) \
            + 10 * (SELECT COUNT(*) FROM sys.table_types WHERE name = 'lista') \
            + 100 * (SELECT COUNT(*) FROM sys.columns c JOIN sys.table_types t ON t.type_table_object_id = c.object_id)";
        const COLUNAS: &str = "SELECT COUNT(*) FROM sys.columns WHERE name = 'a'";
        const IDS: &str = "SELECT CASE WHEN TYPE_ID('s.lista') IS NULL THEN 0 ELSE 1 END + CASE WHEN TYPE_ID('[s].[apelido]') IS NULL THEN 0 ELSE 10 END";
        assert_eq!((vistos(CATALOGO), vistos(COLUNAS), vistos(IDS)), ("1".into(), "0".into(), "0".into()));
        sa("GRANT REFERENCES ON TYPE::s.lista TO u; GRANT VIEW DEFINITION ON TYPE::s.apelido TO u");
        assert_eq!((vistos(CATALOGO), vistos(COLUNAS), vistos(IDS)), ("113".into(), "1".into(), "11".into()));
        sa("REVOKE REFERENCES ON TYPE::s.lista TO u; REVOKE VIEW DEFINITION ON TYPE::s.apelido TO u");
        sa("GRANT VIEW DEFINITION ON SCHEMA::s TO u");
        assert_eq!(vistos(CATALOGO), "113");
        sa("REVOKE VIEW DEFINITION ON SCHEMA::s TO u");
        sa("GRANT EXECUTE ON TYPE::s.lista TO u");
        let classe = run(&e, &mut sess(&e, "sa", "tp"), "SELECT COUNT(*) FROM sys.database_permissions WHERE class = 6 AND class_desc = 'TYPE' AND major_id = (SELECT user_type_id FROM sys.types WHERE name = 'lista')").unwrap();
        assert_eq!(classe[0][0], "1");
        sa("CREATE TYPE s.solto AS TABLE(a int); GRANT EXECUTE ON TYPE::s.solto TO u");
        let id = || run(&e, &mut sess(&e, "sa", "tp"), "SELECT user_type_id FROM sys.types WHERE name = 'solto'").unwrap()[0][0].clone();
        let antes = id();
        sa("BEGIN TRAN; DROP TYPE s.solto; CREATE TYPE s.solto AS TABLE(a int); ROLLBACK");
        assert_eq!(id(), antes);
        casos(&e, &[("u", "tp", "DECLARE @x s.solto", 0)]);
        sa("DROP TYPE s.solto; CREATE TYPE s.solto AS TABLE(a int)");
        casos(&e, &[("u", "tp", "DECLARE @x s.solto", 229)]);
        sa("GRANT EXECUTE ON TYPE::s.solto TO u");
        sa("CREATE SCHEMA s2");
        sa("ALTER SCHEMA s2 TRANSFER TYPE::s.solto");
        casos(&e, &[("u", "tp", "DECLARE @x s2.solto", 229)]);
    }

    // Defeito A: o db_owner de um banco lia e alterava os outros por EXECUTE AS, procedure, gatilho, view, função e sinônimo.
    #[test]
    fn sec_contexto_nao_sai_do_banco() {
        let e = dois_bancos("ctx_db");
        for (alvo, tab, proc_) in [("fb", "fb.dbo.t", "fb.dbo.p"), ("msdb", "msdb.dbo.xq", "msdb.dbo.pxq")] {
            let lote = |sql: String| run(&e, &mut sess(&e, "dona", "fa"), &sql).unwrap();
            for (n, corpo) in [("sel", format!("SELECT v FROM {tab}")), ("upd", format!("UPDATE {tab} SET v = v")), ("exe", format!("EXEC {proc_}"))] {
                lote(format!("CREATE PROCEDURE dbo.p_{n}_{alvo} AS {corpo}"));
                lote(format!("CREATE PROCEDURE dbo.po_{n}_{alvo} WITH EXECUTE AS OWNER AS {corpo}"));
                lote(format!("CREATE PROCEDURE dbo.pd_{n}_{alvo} WITH EXECUTE AS 'dbo' AS EXEC('{corpo}')"));
                lote(format!("CREATE TABLE dbo.h_{n}_{alvo} (id int)"));
                lote(format!("CREATE TRIGGER dbo.g_{n}_{alvo} ON dbo.h_{n}_{alvo} AFTER INSERT AS {corpo}"));
            }
            lote(format!("CREATE VIEW dbo.v_{alvo} AS SELECT id, v FROM {tab}"));
            lote(format!("CREATE FUNCTION dbo.f_{alvo}() RETURNS int AS BEGIN RETURN (SELECT MAX(v) FROM {tab}) END"));
            lote(format!("CREATE FUNCTION dbo.fi_{alvo}() RETURNS TABLE AS RETURN (SELECT v FROM {tab})"));
            lote(format!("CREATE SYNONYM dbo.s_{alvo} FOR {tab}"));
        }
        let mut lista: Vec<(&str, &str, String, i32)> = Vec::new();
        for (alvo, tab, proc_, erro) in [("fb", "fb.dbo.t", "fb.dbo.p", 916), ("msdb", "msdb.dbo.xq", "msdb.dbo.pxq", 229)] {
            for sql in [format!("SELECT v FROM {tab}"), format!("UPDATE {tab} SET v = v"), format!("DELETE {tab}"), format!("EXEC {proc_}")] {
                lista.push(("dona", "fa", format!("EXECUTE AS USER = 'dbo'; {sql}"), erro));
                // sysadmin que se personifica também perde os outros bancos
                lista.push(("sa", "fa", format!("EXECUTE AS USER = 'dbo'; {sql}"), erro));
            }
            for n in ["sel", "upd", "exe"] {
                for p in ["p", "po", "pd"] {
                    lista.push(("dona", "fa", format!("EXEC dbo.{p}_{n}_{alvo}"), erro));
                }
                lista.push(("dona", "fa", format!("INSERT dbo.h_{n}_{alvo} VALUES (1)"), erro));
                lista.push(("sa", "fa", format!("EXEC dbo.p_{n}_{alvo}"), 0));
                lista.push(("sa", "fa", format!("EXEC dbo.po_{n}_{alvo}"), erro));
                lista.push(("sa", "fa", format!("INSERT dbo.h_{n}_{alvo} VALUES (1)"), 0));
            }
            for sql in [
                format!("SELECT v FROM dbo.v_{alvo}"), format!("UPDATE dbo.v_{alvo} SET v = v"), format!("DELETE dbo.v_{alvo}"),
                format!("INSERT dbo.v_{alvo} VALUES (9, 9)"), format!("SELECT dbo.f_{alvo}()"), format!("SELECT v FROM dbo.fi_{alvo}()"),
                format!("SELECT v FROM dbo.s_{alvo}"),
            ] {
                lista.push(("dona", "fa", sql.clone(), erro));
                lista.push(("sa", "fa", format!("BEGIN TRAN; {sql}; ROLLBACK"), 0));
            }
        }
        for sql in [
            "SELECT COUNT(*) FROM fb.sys.objects", "SELECT COUNT(*) FROM fb.INFORMATION_SCHEMA.TABLES", "SELECT OBJECT_ID('fb.dbo.t')",
            "EXEC fb.dbo.sp_help", "USE fb",
        ] {
            lista.push(("dona", "fa", sql.into(), 916));
            lista.push(("dona", "fa", format!("EXECUTE AS USER = 'dbo'; {sql}"), 916));
            lista.push(("sa", "fa", sql.into(), 0));
        }
        // o próprio banco, tabelas temporárias e o que o guest pode seguem livres
        for sql in [
            "SELECT v FROM dbo.t", "UPDATE fa.dbo.t SET v = v", "CREATE TABLE #t (a int); INSERT #t VALUES (7); SELECT a FROM #t",
            "DECLARE @t TABLE (a int); INSERT @t VALUES (7); SELECT a FROM @t", "USE master; SELECT DB_NAME()", "EXEC master.dbo.sp_who",
            "SELECT COUNT(*) FROM msdb.sys.objects", "EXEC sp_executesql N'SELECT v FROM dbo.t'",
        ] {
            lista.push(("dona", "fa", format!("EXECUTE AS USER = 'dbo'; {sql}"), 0));
        }
        lista.push(("dona", "fa", "EXECUTE AS USER = 'dbo'; USE master; EXECUTE AS USER = 'dbo'".into(), 15517));
        lista.push(("dona", "fa", "EXECUTE AS USER = 'dbo'; EXECUTE AS LOGIN = 'sa'".into(), 15406));
        lista.push(("dona", "fa", "EXECUTE AS USER = 'dbo'; ALTER LOGIN sa WITH DEFAULT_DATABASE = master".into(), 15151));
        let lista: Vec<_> = lista.iter().map(|(a, b, c, n)| (*a, *b, c.as_str(), *n)).collect();
        casos(&e, &lista);

        // o 916 cita o login efetivo: o dono do banco
        let m = run(&e, &mut sess(&e, "dona", "fa"), "EXECUTE AS USER = 'dbo'; SELECT v FROM fb.dbo.t").unwrap_err().1;
        assert!(m.contains("\"sa\"") && m.contains("\"fb\""), "{m}");
        let mut d = sess(&e, "dona", "fa");
        assert_eq!(run(&e, &mut d, "SELECT CONCAT(HAS_DBACCESS('fb'), HAS_DBACCESS('fa'), HAS_DBACCESS('msdb'))").unwrap(), vec![vec!["011"]]);
        let nomes = "SELECT name FROM sys.databases WHERE name IN ('fa', 'fb', 'master') ORDER BY name";
        assert_eq!(run(&e, &mut d, nomes).unwrap().len(), 3);
        assert_eq!(run(&e, &mut d, &format!("EXECUTE AS USER = 'dbo'; {nomes}")).unwrap(), vec![vec!["fa"], vec!["master"]]);
    }

    // A cadeia de propriedade vale no banco do módulo em execução, não no da sessão, e o módulo roda no banco dele.
    #[test]
    fn sec_cadeia_segue_o_banco_do_modulo() {
        let e = dois_bancos("cadeia_db");
        prepara(&e, "fb", &[
            "CREATE PROCEDURE dbo.p_db AS SELECT DB_NAME(), (SELECT v FROM dbo.t)",
            "CREATE PROCEDURE dbo.p_priv AS SELECT v FROM dbo.priv",
            "CREATE PROCEDURE dbo.p_volta AS SELECT v FROM fa.dbo.t",
            "CREATE VIEW dbo.v_db AS SELECT DB_NAME() AS b, v FROM dbo.t",
            "CREATE FUNCTION dbo.f_db() RETURNS nvarchar(100) AS BEGIN RETURN CONCAT(DB_NAME(), (SELECT v FROM dbo.t)) END",
            "CREATE TABLE dbo.soins (id int, v int)", "CREATE TABLE dbo.sodel (id int, v int)",
            "CREATE TABLE dbo.aud (v int)", "CREATE TABLE dbo.comgat (id int)",
            "CREATE TRIGGER dbo.tr ON dbo.comgat AFTER INSERT AS INSERT dbo.aud SELECT id FROM inserted",
            "CREATE VIEW dbo.v_soins AS SELECT id, v FROM dbo.soins",
            "GRANT EXECUTE ON dbo.p_db TO leitora", "GRANT EXECUTE ON dbo.p_priv TO leitora", "GRANT EXECUTE ON dbo.p_volta TO leitora",
            "GRANT SELECT ON dbo.v_db TO leitora", "GRANT EXECUTE ON dbo.f_db TO leitora", "GRANT INSERT ON dbo.comgat TO leitora",
            "GRANT INSERT ON dbo.soins TO leitora", "GRANT DELETE ON dbo.sodel TO leitora", "GRANT INSERT ON dbo.v_soins TO leitora",
        ]);
        prepara(&e, "fa", &[
            "CREATE TABLE dbo.soins (id int, v int)",
            "CREATE PROCEDURE dbo.p_priv AS EXEC fb.dbo.p_priv", "CREATE PROCEDURE dbo.p_volta AS EXEC fb.dbo.p_volta",
            "CREATE PROCEDURE dbo.p_sem AS EXEC fb.dbo.p",
            "CREATE PROCEDURE dbo.p_use AS BEGIN EXEC('USE fb; SELECT DB_NAME()'); SELECT DB_NAME(), v FROM dbo.t END",
            "CREATE PROCEDURE dbo.p_le AS SELECT v FROM dbo.t", "CREATE PROCEDURE dbo.p_din AS EXEC('SELECT v FROM dbo.t')",
            "CREATE TABLE dbo.gat (id int)", "CREATE TRIGGER dbo.tr_gat ON dbo.gat AFTER INSERT AS EXEC dbo.p_le",
            "CREATE VIEW dbo.v_ins AS SELECT id, v FROM fb.dbo.soins", "CREATE VIEW dbo.v_del AS SELECT id, v FROM fb.dbo.sodel",
            "CREATE VIEW dbo.v_io AS SELECT id, v FROM fb.dbo.priv",
            "CREATE TRIGGER dbo.tr_io ON dbo.v_io INSTEAD OF INSERT, UPDATE, DELETE AS SELECT 5",
            "CREATE VIEW dbo.v_conv AS SELECT id, CAST(CONCAT('x', v) AS int) AS v FROM fb.dbo.priv",
            "GRANT INSERT ON dbo.gat TO leitora", "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.v_ins TO leitora",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.v_del TO leitora", "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.v_io TO leitora",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.v_conv TO leitora",
        ]);
        let ok = |sql: &str| run(&e, &mut sess(&e, "leitora", "fa"), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
        assert_eq!(ok("EXEC fb.dbo.p_db; SELECT DB_NAME()"), vec![vec!["fb", "20"], vec!["fa"]]);
        assert_eq!(ok("SELECT b, v FROM fb.dbo.v_db"), vec![vec!["fb", "20"]]);
        assert_eq!(ok("SELECT fb.dbo.f_db()"), vec![vec!["fb20"]]);
        assert_eq!(ok("EXEC dbo.p_use; SELECT DB_NAME()"), vec![vec!["fb"], vec!["fa", "7"], vec!["fa"]]);
        ok("INSERT fb.dbo.comgat VALUES (3)");
        ok("INSERT fb.dbo.v_soins VALUES (4, 4)");
        let conta = |sql: &str| run(&e, &mut sess(&e, "sa", "fa"), sql).unwrap();
        assert_eq!(conta("SELECT v FROM fb.dbo.aud"), vec![vec!["3"]]);
        assert_eq!(conta("SELECT COUNT(*) FROM dbo.soins"), vec![vec!["0"]]);
        assert_eq!(conta("SELECT COUNT(*) FROM fb.dbo.soins"), vec![vec!["1"]]);
        conta("UPDATE soins SET v = soins.v + 40 FROM fb.dbo.v_soins soins WHERE soins.id = 4");
        assert_eq!(conta("SELECT v FROM fb.dbo.soins"), vec![vec!["44"]]);
        casos(&e, &[
            ("leitora", "fa", "EXEC dbo.p_priv", 0),
            ("leitora", "fa", "EXEC dbo.p_volta", 229),
            ("leitora", "fa", "EXEC dbo.p_sem", 229),
            ("leitora", "fa", "SELECT v FROM fb.dbo.priv", 229),
            ("leitora", "fa", "EXEC dbo.p_le", 0),
            ("leitora", "fa", "EXEC dbo.p_din", 229),
            ("leitora", "fa", "INSERT dbo.gat VALUES (1)", 0),
            // view sobre outro banco: a tabela de lá exige só o que o comando usa
            ("leitora", "fa", "INSERT dbo.v_ins VALUES (1, 1)", 0),
            ("leitora", "fa", "SELECT v FROM dbo.v_ins", 229),
            ("leitora", "fa", "DELETE dbo.v_del", 0),
            ("leitora", "fa", "DELETE dbo.v_del WHERE id = 1", 229),
            ("leitora", "fa", "DELETE dbo.v_del OUTPUT deleted.v", 229),
            ("leitora", "fa", "INSERT dbo.v_io VALUES (1, 1)", 0),
            ("leitora", "fa", "UPDATE dbo.v_io SET v = 1", 229),
            ("leitora", "fa", "DELETE dbo.v_io", 229),
            // antes das outras recusas, o erro de conversão citava o valor que ela não pode ler
            ("leitora", "fa", "DELETE dbo.v_conv", 4405),
            // as mesmas, com a view no FROM: lê a tabela de lá
            ("leitora", "fa", "DELETE z FROM dbo.v_del z", 229), ("leitora", "fa", "UPDATE z SET v = 1 FROM dbo.v_ins z", 229),
            ("leitora", "fa", "UPDATE z SET v = 1 FROM dbo.v_io z", 229), ("leitora", "fa", "DELETE z FROM dbo.v_io z", 229),
            ("leitora", "fa", "DELETE z FROM dbo.v_conv z", 4405), ("sa", "fa", "DELETE z FROM dbo.v_del z", 0),
        ]);
    }

    // `WITH EXECUTE AS` em módulo: roda como o usuário indicado, volta no fim, e criá-lo exige poder personificar esse usuário.
    #[test]
    fn sec_modulo_com_execute_as() {
        let e = dois_bancos("mod_as");
        prepara(&e, "fa", &[
            "CREATE PROCEDURE dbo.p_ow WITH EXECUTE AS OWNER AS EXEC('SELECT v, USER_NAME() FROM dbo.t')",
            "CREATE PROCEDURE dbo.p_u WITH EXECUTE AS 'leitora' AS SELECT USER_NAME(), SUSER_SNAME()",
            "CREATE PROCEDURE dbo.p_rev AS BEGIN REVERT; SELECT USER_NAME() END",
            "CREATE PROCEDURE dbo.p_rev_ow WITH EXECUTE AS OWNER AS BEGIN REVERT; SELECT USER_NAME() END",
            "CREATE PROCEDURE dbo.p_ea AS BEGIN EXECUTE AS USER = 'leitora'; SELECT USER_NAME() END",
            "CREATE PROCEDURE dbo.p_erro WITH EXECUTE AS OWNER AS THROW 50001, 'x', 1",
        ]);
        let ok = |login: &str, sql: &str| run(&e, &mut sess(&e, login, "fa"), sql).unwrap_or_else(|x| panic!("{sql}: {x:?}"));
        assert_eq!(ok("leitora", "EXEC dbo.p_ow; SELECT USER_NAME()"), vec![vec!["7", "dbo"], vec!["leitora"]]);
        assert_eq!(ok("dona", "EXEC dbo.p_u; SELECT USER_NAME()"), vec![vec!["leitora", "leitora"], vec!["dona"]]);
        assert_eq!(ok("sa", "EXECUTE AS USER = 'leitora'; EXEC dbo.p_rev; SELECT USER_NAME()"), vec![vec!["leitora"], vec!["leitora"]]);
        assert_eq!(ok("leitora", "EXEC dbo.p_rev_ow; SELECT USER_NAME()"), vec![vec!["dbo"], vec!["leitora"]]);
        assert_eq!(ok("sa", "EXEC dbo.p_ea; SELECT USER_NAME()"), vec![vec!["leitora"], vec!["dbo"]]);
        assert_eq!(ok("sa", "EXECUTE AS USER = 'leitora'; SELECT USER_NAME(); REVERT; SELECT USER_NAME()"), vec![vec!["leitora"], vec!["dbo"]]);
        // o contexto volta também quando o módulo falha
        let mut l = sess(&e, "leitora", "fa");
        assert_eq!(run(&e, &mut l, "EXEC dbo.p_erro").unwrap_err().0, 50001);
        assert_eq!(run(&e, &mut l, "SELECT USER_NAME()").unwrap(), vec![vec!["leitora"]]);
        assert_eq!(run(&e, &mut l, "SELECT v FROM dbo.t").unwrap_err().0, 229);
        casos(&e, &[
            ("ddl", "fa", "CREATE PROCEDURE dbo.x1 WITH EXECUTE AS OWNER AS SELECT 1", 15151),
            ("ddl", "fa", "CREATE PROCEDURE dbo.x2 WITH EXECUTE AS 'leitora' AS SELECT 1", 15151),
            ("ddl", "fa", "CREATE FUNCTION dbo.x3() RETURNS int WITH EXECUTE AS OWNER AS BEGIN RETURN 1 END", 15151),
            ("ddl", "fa", "CREATE TRIGGER dbo.x4 ON dbo.t WITH EXECUTE AS OWNER AFTER INSERT AS SELECT 1", 15151),
            ("ddl", "fa", "CREATE PROCEDURE dbo.x5 WITH EXECUTE AS SELF AS SELECT 1", 0),
            ("ddl", "fa", "CREATE PROCEDURE dbo.x6 WITH EXECUTE AS 'ddl' AS SELECT 1", 0),
            ("ddl", "fa", "ALTER PROCEDURE dbo.x6 WITH EXECUTE AS 'dbo' AS SELECT 1", 15151),
            ("dona", "fa", "CREATE PROCEDURE dbo.x7 WITH EXECUTE AS 'dbo' AS SELECT 1", 0),
            ("sa", "fa", "CREATE PROCEDURE dbo.x8 WITH EXECUTE AS 'naoha' AS SELECT 1", 15151),
        ]);
    }

    // Defeito B e os demais comandos que não eram conferidos, também dentro de procedure (DDL não encadeia propriedade).
    #[test]
    fn sec_gatilho_e_ddl_sem_permissao() {
        let e = dois_bancos("ddl_perm");
        prepara(&e, "fa", &[
            "CREATE TABLE dbo.g (id int IDENTITY(1,1), v int)", "CREATE TRIGGER dbo.tg ON dbo.g AFTER INSERT AS SELECT 1",
            "CREATE SEQUENCE dbo.sq START WITH 1", "CREATE SYNONYM dbo.sin FOR dbo.g", "CREATE TYPE dbo.tipo FROM int", "CREATE SCHEMA esq",
            "CREATE TABLE dbo.comseq (id int DEFAULT (NEXT VALUE FOR dbo.sq), v int)", "GRANT INSERT ON dbo.comseq TO leitora",
            "CREATE PROCEDURE dbo.p_dis AS DISABLE TRIGGER dbo.tg ON dbo.g",
            "CREATE PROCEDURE dbo.p_dis_ow WITH EXECUTE AS OWNER AS DISABLE TRIGGER dbo.tg ON dbo.g",
            "CREATE PROCEDURE dbo.p_seq AS SELECT NEXT VALUE FOR dbo.sq", "CREATE PROCEDURE dbo.p_trunc AS TRUNCATE TABLE dbo.g",
            "CREATE PROCEDURE dbo.p_temp AS BEGIN CREATE TABLE #x (a int); INSERT #x VALUES (1); SELECT a FROM #x; DROP TABLE #x END",
            "CREATE PROCEDURE dbo.p_dropdb AS DROP DATABASE fb", "CREATE PROCEDURE dbo.p_altdb AS ALTER DATABASE fb SET RECOVERY SIMPLE",
        ]);
        prepara(&e, "fb", &["CREATE SCHEMA esq", "CREATE PROCEDURE esq.p2 AS SELECT 1", "CREATE SEQUENCE dbo.sq"]);
        let desligado = || run(&e, &mut sess(&e, "sa", "fa"), "SELECT CAST(is_disabled AS int) FROM sys.triggers WHERE name = 'tg'").unwrap()[0][0].clone();
        casos(&e, &[
            ("leitora", "fa", "DISABLE TRIGGER dbo.tg ON dbo.g", 1088), ("leitora", "fa", "DISABLE TRIGGER ALL ON dbo.g", 1088),
            ("leitora", "fa", "EXEC dbo.p_dis", 1088), ("leitora", "fa", "ALTER TABLE dbo.g DISABLE TRIGGER tg", 1088),
            ("dona", "fa", "DISABLE TRIGGER dbo.naoha ON dbo.g", 1088), ("dona", "fa", "DISABLE TRIGGER dbo.tg ON dbo.naoha", 1088),
            ("dona", "fa", "DISABLE TRIGGER dbo.tg ON dbo.t", 1088), ("dona", "fa", "DISABLE TRIGGER dbo.tg, dbo.naoha ON dbo.g", 1088),
            ("sa", "fa", "DISABLE TRIGGER tg ON DATABASE", 40517), ("sa", "fa", "DISABLE TRIGGER ALL ON DATABASE", 40517),
            ("sa", "fa", "DISABLE TRIGGER tg ON ALL SERVER", 40517),
        ]);
        assert_eq!(desligado(), "0");
        casos(&e, &[("leitora", "fa", "DISABLE TRIGGER ALL ON dbo.t", 0), ("ddl", "fa", "DISABLE TRIGGER dbo.tg ON dbo.g", 0)]);
        assert_eq!(desligado(), "1");
        casos(&e, &[("leitora", "fa", "ENABLE TRIGGER dbo.tg ON dbo.g", 1088), ("leitora", "fa", "ENABLE TRIGGER ALL ON dbo.g", 1088)]);
        assert_eq!(desligado(), "1");
        casos(&e, &[("dona", "fa", "ENABLE TRIGGER ALL ON dbo.g", 0)]);
        assert_eq!(desligado(), "0");
        casos(&e, &[("leitora", "fa", "EXEC dbo.p_dis_ow", 0)]);
        assert_eq!(desligado(), "1");

        casos(&e, &[
            ("leitora", "fa", "UPDATE STATISTICS dbo.g", 1088), ("leitora", "fa", "CREATE STATISTICS s1 ON dbo.g (v)", 1088),
            ("leitora", "fa", "DROP STATISTICS dbo.g.s1", 1088), ("leitora", "fa", "ALTER INDEX ALL ON dbo.g REBUILD", 1088),
            ("leitora", "fa", "SET IDENTITY_INSERT dbo.g ON", 1088),
            ("leitora", "fa", "ALTER TRIGGER dbo.tg ON dbo.g AFTER INSERT AS SELECT 2", 3701), ("leitora", "fa", "DROP TRIGGER dbo.tg", 3701),
            ("leitora", "fa", "CREATE SEQUENCE dbo.sq2", 15247), ("leitora", "fa", "ALTER SEQUENCE dbo.sq RESTART WITH 1", 15151),
            ("leitora", "fa", "DROP SEQUENCE dbo.sq", 3701), ("leitora", "fa", "CREATE SYNONYM dbo.sin2 FOR dbo.t", 262),
            ("leitora", "fa", "DROP SYNONYM dbo.sin", 3701), ("leitora", "fa", "CREATE TYPE dbo.tipo2 FROM int", 262),
            ("leitora", "fa", "DROP TYPE dbo.tipo", 218), ("leitora", "fa", "DROP SCHEMA esq", 15151),
            ("leitora", "fa", "DROP SEQUENCE IF EXISTS dbo.naoha", 0), ("leitora", "fa", "DROP TRIGGER IF EXISTS dbo.naoha", 0),
            ("leitora", "fa", "SELECT NEXT VALUE FOR dbo.sq", 229), ("leitora", "fa", "SELECT NEXT VALUE FOR fb.dbo.sq", 229),
            ("dona", "fa", "SELECT NEXT VALUE FOR fb.dbo.sq", 916), ("leitora", "fa", "EXEC dbo.p_seq", 0),
            ("leitora", "fa", "INSERT dbo.comseq (v) VALUES (1)", 0),
            // o outro banco pelo nome do gatilho ou do objeto transferido
            ("dona", "fa", "CREATE TRIGGER fb.dbo.tx ON dbo.t AFTER INSERT AS SELECT 1", 1088),
            ("dona", "fa", "ALTER SCHEMA dbo TRANSFER fb.esq.p2", 15151),
            // DDL dentro de procedure: conta quem chama; tabela temporária segue livre
            ("leitora", "fa", "EXEC dbo.p_trunc", 4701), ("leitora", "fa", "EXEC dbo.p_temp", 0),
            ("dona", "fa", "EXEC dbo.p_altdb", 5011), ("dona", "fa", "EXEC dbo.p_dropdb", 3701),
        ]);
        casos(&e, &[
            ("ddl", "fa", "UPDATE STATISTICS dbo.g; CREATE STATISTICS s1 ON dbo.g (v); DROP STATISTICS dbo.g.s1", 0),
            ("ddl", "fa", "ALTER INDEX ALL ON dbo.g REBUILD; SET IDENTITY_INSERT dbo.g ON; SET IDENTITY_INSERT dbo.g OFF", 0),
            ("ddl", "fa", "ALTER TRIGGER dbo.tg ON dbo.g AFTER INSERT AS SELECT 2", 0), ("ddl", "fa", "DROP TRIGGER dbo.tg", 0),
            ("ddl", "fa", "CREATE SEQUENCE dbo.sq3; ALTER SEQUENCE dbo.sq3 RESTART WITH 5; DROP SEQUENCE dbo.sq3", 0),
            ("ddl", "fa", "CREATE SYNONYM dbo.sin3 FOR dbo.t; DROP SYNONYM dbo.sin3", 0),
            ("ddl", "fa", "CREATE TYPE dbo.tipo3 FROM int; DROP TYPE dbo.tipo3; DROP SCHEMA esq", 0),
            ("dona", "fa", "EXEC dbo.p_trunc", 0), ("sa", "fa", "ALTER SCHEMA dbo TRANSFER fb.esq.p2", 0),
        ]);
    }

    // TRUSTWORTHY e DB_CHAINING respondiam sucesso sem gravar nada: ligar é recusado, desligar (o estado real) segue aceito.
    #[test]
    fn sec_trustworthy_e_chaining_recusados() {
        let e = dois_bancos("trust");
        for op in ["TRUSTWORTHY", "DB_CHAINING"] {
            casos(&e, &[
                ("sa", "master", &format!("ALTER DATABASE fa SET {op} ON"), 5058),
                ("sa", "master", &format!("ALTER DATABASE fa SET RECOVERY SIMPLE, {op} ON WITH ROLLBACK IMMEDIATE"), 5058),
                ("sa", "master", &format!("ALTER DATABASE fa SET {op} OFF WITH NO_WAIT"), 0),
            ]);
        }
        let r = run(&e, &mut sess(&e, "sa", "master"), "SELECT recovery_model_desc FROM sys.databases WHERE name = 'fa'").unwrap();
        assert_eq!(r, vec![vec!["FULL"]]);
        casos(&e, &[("sa", "master", "ALTER DATABASE fb MODIFY NAME = TRUSTWORTHY", 0)]);
    }

    // O mais grave: o db_owner assumia o dbo e, por `EXECUTE AS LOGIN` do dono do banco, virava sysadmin de verdade.
    #[test]
    fn sec_dbo_assumido_nao_vira_login() {
        let e = dois_bancos("as_login");
        prepara(&e, "master", &[
            "CREATE LOGIN dn WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", "ALTER SERVER ROLE dbcreator ADD MEMBER dn",
            "CREATE LOGIN imp WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", "GRANT IMPERSONATE ON LOGIN::leitora TO imp",
        ]);
        run(&e, &mut sess(&e, "dn", "master"), "CREATE DATABASE hb").unwrap();
        prepara(&e, "hb", &["CREATE USER dona FOR LOGIN dona", "ALTER ROLE db_owner ADD MEMBER dona"]);
        prepara(&e, "fa", &["CREATE USER imp FOR LOGIN imp", "GRANT EXECUTE ON SCHEMA::dbo TO imp"]);
        const QUEM: &str = "SELECT SUSER_SNAME(), USER_NAME(), IS_SRVROLEMEMBER('sysadmin')";
        let linha = |a: &str, b: &str, c: &str| vec![a.to_string(), b.to_string(), c.to_string()];
        for (db, dono) in [("fa", "sa"), ("hb", "dn")] {
            assert!(e.auth.database_owner(db).eq_ignore_ascii_case(dono));
            for login in ["sa", "dn", "leitora"] {
                let tenta = format!(
                    "BEGIN TRY EXECUTE AS LOGIN = '{login}'; SELECT 'PASSOU' END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH; {QUEM}"
                );
                let mut d = sess(&e, "dona", db);
                for sql in [
                    format!("CREATE PROCEDURE dbo.us_{login} AS BEGIN EXECUTE AS USER = 'dbo'; {tenta}; REVERT; {QUEM} END"),
                    format!("CREATE PROCEDURE dbo.ow_{login} WITH EXECUTE AS OWNER AS BEGIN {tenta}; REVERT; {QUEM} END"),
                    format!("CREATE PROCEDURE dbo.din_{login} WITH EXECUTE AS 'dbo' AS BEGIN EXEC('{}'); {QUEM} END", tenta.replace('\'', "''")),
                ] {
                    run(&e, &mut d, &sql).unwrap();
                }
                let (nega, dbo, dona) = (vec!["15406".to_string()], linha(dono, "dbo", "0"), linha("dona", "dona", "0"));
                for (sql, esperado) in [
                    (format!("EXECUTE AS USER = 'dbo'; {tenta}; REVERT; {QUEM}"), vec![nega.clone(), dbo.clone(), dona.clone()]),
                    (format!("EXEC dbo.us_{login}; {QUEM}"), vec![nega.clone(), dbo.clone(), dona.clone(), dona.clone()]),
                    (format!("EXEC dbo.ow_{login}; {QUEM}"), vec![nega.clone(), dbo.clone(), dbo.clone(), dona.clone()]),
                    (format!("EXEC dbo.din_{login}; {QUEM}"), vec![nega.clone(), dbo.clone(), dbo.clone(), dona.clone()]),
                ] {
                    assert_eq!(run(&e, &mut d, &sql).unwrap(), esperado, "{db}: {sql}");
                }
                // o sysadmin que se personificou só volta a ser sysadmin pelo REVERT
                let r = run(&e, &mut sess(&e, "sa", db), &format!("EXECUTE AS USER = 'dona'; {tenta}; REVERT; {QUEM}")).unwrap();
                assert_eq!(r, vec![nega, dona, linha("sa", "dbo", "1")], "{db}: {login}");
            }
        }
        // com IMPERSONATE no login, e sem usuário assumido, segue valendo
        let r = run(&e, &mut sess(&e, "imp", "fa"), &format!("EXECUTE AS LOGIN = 'leitora'; {QUEM}; REVERT; {QUEM}")).unwrap();
        assert_eq!(r, vec![linha("leitora", "leitora", "0"), linha("imp", "imp", "0")]);
        let r = run(&e, &mut sess(&e, "sa", "fa"), &format!("EXECUTE AS LOGIN = 'dona'; EXECUTE AS USER = 'dbo'; {QUEM}; REVERT; {QUEM}; REVERT; {QUEM}")).unwrap();
        assert_eq!(r, vec![linha("sa", "dbo", "0"), linha("dona", "dona", "0"), linha("sa", "dbo", "1")]);
        casos(&e, &[
            ("dona", "fa", "EXECUTE AS LOGIN = 'leitora'", 15406), ("dona", "fa", "EXECUTE AS LOGIN = 'dona'", 0),
            ("sa", "fa", "EXECUTE AS USER = 'imp'; EXECUTE AS LOGIN = 'leitora'", 15406),
        ]);
    }

    // Quem só tem EXECUTE lê e grava pela procedure, mas não faz DDL por ela (medido comando a comando no SQL Server 2025).
    #[test]
    fn sec_ddl_em_procedure_confere_quem_chama() {
        let e = dois_bancos("ddl_proc");
        prepara(&e, "fa", &[
            "CREATE TABLE dbo.x (id int, v int)", "CREATE INDEX ix ON dbo.x (v)", "CREATE VIEW dbo.vx AS SELECT 1 AS a",
            "CREATE FUNCTION dbo.fx() RETURNS int AS BEGIN RETURN 1 END", "CREATE PROCEDURE dbo.px AS SELECT 1", "CREATE ROLE papel",
        ]);
        for (n, (corpo, erro)) in [
            ("SELECT v FROM dbo.t", 0), ("BEGIN INSERT dbo.x VALUES (1, 1); UPDATE dbo.x SET v = 2; DELETE dbo.x END", 0),
            ("BEGIN SELECT v INTO #b FROM dbo.t; DROP TABLE #b END", 0),
            ("BEGIN CREATE TABLE #a (a int); CREATE INDEX i ON #a (a); ALTER TABLE #a ADD b int; TRUNCATE TABLE #a; DROP TABLE #a END", 0),
            ("TRUNCATE TABLE dbo.x", 4701), ("CREATE TABLE dbo.n (a int)", 262), ("SELECT v INTO dbo.n2 FROM dbo.t", 262),
            ("ALTER TABLE dbo.x ADD c int", 4902), ("DROP TABLE dbo.x", 3701), ("CREATE INDEX i2 ON dbo.x (id)", 1088),
            ("DROP INDEX ix ON dbo.x", 1088), ("DROP VIEW dbo.vx", 3701), ("DROP PROCEDURE dbo.px", 3701), ("DROP FUNCTION dbo.fx", 3701),
            ("EXEC sp_rename 'dbo.x', 'x9'", 15247), ("CREATE USER zz WITHOUT LOGIN", 15247), ("ALTER ROLE papel ADD MEMBER leitora", 15151),
            ("GRANT SELECT ON dbo.t TO leitora", 15151), ("CREATE LOGIN zz WITH PASSWORD = 'Abc12345'", 15247),
            ("ALTER DATABASE fa SET RECOVERY SIMPLE", 5011), ("BACKUP DATABASE fa TO DISK = 'nao.bak'", 262), ("CHECKPOINT", 262),
            ("CREATE DATABASE hz", 262), ("DROP DATABASE fb", 3701), ("RECONFIGURE", 5812), ("KILL 32000", 6102),
        ].into_iter().enumerate() {
            run(&e, &mut sess(&e, "sa", "fa"), &format!("CREATE PROCEDURE dbo.d{n} AS {corpo}")).unwrap();
            casos(&e, &[("leitora", "fa", &format!("EXEC dbo.d{n}"), erro)]);
        }
    }

    // Gravar numa view exigia rodar o corpo dela para saber as colunas, mesmo sem SELECT na tabela de outro banco: o erro de
    // conversão citava o valor. A leitora entra em `fb`, mas não lê `priv` (o valor é 99).
    #[test]
    fn sec_gravar_em_view_nao_le_outro_banco() {
        let e = dois_bancos("view_oraculo");
        const X: &str = "CAST(CONCAT('x', v) AS int)";
        prepara(&e, "fb", &[
            "CREATE TABLE dbo.soins (id int, v int)", "INSERT dbo.soins VALUES (1, 1)", "GRANT INSERT, UPDATE, DELETE ON dbo.soins TO leitora",
            &format!("CREATE VIEW dbo.vx AS SELECT id, {X} AS v FROM dbo.priv"),
            &format!("CREATE FUNCTION dbo.fx() RETURNS TABLE AS RETURN (SELECT id, {X} AS v FROM dbo.priv)"),
            &format!("CREATE FUNCTION dbo.fd() RETURNS int AS BEGIN RETURN (SELECT MAX({X}) FROM dbo.priv) END"),
            "CREATE TABLE dbo.calc (id int, v int, c AS CONCAT('x', v))", "INSERT dbo.calc (id, v) VALUES (1, 99)",
            "CREATE TABLE dbo.comdef (id int, v int DEFAULT (dbo.fd()))", "GRANT INSERT ON dbo.calc TO leitora", "GRANT INSERT ON dbo.comdef TO leitora",
            "CREATE TABLE dbo.seg (v int)",
            &format!("CREATE VIEW dbo.vseg AS SELECT id, v FROM dbo.soins WHERE id > (SELECT COUNT({X}) FROM dbo.seg)"),
            "GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.vseg TO leitora",
            "CREATE VIEW dbo.vproj AS SELECT id, (SELECT MAX(v) FROM dbo.seg) AS v FROM dbo.soins", "GRANT SELECT, UPDATE, DELETE ON dbo.vproj TO leitora",
        ]);
        prepara(&e, "fa", &[
            "CREATE TABLE dbo.seg (v int)", "INSERT dbo.seg VALUES (99)", "CREATE SYNONYM dbo.sx FOR fb.dbo.vx",
            &format!("CREATE FUNCTION dbo.fc() RETURNS int AS BEGIN RETURN (SELECT MAX({X}) FROM fb.dbo.priv) END"),
        ]);
        let sub = format!("(SELECT MAX({X}) FROM fb.dbo.priv)");
        let formas = [
            ("derivada", format!("SELECT d.id, d.v FROM (SELECT id, {X} AS v FROM fb.dbo.priv) d")),
            ("juncao", "SELECT a.id, a.v FROM fb.dbo.priv a JOIN fb.dbo.priv b ON a.id = CAST(CONCAT('x', b.v) AS int)".to_string()),
            ("aplica", format!("SELECT a.id, d.v FROM fb.dbo.soins a CROSS APPLY (SELECT {X} AS v FROM fb.dbo.priv) d")),
            ("argumento", format!("SELECT 1 AS id, s.value AS v FROM STRING_SPLIT(CONCAT('a,', {sub}), ',') s")),
            ("funcao", "SELECT id, v FROM fb.dbo.fx()".to_string()),
            ("cte", format!("WITH c AS (SELECT id, {X} AS v FROM fb.dbo.priv) SELECT id, v FROM c")),
            ("agregada", format!("SELECT MAX(id) AS id, {sub} AS v FROM fb.dbo.priv")),
            ("tem_having", format!("SELECT COUNT(*) AS id, 1 AS v FROM fb.dbo.priv HAVING COUNT(*) < {sub}")),
            ("topo", format!("SELECT TOP ({sub}) id, v FROM fb.dbo.priv")),
            ("pula", format!("SELECT id, v FROM fb.dbo.priv ORDER BY id OFFSET {sub} ROWS")),
            ("ordena", format!("SELECT TOP 5 id, v FROM fb.dbo.priv ORDER BY {sub}")),
            ("visao", "SELECT id, v FROM fb.dbo.vx".to_string()),
            ("sinonimo", "SELECT id, v FROM dbo.sx".to_string()),
            ("uniao", format!("SELECT id, v FROM fb.dbo.soins UNION ALL SELECT id, {X} FROM fb.dbo.priv")),
            ("confere", format!("SELECT id, v FROM fb.dbo.soins WHERE id < {sub} WITH CHECK OPTION")),
            ("confere_f", "SELECT id, v FROM fb.dbo.soins WHERE id < fa.dbo.fc() WITH CHECK OPTION".to_string()),
        ];
        let mut erradas = Vec::new();
        let mut nega = |db: &str, sql: String| {
            let r = run(&e, &mut sess(&e, "leitora", db), &sql);
            if !matches!(&r, Err((229 | 230, m)) if !m.contains("99")) {
                erradas.push(format!("{sql}\n   {r:?}"));
            }
        };
        for (nome, corpo) in &formas {
            for (sufixo, gatilho) in [("", false), ("_g", true)] {
                prepara(&e, "fa", &[
                    &format!("CREATE VIEW dbo.o_{nome}{sufixo} AS {corpo}"), &format!("GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.o_{nome}{sufixo} TO leitora"),
                ]);
                if gatilho {
                    if nome.starts_with("confere") {
                        continue; // com INSTEAD OF o CHECK OPTION não vale
                    }
                    prepara(&e, "fa", &[&format!("CREATE TRIGGER dbo.t_{nome} ON dbo.o_{nome}_g INSTEAD OF INSERT, UPDATE, DELETE AS SELECT 5")]);
                }
                nega("fa", format!("INSERT dbo.o_{nome}{sufixo} (id, v) VALUES (1, 1)"));
                nega("fa", format!("UPDATE dbo.o_{nome}{sufixo} SET id = 1"));
                nega("fa", format!("DELETE dbo.o_{nome}{sufixo}"));
                nega("fa", format!("UPDATE z SET id = 1 FROM dbo.o_{nome}{sufixo} z"));
                nega("fa", format!("DELETE z FROM dbo.o_{nome}{sufixo} z"));
            }
        }
        // a view de `fb` lê `seg` de `fb`, não a tabela de mesmo nome do banco da sessão, que a leitora não pode ler
        casos(&e, &[
            ("leitora", "fa", "DELETE fb.dbo.vseg", 40517), ("leitora", "fa", "UPDATE fb.dbo.vseg SET v = 1", 40517),
            ("leitora", "fa", "INSERT fb.dbo.vseg VALUES (9, 9)", 0),
            ("leitora", "fa", "DELETE z FROM fb.dbo.vseg z", 40517), ("leitora", "fa", "UPDATE z SET v = 1 FROM fb.dbo.vseg z", 40517),
            // subconsulta na projeção: a view não é gravável, com ou sem alias, e nada dela é lido
            ("leitora", "fa", "UPDATE fb.dbo.vproj SET id = 1", 4405), ("leitora", "fa", "UPDATE z SET id = z.v FROM fb.dbo.vproj z", 4405),
            ("leitora", "fa", "DELETE z FROM fb.dbo.vproj z WHERE z.v = 99", 4405), ("sa", "fa", "UPDATE z SET id = z.v FROM fb.dbo.vproj z", 4405),
        ]);
        assert!(erradas.is_empty(), "\n{}", erradas.join("\n"));

        // quem só grava continua gravando, sem que nada seja lido
        prepara(&e, "fa", &[
            "CREATE VIEW dbo.l_ins AS SELECT p.id, p.v FROM fb.dbo.soins AS p", "CREATE VIEW dbo.l_chk AS SELECT id, v FROM fb.dbo.soins WHERE id < 100 WITH CHECK OPTION",
            "CREATE VIEW dbo.l_calc AS SELECT id, v, c FROM fb.dbo.calc", "CREATE VIEW dbo.l_def AS SELECT * FROM fb.dbo.comdef",
            "CREATE VIEW dbo.l_sub AS SELECT id, (SELECT MAX(v) FROM fb.dbo.priv) AS v FROM fb.dbo.soins",
            "CREATE TRIGGER dbo.l_tr ON dbo.l_sub INSTEAD OF INSERT AS SELECT id, v FROM inserted",
            "GRANT INSERT ON dbo.l_ins TO leitora", "GRANT INSERT ON dbo.l_chk TO leitora", "GRANT INSERT ON dbo.l_calc TO leitora",
            "GRANT INSERT ON dbo.l_def TO leitora", "GRANT INSERT ON dbo.l_sub TO leitora",
        ]);
        casos(&e, &[
            ("leitora", "fa", "INSERT dbo.l_ins VALUES (2, 2)", 0), ("leitora", "fa", "INSERT dbo.l_ins (v) SELECT 3", 0),
            ("leitora", "fa", "INSERT dbo.l_chk VALUES (4, 4)", 0), ("leitora", "fa", "INSERT dbo.l_chk VALUES (400, 4)", 550),
            ("leitora", "fa", "INSERT dbo.l_calc (id, v) VALUES (5, 5)", 0), ("leitora", "fa", "INSERT dbo.l_def VALUES (6, 6)", 0),
            ("leitora", "fb", "DELETE dbo.vseg WHERE id = 1", 0), ("sa", "fa", "DELETE fb.dbo.soins WHERE id = 2", 0),
        ]);
        assert_eq!(run(&e, &mut sess(&e, "leitora", "fa"), "INSERT dbo.l_sub (id, v) VALUES (7, 8)").unwrap(), vec![vec!["7", "8"]]);
    }

    // DEFAULT, CHECK e coluna calculada de uma tabela de outro banco usavam a função e a sequência do banco da sessão. Valores medidos
    // no SQL Server 2025: `DB_NAME()`, `USER_NAME()` e `OBJECT_ID()` respondem pela sessão só no DEFAULT de uma linha.
    #[test]
    fn sec_expressoes_da_tabela_no_banco_dela() {
        let e = dois_bancos("expr_tabela");
        for (db, n) in [("fa", 11), ("fb", 22)] {
            prepara(&e, db, &[
                &format!("CREATE FUNCTION dbo.fn() RETURNS int AS BEGIN RETURN {n} END"), &format!("CREATE FUNCTION dbo.lim(@v int) RETURNS int AS BEGIN RETURN {n} END"),
                "CREATE FUNCTION dbo.eco(@s nvarchar(50)) RETURNS nvarchar(50) AS BEGIN RETURN @s + '/' + DB_NAME() END",
                &format!("CREATE SEQUENCE dbo.sq START WITH {n}00"),
            ]);
        }
        prepara(&e, "fa", &["CREATE FUNCTION dbo.dobra(@v int) RETURNS int AS BEGIN RETURN 666 END"]);
        prepara(&e, "fb", &[
            "CREATE FUNCTION dbo.dobra(@v int) RETURNS int AS BEGIN RETURN @v * 2 END",
            "CREATE TABLE dbo.d (id int, v int DEFAULT (dbo.fn()), b nvarchar(50) DEFAULT (dbo.eco(DB_NAME())), o int DEFAULT (OBJECT_ID('dbo.priv')), s int DEFAULT (NEXT VALUE FOR dbo.sq), c AS dbo.dobra(id), cb AS DB_NAME())",
            "CREATE TABLE dbo.k (id int, v int CHECK (v = dbo.lim(v)))", "CREATE TABLE dbo.kb (id int, CHECK (DB_NAME() = 'fb'))",
            "CREATE TABLE dbo.pai (id int PRIMARY KEY)", "INSERT dbo.pai VALUES (1), (11), (22)",
            "CREATE TABLE dbo.filho (id int, p int DEFAULT (dbo.fn()) REFERENCES dbo.pai(id) ON DELETE SET DEFAULT)", "INSERT dbo.filho VALUES (1, 1)",
            "CREATE TABLE dbo.alt (id int)", "INSERT dbo.alt VALUES (1)",
            "CREATE TABLE dbo.gv (id int, v int DEFAULT (dbo.fn()))", "CREATE TABLE dbo.gs (id int, v int DEFAULT (NEXT VALUE FOR dbo.sq))",
            "CREATE TABLE dbo.gc (id int, v AS dbo.fn(), u AS USER_NAME(), CHECK (dbo.fn() = 22))",
            "GRANT INSERT, SELECT ON dbo.gv TO leitora", "GRANT INSERT, SELECT ON dbo.gs TO leitora", "GRANT INSERT, SELECT ON dbo.gc TO leitora",
        ]);
        prepara(&e, "fa", &["CREATE VIEW dbo.vd AS SELECT id, v FROM fb.dbo.d", "CREATE PROCEDURE dbo.pd AS INSERT fb.dbo.d (id) VALUES (9)"]);
        let mut erradas = Vec::new();
        let mut confere = |login: &str, db: &str, sql: &str, esperado: &str| {
            let r = run(&e, &mut sess(&e, login, db), sql);
            let veio = match &r {
                Ok(linhas) => linhas.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
                Err((n, _)) => format!("erro {n}"),
            };
            if veio != esperado {
                erradas.push(format!("{login}@{db}: {sql}\n   esperado {esperado}, veio {veio} {:?}", r.err()));
            }
        };
        let de = |db: &str, id: i32, n: i32| format!("{id},22,{db}/fb,{},22,{n},fb", if db == "fb" { "obj" } else { "nulo" });
        let le = |id: i32| format!("SELECT id, v, b, CASE WHEN o IS NULL THEN 'nulo' ELSE 'obj' END, s / 100, c, cb FROM fb.dbo.d WHERE id = {id}");
        for (id, db, sql) in [
            (1, "fb", "INSERT dbo.d (id) VALUES (1)"), (2, "fa", "INSERT fb.dbo.d (id) VALUES (2)"), (3, "fa", "INSERT fb.dbo.d (id, v) VALUES (3, DEFAULT)"),
            (4, "fa", "INSERT fb.dbo.d (id) SELECT 4"), (6, "fa", "INSERT fb.dbo.alt OUTPUT inserted.id + 5 INTO fb.dbo.d (id) VALUES (1)"),
            (7, "fa", "INSERT dbo.vd (id) VALUES (7)"), (9, "fa", "EXEC dbo.pd"),
            (20, "fa", "UPDATE fb.dbo.d SET v = DEFAULT, b = DEFAULT, id = 20 WHERE id = 2"),
            (30, "fa", "MERGE fb.dbo.d AS t USING (SELECT 30 AS id UNION ALL SELECT 3) AS u ON t.id = u.id WHEN MATCHED THEN UPDATE SET v = DEFAULT WHEN NOT MATCHED THEN INSERT (id) VALUES (u.id);"),
        ] {
            confere("sa", db, sql, "");
            // a calculada da linha da OUTPUT INTO só sai na leitura
            confere("sa", "fa", &le(id), &de(db, id, id * 2));
        }
        confere("sa", "fa", &le(3), &de("fa", 3, 6));
        for (sql, esperado) in [
            ("INSERT fb.dbo.d (id) OUTPUT inserted.v, inserted.c, inserted.cb, DB_NAME(), dbo.fn() VALUES (5)", "22,10,fb,fa,11"),
            ("INSERT fb.dbo.k VALUES (1, 22)", ""), ("INSERT fb.dbo.k VALUES (1, 11)", "erro 547"), ("UPDATE fb.dbo.k SET v = 11", "erro 547"),
            ("INSERT fb.dbo.kb VALUES (1)", ""), ("DELETE fb.dbo.pai WHERE id = 1", ""), ("SELECT p FROM fb.dbo.filho", "22"),
            ("ALTER TABLE fb.dbo.alt ADD v int NOT NULL DEFAULT (dbo.fn())", ""), ("ALTER TABLE fb.dbo.alt ADD b nvarchar(50) NOT NULL DEFAULT (DB_NAME())", ""),
            ("ALTER TABLE fb.dbo.alt ADD c AS dbo.dobra(id)", ""), ("SELECT DISTINCT v, b, c FROM fb.dbo.alt", "22,fb,2"),
            ("CREATE TABLE #t (id int, v int DEFAULT (dbo.fn()), b nvarchar(50) DEFAULT (DB_NAME()), c AS dbo.dobra(id), CHECK (dbo.fn() = 11)); INSERT #t (id) VALUES (1); SELECT v, b, c FROM #t", "11,fa,666"),
            ("INSERT fb.dbo.d (id) VALUES (40); SELECT DB_NAME(), dbo.fn()", "fa,11"),
        ] {
            confere("sa", "fa", sql, esperado);
        }
        // a função do DEFAULT exige EXECUTE de quem insere; a sequência, o CHECK e a calculada, não
        confere("leitora", "fa", "INSERT fb.dbo.gv (id) VALUES (1)", "erro 229");
        confere("leitora", "fa", "INSERT fb.dbo.gs (id) VALUES (1)", "");
        confere("leitora", "fa", "INSERT fb.dbo.gc (id) VALUES (1)", "");
        confere("leitora", "fa", "SELECT v, u FROM fb.dbo.gc", "22,leitora");
        prepara(&e, "fb", &["GRANT EXECUTE ON dbo.fn TO leitora"]);
        confere("leitora", "fa", "INSERT fb.dbo.gv (id) VALUES (1)", "");
        confere("leitora", "fa", "SELECT v FROM fb.dbo.gv", "22");
        assert!(erradas.is_empty(), "\n{}", erradas.join("\n"));
    }

    // CONTROL SERVER vale em todos os bancos, com ou sem usuário neles, mas não faz de ninguém dbo, e o DENY continua valendo.
    #[test]
    fn sec_control_server_em_todos_os_bancos() {
        let e = dois_bancos("control_server");
        prepara(&e, "master", &[
            "CREATE LOGIN ctl WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", "CREATE LOGIN ctlu WITH PASSWORD='Abc12345', CHECK_POLICY=OFF",
            "GRANT CONTROL SERVER TO ctl", "GRANT CONTROL SERVER TO ctlu",
        ]);
        prepara(&e, "fb", &[
            "CREATE USER ctlu FOR LOGIN ctlu", "CREATE ROLE livre", "CREATE USER sozinho WITHOUT LOGIN",
            "CREATE TABLE dbo.neg (id int)", "DENY SELECT ON dbo.neg TO ctlu", "CREATE TABLE dbo.g (id int)",
            "CREATE TRIGGER dbo.tg ON dbo.g AFTER INSERT AS RETURN",
            // usuário com o nome do login ctl, mas de outro login: o que é negado a ele não é de ctl
            "CREATE USER ctl FOR LOGIN ddl", "DENY SELECT ON dbo.t TO ctl",
            "CREATE PROCEDURE dbo.pd AS BEGIN DISABLE TRIGGER dbo.tg ON dbo.g; ENABLE TRIGGER dbo.tg ON dbo.g; TRUNCATE TABLE dbo.g; CREATE TABLE dbo.dp (id int); DROP TABLE dbo.dp END",
            "CREATE PROCEDURE dbo.pt AS DISABLE TRIGGER dbo.tg ON dbo.g", "GRANT EXECUTE ON dbo.pt TO leitora",
        ]);
        for q in ["ctl", "ctlu"] {
            casos(&e, &[
                (q, "fb", "SELECT v FROM dbo.t", 0), (q, "fb", "INSERT dbo.t VALUES (2, 8); UPDATE dbo.t SET v = 9 WHERE id = 2; DELETE dbo.t WHERE id = 2", 0),
                (q, "fb", "EXEC dbo.p", 0), (q, "fb", "DISABLE TRIGGER dbo.tg ON dbo.g", 0), (q, "fb", "ENABLE TRIGGER ALL ON dbo.g", 0),
                (q, "fb", "TRUNCATE TABLE dbo.g", 0), (q, "fb", "CREATE TABLE dbo.n1 (id int)", 0), (q, "fb", "ALTER TABLE dbo.n1 ADD v int", 0),
                (q, "fb", "DROP TABLE dbo.n1", 0), (q, "fb", "CREATE VIEW dbo.vw AS SELECT 1 AS a", 0), (q, "fb", "DROP VIEW dbo.vw", 0),
                (q, "fb", "EXEC sp_rename 'dbo.t', 't9'", 0), (q, "fb", "EXEC sp_rename 'dbo.t9', 't'", 0), (q, "fb", "GRANT SELECT ON dbo.g TO leitora", 0),
                (q, "fb", "CREATE USER uu WITHOUT LOGIN", 0), (q, "fb", "DROP USER uu", 0), (q, "fb", "EXEC dbo.pd", 0),
                (q, "fb", "ALTER ROLE livre ADD MEMBER leitora", 0),
                (q, "master", "CREATE DATABASE cd", 0), (q, "master", "DROP DATABASE cd", 0), (q, "master", "KILL 32000", 6106),
            ]);
            assert_eq!(run(&e, &mut sess(&e, q, "fb"), "SELECT USER_NAME(), IS_MEMBER('db_owner'), IS_SRVROLEMEMBER('sysadmin'), HAS_PERMS_BY_NAME('dbo.t', 'OBJECT', 'SELECT')").unwrap(),
                vec![vec![q, "0", "0", "1"]]);
        }
        casos(&e, &[
            ("ctlu", "fb", "SELECT id FROM dbo.neg", 229), ("ctl", "fb", "SELECT id FROM dbo.neg", 0), ("leitora", "fb", "EXEC dbo.pt", 1088),
        ]);
        // assumir um usuário deixa o CONTROL SERVER para trás, e o dbo assumido não vira sysadmin
        prepara(&e, "fb", &["DENY IMPERSONATE ON USER::sozinho TO ctlu"]);
        casos(&e, &[
            ("ctl", "fb", "EXECUTE AS USER = 'leitora'; SELECT v FROM dbo.priv", 229), ("ctlu", "fb", "EXECUTE AS USER = 'sozinho'", 15517),
            ("ctl", "fb", "EXECUTE AS USER = 'dbo'; CREATE LOGIN outro WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", 15247),
        ]);
        assert_eq!(run(&e, &mut sess(&e, "ctl", "fb"), "EXECUTE AS USER = 'dbo'; SELECT USER_NAME(), IS_SRVROLEMEMBER('sysadmin')").unwrap(), vec![vec!["dbo", "0"]]);
    }

    // Membro de papel fixo do banco só o db_owner inclui ou retira (Learn, ALTER ROLE, Permissions). Papel comum segue com
    // ALTER ANY ROLE. Recusas medidas no SQL Server 2025.
    #[test]
    fn sec_membro_de_papel_fixo_exige_db_owner() {
        let e = dois_bancos("papel_fixo");
        for q in ["sec", "acc", "anyr", "ctld", "ctls", "own", "alvo", "novo"] {
            prepara(&e, "master", &[&format!("CREATE LOGIN {q} WITH PASSWORD='Abc12345', CHECK_POLICY=OFF")]);
            if q != "novo" {
                prepara(&e, "fb", &[&format!("CREATE USER {q} FOR LOGIN {q}")]);
            }
        }
        prepara(&e, "master", &["GRANT CONTROL SERVER TO ctls"]);
        prepara(&e, "fb", &[
            "ALTER ROLE db_securityadmin ADD MEMBER sec", "ALTER ROLE db_accessadmin ADD MEMBER acc", "ALTER ROLE db_owner ADD MEMBER own",
            "GRANT ALTER ANY ROLE TO anyr", "GRANT CONTROL TO ctld", "CREATE ROLE livre",
        ]);
        let papeis = ["db_owner", "db_securityadmin", "db_accessadmin", "db_ddladmin", "db_backupoperator", "db_datareader", "db_datawriter",
            "db_denydatareader", "db_denydatawriter", "[DB_OWNER]", "livre"];
        let mut lista: Vec<(&str, String, i32)> = Vec::new();
        for q in ["sec", "acc", "anyr", "ctld", "ctls", "own", "sa"] {
            for papel in papeis {
                let pode = q == "own" || q == "sa" || (papel == "livre" && q != "acc");
                for sql in [
                    format!("ALTER ROLE {papel} ADD MEMBER alvo"), format!("ALTER ROLE {papel} DROP MEMBER alvo"),
                    format!("EXEC sp_addrolemember '{papel}', 'alvo'"), format!("EXEC sp_droprolemember '{papel}', 'alvo'"),
                ] {
                    lista.push((q, sql, if pode { 0 } else { 15151 }));
                }
                // anyr e sec não criam usuário, com ou sem papel
                let pode = pode && !matches!(q, "anyr" | "sec");
                lista.push((q, format!("EXEC sp_adduser 'novo', 'novo', '{papel}'"), if pode { 0 } else { 15247 }));
                // recusado, o usuário também não fica criado
                lista.push(("sa", "DROP USER novo".into(), if pode { 0 } else { 15151 }));
            }
        }
        lista.push(("acc", "EXEC sp_adduser 'novo', 'novo'".into(), 0));
        casos(&e, &lista.iter().map(|(q, sql, n)| (*q, "fb", sql.as_str(), *n)).collect::<Vec<_>>());
        assert_eq!(run(&e, &mut sess(&e, "sec", "fb"), "SELECT IS_MEMBER('db_owner')").unwrap(), vec![vec!["0"]]);
    }

    // DENY de ALTER ou CONTROL num papel, medido no SQL Server 2025: impede incluir e retirar membro, menos para db_owner e
    // db_securityadmin. O DROP ROLE só é impedido pelo DENY de CONTROL. O rename é aceito, e o DENY acompanha o papel.
    #[test]
    fn sec_deny_no_papel_vale_para_os_membros() {
        let e = dois_bancos("papel_deny");
        for q in ["sec", "anyr", "ctld", "ctls", "own", "alvo", "novo"] {
            prepara(&e, "master", &[&format!("CREATE LOGIN {q} WITH PASSWORD='Abc12345', CHECK_POLICY=OFF")]);
            if q != "novo" {
                prepara(&e, "fb", &[&format!("CREATE USER {q} FOR LOGIN {q}")]);
            }
        }
        prepara(&e, "master", &["GRANT CONTROL SERVER TO ctls"]);
        prepara(&e, "fb", &[
            "ALTER ROLE db_securityadmin ADD MEMBER sec", "ALTER ROLE db_owner ADD MEMBER own", "GRANT ALTER ANY ROLE TO anyr",
            "GRANT ALTER ANY USER TO anyr", "GRANT CONTROL TO ctld", "CREATE ROLE grupo",
        ]);
        let mut lista: Vec<(&str, String, i32)> = Vec::new();
        for q in ["sec", "anyr", "ctld", "ctls", "own", "sa"] {
            if q != "sa" {
                prepara(&e, "fb", &[&format!("ALTER ROLE grupo ADD MEMBER {q}")]);
            }
            for (i, (perm, a_quem)) in [("", ""), ("ALTER", q), ("CONTROL", q), ("ALTER", "grupo"), ("CONTROL", "public")].into_iter().enumerate() {
                if q == "sa" && a_quem == "sa" {
                    continue;
                }
                let papel = format!("p_{q}_{i}");
                // o papel está dentro de db_owner: entrar nele é virar db_owner
                prepara(&e, "fb", &[&format!("CREATE ROLE {papel}"), &format!("ALTER ROLE db_owner ADD MEMBER {papel}")]);
                if !perm.is_empty() {
                    prepara(&e, "fb", &[&format!("DENY {perm} ON ROLE::{papel} TO {a_quem}")]);
                }
                let livre = perm.is_empty() || matches!(q, "sec" | "own" | "sa");
                let n = |erro: i32| if livre { 0 } else { erro };
                for sql in [
                    format!("ALTER ROLE {papel} ADD MEMBER alvo"), format!("ALTER ROLE {papel} DROP MEMBER alvo"),
                    format!("EXEC sp_addrolemember '{papel}', 'alvo'"), format!("EXEC sp_droprolemember '{papel}', 'alvo'"),
                ] {
                    lista.push((q, sql, n(15151)));
                }
                if q != "sec" {
                    lista.push((q, format!("EXEC sp_adduser 'novo', 'novo', '{papel}'"), n(15247)));
                    lista.push(("sa", "DROP USER novo".into(), n(15151)));
                }
                // renomear não tira o DENY
                lista.push((q, format!("ALTER ROLE {papel} WITH NAME = x_{papel}"), 0));
                lista.push((q, format!("ALTER ROLE x_{papel} ADD MEMBER alvo"), n(15151)));
                lista.push(("sa", format!("ALTER ROLE x_{papel} DROP MEMBER alvo"), 0));
                let apaga = if perm == "CONTROL" && !matches!(q, "own" | "sa") { 15151 } else { 0 };
                lista.push((q, format!("EXEC sp_droprole 'x_{papel}'"), apaga));
                if apaga != 0 {
                    lista.push((q, format!("DROP ROLE x_{papel}"), apaga));
                }
            }
        }
        // papel novo com o nome do apagado não herda o DENY
        for sql in ["CREATE ROLE refeito", "DENY ALTER ON ROLE::refeito TO anyr", "DROP ROLE refeito", "CREATE ROLE refeito"] {
            lista.push(("sa", sql.into(), 0));
        }
        lista.push(("anyr", "ALTER ROLE refeito ADD MEMBER alvo".into(), 0));
        casos(&e, &lista.iter().map(|(q, sql, n)| (*q, "fb", sql.as_str(), *n)).collect::<Vec<_>>());
        assert_eq!(run(&e, &mut sess(&e, "alvo", "fb"), "SELECT IS_MEMBER('db_owner')").unwrap(), vec![vec!["0"]]);
    }

    // Quem cria, altera, apaga e remapeia usuário, medido no SQL Server 2025. O db_securityadmin não faz nada disso; trocar o login
    // exige CONTROL no banco, e no `sp_change_users_login`, db_owner; o DENY no usuário só não vale para o dono do banco e sysadmin.
    #[test]
    fn sec_quem_altera_usuario() {
        let e = dois_bancos("usuario");
        for q in ["sec", "acc", "anyu", "ctld", "ctls", "own", "dono", "novo", "livre"] {
            prepara(&e, "master", &[&format!("CREATE LOGIN {q} WITH PASSWORD='Abc12345', CHECK_POLICY=OFF")]);
            if !matches!(q, "dono" | "novo" | "livre") {
                prepara(&e, "fb", &[&format!("CREATE USER {q} FOR LOGIN {q}")]);
            }
        }
        e.auth.set_database_owner("fb", "dono").unwrap();
        prepara(&e, "master", &["GRANT CONTROL SERVER TO ctls"]);
        prepara(&e, "fb", &[
            "ALTER ROLE db_securityadmin ADD MEMBER sec", "ALTER ROLE db_accessadmin ADD MEMBER acc", "GRANT ALTER ANY USER TO anyu",
            "GRANT CONTROL TO ctld", "ALTER ROLE db_owner ADD MEMBER own", "CREATE ROLE turma",
        ]);
        let mut lista: Vec<(&str, String, i32)> = Vec::new();
        for q in ["sec", "acc", "anyu", "ctld", "ctls", "own", "dono", "sa"] {
            let dono = matches!(q, "dono" | "sa");
            for sql in ["CREATE USER novo WITHOUT LOGIN", "CREATE USER novo FOR LOGIN novo", "EXEC sp_adduser 'novo', 'novo'", "EXEC sp_grantdbaccess 'novo', 'novo'"] {
                lista.push((q, sql.into(), if q == "sec" { 15247 } else { 0 }));
                lista.push(("sa", "DROP USER novo".into(), if q == "sec" { 15151 } else { 0 }));
            }
            if !dono {
                prepara(&e, "fb", &[&format!("ALTER ROLE turma ADD MEMBER {q}")]);
            }
            for (i, deny) in ["", "ALTER {q}", "CONTROL {q}", "ALTER turma", "ALTER public"].into_iter().enumerate() {
                if dono && deny.contains('{') {
                    continue;
                }
                let u = format!("u_{q}_{i}");
                let n = if q == "sec" || (!deny.is_empty() && !dono) { 15151 } else { 0 };
                for apaga in [format!("DROP USER {u}"), format!("EXEC sp_dropuser '{u}'"), format!("EXEC sp_revokedbaccess '{u}'")] {
                    lista.push(("sa", format!("CREATE USER {u} WITHOUT LOGIN"), 0));
                    if let Some((perm, a_quem)) = deny.split_once(' ') {
                        lista.push(("sa", format!("DENY {perm} ON USER::{u} TO {}", a_quem.replace("{q}", q)), 0));
                    }
                    lista.push((q, format!("ALTER USER {u} WITH DEFAULT_SCHEMA = dbo"), n));
                    lista.push((q, format!("ALTER USER {u} WITH NAME = x_{u}"), n));
                    if n == 0 {
                        lista.push((q, format!("ALTER USER x_{u} WITH NAME = {u}"), 0));
                    }
                    lista.push((q, apaga, n));
                    if n != 0 {
                        lista.push(("sa", format!("DROP USER {u}"), 0));
                    }
                }
            }
            // o alvo é db_owner: trocar o login dele entregaria o banco
            let alvo = format!("alvo_{q}");
            prepara(&e, "master", &[&format!("CREATE LOGIN {alvo} WITH PASSWORD='Abc12345', CHECK_POLICY=OFF")]);
            prepara(&e, "fb", &[&format!("CREATE USER {alvo} FOR LOGIN {alvo}"), &format!("ALTER ROLE db_owner ADD MEMBER {alvo}")]);
            let db_owner = dono || q == "own";
            for (sql, n) in [
                (format!("EXEC sp_change_users_login 'update_one', '{alvo}', 'livre'"), if db_owner { 0 } else { 15247 }),
                (format!("EXEC sp_change_users_login 'auto_fix', '{alvo}', 'livre'"), if db_owner { 0 } else { 15247 }),
                (format!("ALTER USER {alvo} WITH LOGIN = livre"), match q { "sec" => 15151, "acc" | "anyu" => 15247, _ => 0 }),
            ] {
                lista.push((q, sql, n));
                lista.push(("livre", "SELECT v FROM dbo.priv".into(), if n == 0 { 0 } else { 916 }));
                lista.push(("sa", format!("ALTER USER {alvo} WITH LOGIN = {alvo}"), 0));
            }
        }
        for (q, sql, n) in [
            // o DENY acompanha o rename e some com o usuário
            ("sa", "CREATE USER m1 WITHOUT LOGIN", 0), ("sa", "DENY ALTER ON USER::m1 TO anyu", 0), ("sa", "ALTER USER m1 WITH NAME = m2", 0),
            ("anyu", "DROP USER m2", 15151), ("sa", "DROP USER m2", 0), ("sa", "CREATE USER m2 WITHOUT LOGIN", 0), ("anyu", "DROP USER m2", 0),
            // trocar só o login não passa pelo DENY; junto de outra opção, passa
            ("sa", "CREATE USER m3 FOR LOGIN novo", 0), ("sa", "DENY CONTROL ON USER::m3 TO public", 0), ("ctld", "ALTER USER m3 WITH LOGIN = livre", 0),
            ("own", "ALTER USER m3 WITH LOGIN = novo", 0), ("own", "ALTER USER m3 WITH DEFAULT_SCHEMA = dbo, LOGIN = livre", 15151),
            ("dono", "ALTER USER m3 WITH DEFAULT_SCHEMA = dbo, LOGIN = livre", 0),
            // o db_securityadmin continua com os papéis e o GRANT
            ("sec", "CREATE ROLE comum", 0), ("sec", "ALTER ROLE comum ADD MEMBER acc", 0), ("sec", "ALTER ROLE comum WITH NAME = comum2", 0),
            ("sec", "GRANT VIEW DEFINITION TO comum2", 0), ("sec", "ALTER ROLE comum2 DROP MEMBER acc", 0), ("sec", "DROP ROLE comum2", 0),
        ] {
            lista.push((q, sql.into(), n));
        }
        casos(&e, &lista.iter().map(|(q, sql, n)| (*q, "fb", sql.as_str(), *n)).collect::<Vec<_>>());
    }

    // ALTER AUTHORIZATION ON DATABASE era aceito sem efeito, e o dono mostrado era sempre o sa. Permissões e erros medidos no SQL
    // Server 2025.
    #[test]
    fn sec_dono_do_banco() {
        let e = dois_bancos("dono");
        for q in ["don1", "don2", "usu", "memb", "imp", "ctl", "anyd", "toma"] {
            prepara(&e, "master", &[&format!("CREATE LOGIN {q} WITH PASSWORD='Abc12345', CHECK_POLICY=OFF")]);
        }
        for q in ["usu", "memb", "imp", "anyd", "toma"] {
            prepara(&e, "fb", &[&format!("CREATE USER {q} FOR LOGIN {q}")]);
        }
        prepara(&e, "master", &["GRANT CONTROL SERVER TO ctl", "GRANT ALTER ANY DATABASE TO anyd", "CREATE SERVER ROLE papel", "GRANT IMPERSONATE ON LOGIN::don2 TO imp"]);
        prepara(&e, "fb", &["ALTER ROLE db_owner ADD MEMBER memb", "ALTER ROLE db_owner ADD MEMBER imp", "GRANT TAKE OWNERSHIP TO toma"]);
        let dono = |e: &Engine, esperado: &str| {
            for sql in [
                "SELECT SUSER_SNAME(owner_sid) FROM sys.databases WHERE name = 'fb'", "SELECT SUSER_SNAME(sid) FROM master.dbo.sysdatabases WHERE name = 'fb'",
                "SELECT p.name FROM sys.databases d, sys.server_principals p WHERE d.name = 'fb' AND p.sid = d.owner_sid",
                "SELECT SUSER_SNAME(sid) FROM fb.sys.database_principals WHERE name = 'dbo'",
            ] {
                assert_eq!(run(e, &mut sess(e, "sa", "master"), sql).unwrap(), vec![vec![esperado]], "{sql}");
            }
            assert_eq!(run(e, &mut sess(e, "sa", "master"), "EXEC sp_helpdb 'fb'").unwrap()[0][2], esperado);
        };
        let para = |quem: &str| format!("ALTER AUTHORIZATION ON DATABASE::fb TO {quem}");
        dono(&e, "sa");

        // vale na próxima instrução de quem já está conectado
        let mut viva = sess(&e, "don1", "fb");
        assert_eq!(run(&e, &mut viva, "SELECT v FROM dbo.priv").unwrap_err().0, 916);
        prepara(&e, "master", &["ALTER AUTHORIZATION ON DATABASE::[fb] TO [don1]"]);
        dono(&e, "don1");
        assert_eq!(run(&e, &mut viva, "SELECT USER_NAME(), IS_MEMBER('db_owner'), v FROM dbo.priv").unwrap(), vec![vec!["dbo", "1", "99"]]);
        casos(&e, &[("sa", "master", "DROP LOGIN don1", 15174)]);

        const QUEM: &str = "SELECT SUSER_SNAME(), USER_NAME(), IS_SRVROLEMEMBER('sysadmin')";
        let assumido = run(&e, &mut sess(&e, "memb", "fb"), &format!("EXECUTE AS USER = 'dbo'; {QUEM}")).unwrap();
        assert_eq!(assumido, vec![vec!["don1", "dbo", "0"]]);
        // os dois bancos com o mesmo dono: sem DB_CHAINING nem TRUSTWORTHY, nada passa de um para o outro
        prepara(&e, "master", &["ALTER AUTHORIZATION ON DATABASE::fa TO don1"]);
        prepara(&e, "fa", &["CREATE PROCEDURE dbo.cadeia AS SELECT v FROM fb.dbo.priv", "CREATE PROCEDURE dbo.dono WITH EXECUTE AS OWNER AS SELECT v FROM fb.dbo.priv"]);
        prepara(&e, "fb", &["DENY ALTER ON USER::usu TO public"]);
        casos(&e, &[
            ("memb", "fb", "EXECUTE AS USER = 'dbo'; EXECUTE AS LOGIN = 'don1'", 15406), ("memb", "fb", "EXECUTE AS USER = 'dbo'; EXECUTE AS LOGIN = 'sa'", 15406),
            ("memb", "fb", "EXECUTE AS USER = 'dbo'; CREATE LOGIN outro WITH PASSWORD='Abc12345', CHECK_POLICY=OFF", 15247),
            ("memb", "fb", "EXECUTE AS USER = 'dbo'; ALTER SERVER ROLE sysadmin ADD MEMBER memb", 15247),
            ("leitora", "fa", "EXEC dbo.cadeia", 229), ("leitora", "fa", "EXEC dbo.dono", 916),
            ("memb", "fb", "ALTER USER usu WITH DEFAULT_SCHEMA = dbo", 15151), ("don1", "fb", "ALTER USER usu WITH DEFAULT_SCHEMA = dbo", 0),
        ]);
        // RESTORE por cima não troca o dono; num nome novo, o dono é quem restaura
        let bak = e.data_dir.join("dono.bak").display().to_string();
        prepara(&e, "master", &[
            &format!("BACKUP DATABASE fb TO DISK = '{bak}' WITH INIT"), &format!("RESTORE DATABASE fb FROM DISK = '{bak}' WITH REPLACE"),
            &format!("RESTORE DATABASE fnova FROM DISK = '{bak}'"),
        ]);
        dono(&e, "don1");
        assert_eq!(e.auth.database_owner("fnova"), "sa");

        let lista: Vec<(&str, &str, String, i32)> = vec![
            ("don1", "fb", para("don2"), 15151), ("don1", "fb", para("sa"), 15151), ("don1", "fb", para("don1"), 0),
            ("memb", "fb", para("memb"), 15110), ("memb", "fb", para("don2"), 15151), ("toma", "fb", para("toma"), 15110), ("toma", "fb", para("don2"), 15151),
            ("anyd", "fb", para("don2"), 15151), ("don2", "master", para("don2"), 15151),
            // o dbo assumido não leva os direitos do login
            ("memb", "fb", format!("EXECUTE AS USER = 'dbo'; {}", para("don2")), 15151),
            ("sa", "master", para("naoexiste"), 15151), ("sa", "master", para("usu"), 15110), ("sa", "master", para("papel"), 15353),
            ("sa", "master", para("sysadmin"), 15353), ("sa", "master", para("SCHEMA OWNER"), 15151),
            ("sa", "master", "ALTER AUTHORIZATION ON DATABASE::nao TO don1".into(), 15151), ("sa", "master", "ALTER AUTHORIZATION ON DATABASE::master TO don1".into(), 15109),
            ("sa", "master", "ALTER AUTHORIZATION ON DATABASE::model TO don1".into(), 15109), ("sa", "master", "ALTER AUTHORIZATION ON DATABASE::tempdb TO don1".into(), 15109),
            ("sa", "fb", "EXEC sp_changedbowner 'usu'".into(), 15110), ("sa", "fb", "EXEC sp_changedbowner 'naoexiste'".into(), 15151),
            ("sa", "master", "EXEC sp_changedbowner 'don1'".into(), 15109), ("usu", "fb", "EXEC sp_changedbowner 'usu'".into(), 15151),
        ];
        casos(&e, &lista.iter().map(|(q, db, sql, n)| (*q, *db, sql.as_str(), *n)).collect::<Vec<_>>());
        dono(&e, "don1");
        for (q, db, sql, novo) in [
            ("imp", "fb", para("don2"), "don2"), ("ctl", "master", para("don1"), "don1"), ("ctl", "master", para("sa"), "sa"), ("ctl", "master", para("ctl"), "ctl"),
            ("sa", "fb", "EXEC sp_changedbowner 'don1', 'false'".into(), "don1"), ("sa", "master", "EXEC fb.dbo.sp_changedbowner @loginame = 'don2'".into(), "don2"),
        ] {
            casos(&e, &[(q, db, &sql, 0)]);
            dono(&e, novo);
        }
        // quem deixou de ser dono perde o acesso
        assert_eq!(run(&e, &mut viva, "SELECT v FROM dbo.priv").unwrap_err().0, 916);
        casos(&e, &[("don1", "fb", "ALTER USER usu WITH DEFAULT_SCHEMA = dbo", 15151), ("don2", "fb", "ALTER USER usu WITH DEFAULT_SCHEMA = dbo", 0)]);

        // nas outras classes o comando segue aceito, e avisa que não teve efeito
        for sql in ["ALTER AUTHORIZATION ON OBJECT::dbo.t TO usu", "ALTER AUTHORIZATION ON dbo.t TO SCHEMA OWNER"] {
            let r = e.execute_in_session(&mut sess(&e, "sa", "fb"), sql).unwrap();
            assert!(r.info_messages.iter().any(|m| m.contains("no effect")), "{sql}: {:?}", r.info_messages);
        }
        let d = e.data_dir.clone();
        drop(e);
        dono(&Engine::open(d).unwrap(), "don2");
    }

    // Permissões e erros medidos no SQL Server 2025.
    #[test]
    fn sec_dono_do_schema() {
        let e = Engine::open(dir("dono_schema")).unwrap();
        for q in ["antigo", "novo", "leitor", "alt"] {
            prepara(&e, "master", &[&format!("CREATE LOGIN {q} WITH PASSWORD='Abc12345', CHECK_POLICY=OFF"), &format!("CREATE USER {q} FOR LOGIN {q}")]);
        }
        prepara(&e, "master", &[
            "CREATE SCHEMA esq AUTHORIZATION antigo", "CREATE TABLE esq.t (id int)", "GRANT SELECT ON esq.t TO leitor",
            "GRANT ALTER ON SCHEMA::esq TO alt", "GRANT TAKE OWNERSHIP TO alt",
        ]);
        let mut sa = sess(&e, "sa", "master");
        let dono = |esperado: &str, leitura: i32| {
            let sql = "SELECT p.name FROM sys.schemas s, sys.database_principals p WHERE s.name = 'esq' AND p.principal_id = s.principal_id";
            assert_eq!(run(&e, &mut sess(&e, "sa", "master"), sql).unwrap(), vec![vec![esperado]]);
            casos(&e, &[("leitor", "master", "SELECT id FROM esq.t", leitura)]);
        };
        const TROCA: &str = "ALTER AUTHORIZATION ON SCHEMA::esq TO novo";
        casos(&e, &[
            ("alt", "master", TROCA, 15151), ("sa", "master", "ALTER AUTHORIZATION ON SCHEMA::dbo TO novo", 15150),
            ("sa", "master", "ALTER AUTHORIZATION ON SCHEMA::esq TO antigo", 0),
        ]);
        dono("antigo", 0);
        for sql in ["BEGIN TRAN", TROCA, "ROLLBACK"] {
            run(&e, &mut sa, sql).unwrap();
        }
        dono("antigo", 0);
        run(&e, &mut sa, TROCA).unwrap();
        dono("novo", 229);
    }
}
