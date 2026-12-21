//! SEC: seguranca do executor — autorizacao antes de cada statement, DDL de principals/permissoes,
//! EXECUTE AS, funcoes de seguranca, catalogos (`sys.*_permissions`, `*_role_members`...) e
//! procedures de sistema (`sp_addsrvrolemember`, `sp_password`...). A logica de dados mora em `cassql-auth`.

use crate::eval::resolve_object_with_synonym;
use crate::query::RelTable;
use crate::{Engine, ExecResult, ResultSet, SessionState, TypedColumn};
use cassql_auth::{
    Caller, LoginOpts, PermClass, PermSpec, PermVerb, Permission, PermissionState, Verdict,
};
use cassql_core::{CasError, CasResult};
use cassql_sql_parser::{
    AlterRoleAction, AlterTableAction, ColumnConstraint, ColumnDef, Cte, ExecuteAsKind, Expr, FunctionArg, GroupByExpr,
    InsertSource, MergeClause, MergeMatchedAction, ObjectName, OutputClause, PermissionAction, Query, SelectItem, SetExpr,
    Statement, TableConstraint, TableFactor, TableWithJoins, WindowFrameBound,
};
use cassql_types::{SqlType, SqlValue};
use std::collections::BTreeSet;
use std::str::FromStr;

fn sql_err(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql {
        number,
        message: message.into(),
    }
}

fn caller(engine: &Engine, s: &SessionState) -> Caller {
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
        });
    }
    if let Some(v) = cat.get_view_in_db(&db, &schema, &obj) {
        return Some(Resolved {
            db,
            schema: v.schema.clone(),
            name: v.name.clone(),
            cols: Vec::new(),
        });
    }
    None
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

/// SELECT/INSERT/... sobre tabela ou view; `cols` vazio = objeto inteiro, `[""]` = "alguma coluna".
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
        None => engine
            .auth
            .authorize_object(c, &r.db, &r.schema, &r.name, perm, cols),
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
    star: bool,
    qstars: Vec<String>,
    subs: Vec<&'a Query>,
    /// funções chamadas nas expressões (`dbo.f(..)`): as de usuário exigem EXECUTE (as embutidas não estão no catálogo)
    funcs: Vec<&'a ObjectName>,
    /// funções de tabela no FROM (`FROM dbo.f(..)`, `CROSS APPLY dbo.f(..)`): as de usuário exigem SELECT
    tvfs: Vec<&'a ObjectName>,
}

/// Tabela já resolvida de um SELECT, com o alias: serve de escopo externo para a subconsulta correlata.
#[derive(Clone)]
struct OuterTable {
    r: Resolved,
    alias: Option<String>,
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
        Expr::CompoundIdentifier(p) if p.len() >= 2 => r
            .cols
            .push((p[p.len() - 2].to_ascii_lowercase(), p[p.len() - 1].to_ascii_lowercase())),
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
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => r.subs.push(subquery),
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
    check_user_funcs(engine, session, c, &refs.funcs, &refs.tvfs)?;
    for q in refs.subs {
        check_query(engine, session, c, q, ctes, outer)?;
    }
    Ok(())
}

/// Função de usuário chamada NO TEXTO do statement: a escalar exige EXECUTE e a de tabela exige SELECT (como no SQL Server). A
/// chamada dentro de DEFAULT, CHECK, coluna computada, view ou procedure não passa por aqui (cadeia de propriedade), e as funções
/// embutidas não estão no catálogo. Antes um login sem permissão (inclusive com DENY) lia a tabela pelo corpo da função (NEO3A r17).
fn check_user_funcs(engine: &Engine, session: &SessionState, c: &Caller, scalar: &[&ObjectName], tvf: &[&ObjectName]) -> CasResult<()> {
    if scalar.is_empty() && tvf.is_empty() {
        return Ok(());
    }
    let achadas: Vec<(cassql_catalog::FunctionMeta, Permission)> = {
        let cat = engine.catalog.lock().unwrap();
        let busca = |n: &ObjectName| {
            cat.get_function_in_db(n.database().unwrap_or(&session.current_db), n.schema().unwrap_or("dbo"), n.name()).cloned()
        };
        scalar
            .iter()
            .filter_map(|n| busca(n).map(|f| (f, Permission::Execute)))
            .chain(tvf.iter().filter_map(|n| busca(n).map(|f| (f, Permission::Select))))
            .collect()
    };
    for (f, perm) in achadas {
        engine.auth.authorize_object(c, &f.database, &f.schema, &f.name, perm, &[])?;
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
            check_user_funcs(engine, session, c, &refs.funcs, &refs.tvfs)?;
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
                let cols: Vec<String> = if cols.is_empty() {
                    if r.cols.is_empty() { Vec::new() } else { vec![String::new()] }
                } else {
                    cols.into_iter().collect()
                };
                c_authorize(engine, c, &r, Permission::Select, &cols)?;
                scope.push(OuterTable { r, alias: alias.clone() });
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
                    c_authorize(engine, c, &t.r, Permission::Select, std::slice::from_ref(col))?;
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
    if let Some(r) = resolve_table_or_view(engine, session, target) {
        // só as colunas da tabela alvo (`inserted.c`, `deleted.c`); as das outras tabelas do FROM já exigiram SELECT inteiro
        let cols: BTreeSet<String> = refs
            .cols
            .iter()
            .filter(|(q, col)| (q.is_empty() || q == "inserted" || q == "deleted") && r.cols.contains(col))
            .map(|(_, col)| col.clone())
            .collect();
        if refs.star {
            c_authorize(engine, c, &r, Permission::Select, &[])?;
        } else if !cols.is_empty() {
            c_authorize(engine, c, &r, Permission::Select, &cols.into_iter().collect::<Vec<_>>())?;
        }
    }
    check_user_funcs(engine, session, c, &refs.funcs, &refs.tvfs)?;
    for q in refs.subs {
        check_query(engine, session, c, q, &mut Vec::new(), &[])?;
    }
    if let Some(t) = &o.into_table {
        check_obj(engine, session, c, t, Permission::Insert, &[], None)?;
    }
    Ok(())
}

fn c_authorize(engine: &Engine, c: &Caller, r: &Resolved, perm: Permission, cols: &[String]) -> CasResult<()> {
    engine.auth.authorize_object(c, &r.db, &r.schema, &r.name, perm, cols)
}

// ============================================================================
// Autorizacao por statement
// ============================================================================

fn db_owner_or_sysadmin(engine: &Engine, c: &Caller, db: &str) -> bool {
    engine.auth.is_sysadmin_caller(c)
        || (c.as_user.is_none() && engine.auth.database_owner(db).eq_ignore_ascii_case(&c.login))
}

/// Quem precisa ser conferido; `None` = passa direto: dentro de procedure/trigger/função (cadeia de propriedade, salvo SQL
/// dinâmico), autenticação desligada / login interno, ou sysadmin (sem EXECUTE AS USER).
fn caller_to_check(engine: &Engine, session: &SessionState) -> Option<Caller> {
    // o trigger encadeia como a procedure: `INSERT` na tabela com trigger que grava a auditoria dava 229 falso (NEO4B r18)
    if (session.proc_depth > 0 || session.trigger_depth > 0) && !engine.auth.is_dynamic(session.session_id) {
        return None;
    }
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return None;
    }
    Some(c)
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
    check_user_funcs(engine, session, &c, &refs.funcs, &refs.tvfs)?;
    for q in refs.subs {
        check_query(engine, session, &c, q, &mut Vec::new(), &[])?;
    }
    Ok(())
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
    resolve_table_or_view(engine, session, target)
        .map(|r| vec![OuterTable { r, alias: Some(alias.to_string()) }])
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
    let lidas: Vec<String> = match resolve_table_or_view(engine, session, target) {
        Some(r) => {
            let nome = r.name.to_ascii_lowercase();
            let cols: BTreeSet<String> = refs
                .cols
                .iter()
                .filter(|(q, col)| (q.is_empty() || q == alias || q.as_str() == nome) && r.cols.contains(col))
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

// ============================================================================
// Visibilidade de metadados (Learn, "Metadata visibility configuration"): o login vê nos catálogos só os objetos em que tem
// alguma permissão (ou VIEW DEFINITION), e só a própria sessão sem VIEW SERVER STATE. Antes qualquer login via o nome e o texto
// de todas as tabelas, views e procedures, e a lista de sessões (NEO3A r17, item 13). Sem cadeia de propriedade: vale dentro de
// procedure também, como no SQL Server.
// ============================================================================

/// `None` = vê tudo (sysadmin, autenticação desligada, login interno).
fn metadata_caller(engine: &Engine, session: &SessionState) -> Option<Caller> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return None;
    }
    Some(c)
}

fn sees_object(engine: &Engine, c: &Caller, db: &str, schema: &str, name: &str) -> bool {
    db_owner_or_sysadmin(engine, c, db)
        || engine.auth.is_dbo(c, db)
        || !engine.auth.effective_permissions(c, db, Some(schema), Some(name)).is_empty()
        // SELECT em alguma coluna também dá visibilidade
        || engine.auth.can(c, db, Some(schema), Some(name), Permission::Select, &[String::new()]) == Verdict::Allowed
}

/// O objeto `db.schema.name` é visível para a sessão (`OBJECT_DEFINITION`, `sp_helptext`).
pub(crate) fn metadata_visible(engine: &Engine, session: &SessionState, db: &str, schema: &str, name: &str) -> bool {
    metadata_caller(engine, session).is_none_or(|c| sees_object(engine, &c, db, schema, name))
}

/// A sessão vê as outras sessões (`sys.dm_exec_sessions`, `requests`, `connections`, `sysprocesses`, `sp_who`).
pub(crate) fn sees_all_sessions(engine: &Engine, session: &SessionState) -> bool {
    metadata_caller(engine, session).is_none_or(|c| view_server_state(engine, &c))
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
    view_schema: &str,
    cols: &[String],
    rows: &mut Vec<Vec<SqlValue>>,
) {
    let Some(c) = metadata_caller(engine, session) else { return };
    let pos = |n: &str| cols.iter().position(|x| x.eq_ignore_ascii_case(n));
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
    let Some(oi) = pos("object_id").or_else(|| pos("id")) else { return };
    let pi = pos("parent_object_id").or_else(|| pos("parent_id")).or_else(|| pos("parent_obj"));
    let mut by_id: std::collections::HashMap<i64, bool> = std::collections::HashMap::new();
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
/// o `securityadmin` e as duas permissões valem no SQL Server 2022 em diante). O erro é o do `xp_readerrorlog` do SQL Server.
pub(crate) fn check_read_error_log(engine: &Engine, session: &SessionState) -> CasResult<()> {
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    let secadmin = c.as_user.is_none() && engine.auth.server_roles_of(&c.login).iter().any(|r| r.eq_ignore_ascii_case("securityadmin"));
    if secadmin || engine.auth.has_server_permission(&c, Permission::ViewAnyErrorLog) || view_server_state(engine, &c) {
        return Ok(());
    }
    Err(sql_err(
        229,
        "The EXECUTE permission was denied on the object 'xp_readerrorlog', database 'mssqlsystemresource', schema 'sys'.",
    ))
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
        Statement::AlterTable { actions, .. } => {
            for a in actions {
                match a {
                    AlterTableAction::AddColumn(col) => no_subquery_in_def(std::slice::from_ref(col), &[])?,
                    AlterTableAction::AddConstraint(tc) => no_subquery_in_def(&[], std::slice::from_ref(tc))?,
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
            let alias = target.name().to_ascii_lowercase();
            let target = alias_target(target, from);
            let cols: Vec<String> = assignments.iter().map(|a| a.target.name().to_ascii_lowercase()).collect();
            check_obj(engine, session, &c, &target, Permission::Update, &cols, None)?;
            // SELECT nas colunas que o SET e o WHERE leem (Learn, UPDATE, Permissions). Antes bastava "alguma coluna" e só com WHERE
            // ou FROM: `UPDATE t SET id = CASE WHEN seg LIKE 'S%' THEN 1/0 ELSE 1 END` lia `seg` sem SELECT (NEO4A r18)
            let lidas = assignments.iter().map(|a| &a.value).chain(where_clause.iter());
            check_dml_reads(engine, session, &c, &target, &alias, lidas, where_clause.is_some() || !from.is_empty())?;
            check_from(engine, session, &c, from, &names)?;
            check_output(engine, session, &c, &target, output)?;
            let exprs = assignments.iter().map(|a| &a.value).chain(where_clause).chain(top.iter().map(|t| &*t.count));
            let outer = dml_outer(engine, session, &target, &alias);
            check_subs_outer(engine, session, &c, exprs, &names, &outer)
        }
        Statement::Delete { ctes, top, target, output, from, where_clause, .. } => {
            let names = check_stmt_ctes(engine, session, &c, ctes)?;
            let alias = target.name().to_ascii_lowercase();
            let target = alias_target(target, from);
            check_obj(engine, session, &c, &target, Permission::Delete, &[], None)?;
            check_dml_reads(engine, session, &c, &target, &alias, where_clause.iter(), where_clause.is_some() || !from.is_empty())?;
            check_from(engine, session, &c, from, &names)?;
            check_output(engine, session, &c, &target, output)?;
            let outer = dml_outer(engine, session, &target, &alias);
            check_subs_outer(engine, session, &c, where_clause.iter().chain(top.iter().map(|t| &*t.count)), &names, &outer)
        }
        // "Requires the ALTER ANY CONNECTION permission" (Learn: KILL); antes qualquer login derrubava a sessão de outro (NEO2A r16)
        Statement::Kill { spid } => {
            if !engine.auth.has_server_permission(&c, Permission::AlterAnyConnection) {
                return Err(sql_err(6102, "User does not have permission to use the KILL statement."));
            }
            check_subs(engine, session, &c, [spid], &[])
        }
        Statement::Merge { ctes, target, source, on, clauses, output, .. } => {
            let names = check_stmt_ctes(engine, session, &c, ctes)?;
            check_output(engine, session, &c, target, output)?;
            // a origem do MERGE (`USING dbo.t`) e as expressões das cláusulas não eram conferidas: um usuário sem SELECT copiava a
            // tabela para uma #temp (mesma classe dos caminhos do NEO2A r16, achado na revisão da correção)
            let src = TableWithJoins { relation: source.clone(), joins: Vec::new() };
            check_from(engine, session, &c, std::slice::from_ref(&src), &names)?;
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
            check_subs(engine, session, &c, exprs, &names)?;
            check_obj(engine, session, &c, target, Permission::Select, &[String::new()], None)?;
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
        Statement::CreateTable { name, columns, constraints } => {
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
        Statement::AlterSchema { name, transfer } => {
            check_obj(
                engine,
                session,
                &c,
                transfer,
                Permission::Control,
                &[],
                Some((15151, cannot_find("object", "{}", "transfer"))),
            )?;
            engine.auth.authorize_schema_alter(&c, db, name)
        }
        Statement::AlterTable { name, actions } => {
            check_obj(engine, session, &c, name, Permission::Alter, &[], Some((4902, obj_not_found("{}"))))?;
            let mut exprs: Vec<&Expr> = Vec::new();
            if is_special(name.name()) {
                for a in actions {
                    match a {
                        AlterTableAction::AddColumn(col) => table_def_exprs(std::slice::from_ref(col), &[], &mut exprs),
                        AlterTableAction::AddConstraint(tc) => table_def_exprs(&[], std::slice::from_ref(tc), &mut exprs),
                        _ => {}
                    }
                }
            }
            check_subs(engine, session, &c, exprs, &[])
        }
        Statement::CreateIndex { table, .. } | Statement::CreateTrigger { table, .. } => check_obj(
            engine, session, &c, table, Permission::Alter, &[],
            Some((1088, obj_not_found("{}"))),
        ),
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
        Statement::AlterDatabase { name, .. } => {
            let exists = engine.catalog.lock().unwrap().database_exists(name);
            if exists
                && !db_owner_or_sysadmin(engine, &c, name)
                && !engine.auth.has_server_permission(&c, Permission::AlterAnyDatabase)
                && !engine.auth.is_dbo(&c, name)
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
        Statement::DropDatabase { names, .. } => {
            for n in names {
                let exists = engine.catalog.lock().unwrap().database_exists(n);
                if exists && !db_owner_or_sysadmin(engine, &c, n) {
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

/// DBCC que verifica ou encolhe o banco inteiro (CHECKDB, CHECKTABLE, CHECKALLOC, CHECKCATALOG, CHECKFILEGROUP, SHRINKDATABASE,
/// SHRINKFILE): sysadmin ou db_owner (Learn, "Permissions" de cada comando). O `CHECKTABLE` do casSQL verifica o banco todo e
/// devolve a contagem de linhas de todas as tabelas, por isso exige o banco e não só a tabela. Antes qualquer login rodava (NEO3A r17).
pub(crate) fn check_dbcc_db(engine: &Engine, session: &SessionState, command: &str, db: &str) -> CasResult<()> {
    // sem cadeia de propriedade: a permissão do DBCC é de quem chama, mesmo dentro de procedure (como `require_sysadmin`)
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    if db_owner_or_sysadmin(engine, &c, db) || engine.auth.is_dbo(&c, db) {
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

/// `ctes`: CTEs do statement; um nome de CTE no FROM não é a tabela de mesmo nome (`WITH seg AS (..) UPDATE .. FROM t JOIN seg`).
fn check_from(engine: &Engine, session: &SessionState, c: &Caller, from: &[TableWithJoins], ctes: &[String]) -> CasResult<()> {
    let mut tables = Vec::new();
    let mut on = Vec::new();
    let mut subs: Vec<&Query> = Vec::new();
    let mut tvfs: Vec<&ObjectName> = Vec::new();
    for twj in from {
        flatten_from(twj, &mut tables, &mut on, &mut subs, &mut tvfs);
    }
    for (n, _) in tables {
        if n.parts.len() == 1 && ctes.contains(&n.name().to_ascii_lowercase()) {
            continue;
        }
        check_obj(engine, session, c, n, Permission::Select, &[String::new()], None)?;
    }
    check_user_funcs(engine, session, c, &[], &tvfs)?;
    for q in subs {
        check_query(engine, session, c, q, &mut ctes.to_vec(), &[])?;
    }
    // subconsultas no ON e nos argumentos de função de tabela do FROM do UPDATE/DELETE/MERGE
    check_subs(engine, session, c, on, ctes)
}

/// `UPDATE x SET .. FROM dbo.t x`: `x` e alias; devolve a tabela real.
fn alias_target(target: &ObjectName, from: &[TableWithJoins]) -> ObjectName {
    if target.parts.len() == 1 {
        let mut tables = Vec::new();
        let mut on = Vec::new();
        let mut subs = Vec::new();
        let mut tvfs = Vec::new();
        for twj in from {
            flatten_from(twj, &mut tables, &mut on, &mut subs, &mut tvfs);
        }
        for (n, a) in tables {
            if a.as_deref() == Some(&target.name().to_ascii_lowercase()) {
                return n.clone();
            }
        }
    }
    target.clone()
}

fn create_check(engine: &Engine, session: &SessionState, c: &Caller, name: &ObjectName, perm: Permission) -> CasResult<()> {
    if is_special(name.name()) {
        return Ok(());
    }
    let (db, schema) = db_schema_of(session, name);
    engine.auth.authorize_database(c, &db, perm)?;
    engine.auth.authorize_schema_alter(c, &db, &schema)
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
    if session.proc_depth > 0 && !engine.auth.is_dynamic(session.session_id) {
        return Ok(());
    }
    // `#p` é de quem a criou (no SQL Server só a sessão dele a vê): não há EXECUTE a conceder, e o corpo roda com a permissão de
    // quem chama. Antes o login sem EXECUTE no banco não executava a própria `#p`, nem `AS SELECT 1` (229 falso, NEO4A r18)
    if proc_meta.name.starts_with('#') {
        return Ok(());
    }
    let c = caller(engine, session);
    if unchecked(engine, session, &c) {
        return Ok(());
    }
    engine.auth.authorize_object(
        &c,
        &proc_meta.database,
        &proc_meta.schema,
        &proc_meta.name,
        Permission::Execute,
        &[],
    )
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
    match stmt {
        Statement::CreateLogin { name, password, options } => {
            if !engine.auth.can_manage_logins(&c) {
                return Err(no_perm());
            }
            let default_db = opt(options, "DEFAULT_DATABASE");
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
            let self_login = name.eq_ignore_ascii_case(&c.login);
            let manage = engine.auth.can_manage_logins(&c);
            if !manage && !self_login {
                return Err(sql_err(15151, cannot_find("login", name, "alter")));
            }
            if !manage && (enable.is_some() || *unlock || opt(options, "CHECK_POLICY").is_some()
                || (cassql_core::det::is_active() && options.iter().any(|(key, _)| !key.eq_ignore_ascii_case("OLD_PASSWORD")))) {
                return Err(no_perm());
            }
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
            engine.auth.alter_login(name, &o, !manage)?;
            out.message = format!("Login '{}' altered.", name);
        }
        Statement::DropLogin { name } => {
            if !engine.auth.can_manage_logins(&c) {
                return Err(sql_err(15151, cannot_find("login", name, "drop")));
            }
            if !cassql_core::det::is_active() { ensure_not_logged_in(engine, name)?; }
            engine.auth.drop_login_ex(name)?;
            out.message = format!("Login '{}' dropped.", name);
        }
        Statement::CreateUser { name, for_login, default_schema, without_login } => {
            if !engine.auth.can_manage_principals(&c, &db, true) {
                return Err(no_perm());
            }
            let login = if *without_login { "" } else { for_login.as_deref().unwrap_or(name.as_str()) };
            if cassql_core::det::is_active() && engine.auth.get_login(login).is_some_and(|account| account.windows_login || account.entra_login) {
                return Err(no_perm());
            }
            engine.auth.create_user_ex(&db, name, login, default_schema.as_deref())?;
            out.message = format!("User '{}' created.", name);
        }
        Statement::AlterUser { name, default_schema, new_name, login } => {
            if !engine.auth.can_manage_principals(&c, &db, true) {
                return Err(sql_err(15151, cannot_find("user", name, "alter")));
            }
            // remapear o login exige CONTROL no banco (Learn, ALTER USER, Permissions)
            if login.is_some() && engine.auth.authorize_database(&c, &db, Permission::Control).is_err() {
                return Err(no_perm());
            }
            if cassql_core::det::is_active() && (name.eq_ignore_ascii_case("dbo") || name.eq_ignore_ascii_case("guest")
                || login.as_deref().and_then(|login| engine.auth.get_login(login)).is_some_and(|account| account.windows_login || account.entra_login))
            {
                return Err(no_perm());
            }
            engine
                .auth
                .alter_user(&db, name, new_name.as_deref(), login.as_deref(), default_schema.as_deref())?;
            out.message = format!("User '{}' altered.", name);
        }
        Statement::DropUser { if_exists, name } => {
            if !engine.auth.can_manage_principals(&c, &db, true) {
                return Err(sql_err(15151, cannot_find("user", name, "drop")));
            }
            if let Err(e) = engine.auth.drop_user_ex(&db, name) {
                if !*if_exists || (cassql_core::det::is_active() && !matches!(e, CasError::Sql { number: 15151, .. })) {
                    return Err(e);
                }
            }
            out.message = format!("User '{}' dropped.", name);
        }
        Statement::CreateRole { name, .. } => {
            if !engine.auth.can_manage_principals(&c, &db, false) {
                return Err(no_perm());
            }
            engine.auth.create_role(&db, name)?;
            out.message = format!("Role '{}' created.", name);
        }
        Statement::AlterRole { name, action } => {
            if !engine.auth.can_manage_principals(&c, &db, false) {
                return Err(sql_err(15151, cannot_find("role", name, "alter")));
            }
            if cassql_core::det::is_active() && engine.auth.role_requires_dbo(&db, name)?
                && !engine.auth.is_dbo(&c, &db)
            {
                return Err(no_perm());
            }
            match action {
                AlterRoleAction::AddMember(m) => engine.auth.add_role_member_ex(&db, name, m)?,
                AlterRoleAction::DropMember(m) => engine.auth.drop_role_member_ex(&db, name, m)?,
                AlterRoleAction::NewName(n) => engine.auth.rename_role(&db, name, n)?,
            }
            out.message = format!("Role '{}' altered.", name);
        }
        Statement::CreateServerRole { name, authorization } => {
            if !engine.auth.can_manage_server_roles(&c) {
                return Err(sql_err(
                    262,
                    "CREATE SERVER ROLE permission denied in database 'master'.",
                ));
            }
            engine
                .auth
                .create_server_role(name, authorization.as_deref())?;
            out.message = format!("Server role '{}' created.", name);
        }
        Statement::AlterServerRole { name, action } => {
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
            if !engine.auth.can_manage_server_roles(&c) {
                return Err(sql_err(15151, cannot_find("server role", name, "drop")));
            }
            engine.auth.drop_server_role(name)?;
            out.message = format!("Server role '{}' dropped.", name);
        }
        Statement::DropRole { if_exists, name } => {
            if !engine.auth.can_manage_principals(&c, &db, false) {
                return Err(sql_err(15151, cannot_find("role", name, "drop")));
            }
            if let Err(e) = engine.auth.drop_role_ex(&db, name) {
                if !*if_exists || (cassql_core::det::is_active() && !matches!(e, CasError::Sql { number: 15151, .. })) {
                    return Err(e);
                }
            }
            out.message = format!("Role '{}' dropped.", name);
        }
        Statement::Permission {
            action,
            permissions,
            on_object,
            principals,
            with_grant_option,
            cascade,
            columns,
            class,
            as_principal,
            ..
        } => exec_permission(
            engine, session, &c, *action, permissions, on_object.as_ref(), principals,
            *with_grant_option, *cascade, columns, class.as_deref(), as_principal.as_deref(), out,
        )?,
        Statement::ExecuteAs { kind, principal, no_revert } => {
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
            if let Some((login, _)) = engine.auth.revert(session.session_id) {
                session.login_name = login;
                refresh_user_name(engine, session);
            }
        }
        _ => {}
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
    with_grant_option: bool,
    cascade: bool,
    columns: &[String],
    class: Option<&str>,
    as_principal: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<()> {
    let db = session.current_db.as_str();
    let verb = match action {
        PermissionAction::Grant => PermVerb::Grant { with_grant_option },
        PermissionAction::Deny => PermVerb::Deny,
        PermissionAction::Revoke => PermVerb::Revoke { cascade },
    };
    for p_str in permissions {
        let perm = Permission::from_str(p_str)?;
        for grantee in principals {
            let grantee = clean(grantee);
            // escopo de servidor: permissao exclusiva de servidor, ou ON LOGIN::x / SERVER ROLE::x
            let server_target = matches!(class, Some("LOGIN") | Some("SERVER"));
            if (on_object.is_none() && perm.is_server_level()) || server_target {
                let obj = on_object.map(|o| clean(o.name()));
                engine
                    .auth
                    .apply_server_permission(c, &grantee, perm, obj.as_deref(), verb)?;
                continue;
            }
            let (pclass, object) = perm_spec_object(engine, session, class, on_object)?;
            let spec = PermSpec {
                class: pclass,
                object,
                columns: columns.to_vec(),
                permission: perm,
            };
            engine
                .auth
                .apply_permission(c, db, &grantee, &spec, verb, as_principal)?;
        }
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
    let mut push = |ent: &str, p: &Permission| {
        rows.push(vec![
            SqlValue::String(ent.to_string()),
            SqlValue::String(String::new()),
            SqlValue::String(p.to_string()),
        ]);
    };
    match class.as_str() {
        "DATABASE" => {
            let d = secur.as_deref().map(clean).unwrap_or_else(|| session.current_db.clone());
            for p in engine.auth.effective_permissions(&c, &d, None, None) {
                push("database", &p);
            }
        }
        "OBJECT" => {
            let sec = secur.unwrap_or_default();
            let on = ObjectName::from_parts(sec.split('.').map(clean).collect());
            if let Some(r) = resolve_table_or_view(engine, session, &on) {
                for p in engine.auth.effective_permissions(&c, &r.db, Some(&r.schema), Some(&r.name)) {
                    push(&format!("{}.{}", r.schema, r.name), &p);
                }
            }
        }
        _ => {
            for (p, _, _) in Permission::server_permissions() {
                if engine.auth.has_server_permission(&c, p) {
                    push("server", &p);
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
            let rows = rows_in
                .into_iter()
                .map(|p| {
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
                        }
                    };
                    let (st, std) = state_cols(p.state);
                    vec![
                        SqlValue::I8(class),
                        text(cdesc),
                        SqlValue::I32(major),
                        SqlValue::I32(minor),
                        SqlValue::I32(p.grantee_id),
                        SqlValue::I32(p.grantor_id),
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
        "dm_database_encryption_keys" => {
            let cat = engine.catalog.lock().unwrap();
            let rows = engine
                .auth
                .encrypted_databases()
                .into_iter()
                .filter_map(|(n, at)| {
                    let id = cat.get_database(&n)?.database_id;
                    let ts = SqlValue::datetime_micros(at.timestamp_micros());
                    Some(vec![
                        SqlValue::I32(id),
                        SqlValue::I32(3),
                        ts.clone(),
                        ts.clone(),
                        ts.clone(),
                        ts.clone(),
                        ts,
                        text("AES"),
                        SqlValue::I32(256),
                        SqlValue::Null,
                        text("CERTIFICATE"),
                        SqlValue::F32(0.0),
                        text("ENCRYPTED"),
                        SqlValue::I32(0),
                        text("IDLE"),
                        SqlValue::Null,
                    ])
                })
                .collect();
            Some(ResultSet {
                columns: vec![
                    col("database_id", SqlType::Int, false),
                    col("encryption_state", SqlType::Int, false),
                    col("create_date", SqlType::DateTime, false),
                    col("regenerate_date", SqlType::DateTime, false),
                    col("modify_date", SqlType::DateTime, false),
                    col("set_date", SqlType::DateTime, false),
                    col("opened_date", SqlType::DateTime, false),
                    col("key_algorithm", nv(32), true),
                    col("key_length", SqlType::Int, true),
                    col("encryptor_thumbprint", SqlType::VarBinary { max: Some(20) }, true),
                    col("encryptor_type", nv(32), true),
                    col("percent_complete", SqlType::Real, false),
                    col("encryption_state_desc", nv(32), true),
                    col("encryption_scan_state", SqlType::Int, true),
                    col("encryption_scan_state_desc", nv(32), true),
                    col("encryption_scan_modify_date", SqlType::DateTime, true),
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
    let k = Arc::new(KeyHierarchy::open(&engine.data_dir, None)?);
    m.insert(engine.data_dir.clone(), k.clone());
    Ok(k)
}

/// Chaves simetricas abertas por sessao: `(spid, banco, nome)`.
fn open_keys() -> &'static Mutex<std::collections::HashSet<(u16, String, String)>> {
    static O: OnceLock<Mutex<std::collections::HashSet<(u16, String, String)>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// `ALTER DATABASE x SET ENCRYPTION ON|OFF` (acao chega como texto): `Some(true|false)` ou `None`.
pub(crate) fn tde_action(action: &str) -> Option<bool> {
    let up = action.to_ascii_uppercase();
    let w: Vec<&str> = up.split_whitespace().collect();
    let i = w.iter().position(|t| *t == "ENCRYPTION")?;
    match w.get(i + 1).copied() {
        Some("ON") => Some(true),
        Some("OFF") => Some(false),
        _ => None,
    }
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
        cassql_core::det::ensure_writable()?;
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
            | "sp_helprolemember" | "sp_helpsrvrolemember" | "sp_helplogins" | "sp_configure"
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
            | "sp_dropuser" | "sp_defaultdb" | "sp_addlogin" | "sp_droplogin" | "sp_password"
        ) {
            cassql_core::det::ensure_writable()?;
        }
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
                engine
                    .auth
                    .add_server_role_member_ex(&c, &role, &login, short == "sp_addsrvrolemember")?;
                Ok(ok_status())
            }
            "sp_addrolemember" | "sp_droprolemember" => {
                let role = need(get(0, &["rolename"]), "rolename")?;
                let member = need(get(1, &["membername"]), "membername")?;
                if !engine.auth.can_manage_principals(&c, &db, false) {
                    return Err(sql_err(15151, cannot_find("role", &role, "alter")));
                }
                if short == "sp_addrolemember" {
                    engine.auth.add_role_member_ex(&db, &role, &member)?;
                } else {
                    engine.auth.drop_role_member_ex(&db, &role, &member)?;
                }
                Ok(ok_status())
            }
            "sp_addrole" => {
                let role = need(get(0, &["rolename"]), "rolename")?;
                if !engine.auth.can_manage_principals(&c, &db, false) {
                    return Err(no_perm());
                }
                engine.auth.create_role(&db, &role)?;
                Ok(ok_status())
            }
            "sp_droprole" => {
                let role = need(get(0, &["rolename"]), "rolename")?;
                if !engine.auth.can_manage_principals(&c, &db, false) {
                    return Err(sql_err(15151, cannot_find("role", &role, "drop")));
                }
                engine.auth.drop_role_ex(&db, &role)?;
                Ok(ok_status())
            }
            "sp_adduser" | "sp_grantdbaccess" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                let user = get(1, &["name_in_db"]).unwrap_or_else(|| login.clone());
                if !engine.auth.can_manage_principals(&c, &db, true) {
                    return Err(no_perm());
                }
                engine.auth.create_user_ex(&db, &user, &login, None)?;
                if short == "sp_adduser" {
                    if let Some(g) = get(2, &["grpname"]) {
                        engine.auth.add_role_member_ex(&db, &g, &user)?;
                    }
                }
                Ok(ok_status())
            }
            "sp_revokedbaccess" | "sp_dropuser" => {
                let user = need(get(0, &["name_in_db", "name_in_db "]), "name_in_db")?;
                if !engine.auth.can_manage_principals(&c, &db, true) {
                    return Err(sql_err(15151, cannot_find("user", &user, "drop")));
                }
                engine.auth.drop_user_ex(&db, &user)?;
                Ok(ok_status())
            }
            "sp_addlogin" => {
                if !engine.auth.can_manage_logins(&c) {
                    return Err(no_perm());
                }
                let login = need(get(0, &["loginame"]), "loginame")?;
                let pw = param(params, 1, &["passwd"]).map(s).unwrap_or_default();
                let defdb = get(2, &["defdb"]);
                engine.auth.create_login_ex(&login, &pw, defdb.as_deref(), false, false, false)?;
                Ok(ok_status())
            }
            "sp_droplogin" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                if !engine.auth.can_manage_logins(&c) {
                    return Err(sql_err(15151, cannot_find("login", &login, "drop")));
                }
                ensure_not_logged_in(engine, &login)?;
                engine.auth.drop_login_ex(&login)?;
                Ok(ok_status())
            }
            "sp_defaultdb" => {
                let login = need(get(0, &["loginame"]), "loginame")?;
                let defdb = need(get(1, &["defdb"]), "defdb")?;
                if !engine.auth.can_manage_logins(&c) && !login.eq_ignore_ascii_case(&c.login) {
                    return Err(sql_err(15151, cannot_find("login", &login, "alter")));
                }
                let o = LoginOpts { default_db: Some(defdb), ..Default::default() };
                engine.auth.alter_login(&login, &o, false)?;
                Ok(ok_status())
            }
            "sp_password" => {
                let old = param(params, 0, &["old"]).filter(|v| !v.is_null()).map(s);
                let new = need(param(params, 1, &["new"]).filter(|v| !v.is_null()).map(s), "new")?;
                let login = get(2, &["loginame"]).unwrap_or_else(|| c.login.clone());
                let manage = engine.auth.can_manage_logins(&c);
                if !manage && !login.eq_ignore_ascii_case(&c.login) {
                    return Err(sql_err(15151, cannot_find("login", &login, "alter")));
                }
                let o = LoginOpts { password: Some(new), old_password: old, ..Default::default() };
                engine.auth.alter_login(&login, &o, !manage)?;
                Ok(ok_status())
            }
            "sp_change_users_login" => {
                let action = need(get(0, &["action"]), "Action")?.to_ascii_lowercase();
                let user = get(1, &["usernamepattern"]);
                let login = get(2, &["loginname"]);
                match action.as_str() {
                    "update_one" | "auto_fix" => {
                        if !engine.auth.can_manage_principals(&c, &db, true) {
                            return Err(no_perm());
                        }
                        cassql_core::det::ensure_writable()?;
                        let user = need(user, "UserNamePattern")?;
                        let login = login.unwrap_or_else(|| user.clone());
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
        // WHILE/PRINT/RETURN liam a tabela; ALTER DATABASE e RECONFIGURE rodavam para qualquer login (e deixavam o banco OFFLINE)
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
            "PRINT (SELECT TOP 1 seg FROM dbo.seg)",
        ] {
            assert_eq!(run(&e, &mut a, q).map_err(|x| x.0), Err(229), "{q}");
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
            // OUTPUT: subconsulta, e INSERT na tabela do INTO
            "INSERT dbo.dst2 (s) OUTPUT (SELECT TOP 1 seg FROM dbo.seg) VALUES ('x')",
            "UPDATE dbo.seg3 SET id = id OUTPUT (SELECT TOP 1 seg FROM dbo.seg)",
            "INSERT dbo.dst2 (s) OUTPUT inserted.s INTO dbo.sink (s) VALUES ('w')",
            "MERGE dbo.dst2 AS t USING (SELECT 1 AS x) AS s ON 1 = 0 WHEN NOT MATCHED THEN INSERT (s) VALUES ('m') OUTPUT (SELECT TOP 1 seg FROM dbo.seg);",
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
        let d = dir("lock");
        let e = Engine::open(d.clone()).unwrap();
        let mut sa = sess(&e, "sa", "master");
        run(&e, &mut sa, "CREATE LOGIN tsec_off WITH PASSWORD='Abc12345', CHECK_POLICY=OFF").unwrap();
        for _ in 0..8 {
            assert!(e.auth.authenticate("tsec_off", "x").unwrap_err().to_string().contains("18456"));
        }
        assert!(e.auth.authenticate("tsec_off", "Abc12345").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }
}
