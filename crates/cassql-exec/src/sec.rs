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
    AlterRoleAction, ExecuteAsKind, Expr, FunctionArg, GroupByExpr, InsertSource, MergeClause,
    MergeMatchedAction, ObjectName, PermissionAction, Query, SelectItem, SetExpr, Statement,
    TableFactor, TableWithJoins,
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
    engine.auth.caller(s.session_id, &s.login_name)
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
}

fn expr_refs<'a>(e: &'a Expr, r: &mut Refs<'a>) {
    match e {
        Expr::Identifier(n) => r.cols.push((String::new(), n.to_ascii_lowercase())),
        Expr::CompoundIdentifier(p) if p.len() >= 2 => r
            .cols
            .push((p[p.len() - 2].to_ascii_lowercase(), p[p.len() - 1].to_ascii_lowercase())),
        Expr::Unary { expr, .. } | Expr::Collate { expr, .. } | Expr::IsNull { expr, .. } => expr_refs(expr, r),
        Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => expr_refs(expr, r),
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
        Expr::Function { args, over, .. } => {
            for a in args {
                match a {
                    FunctionArg::Expr(x) => expr_refs(x, r),
                    FunctionArg::Star => {}
                }
            }
            if let Some(w) = over {
                w.partition_by.iter().for_each(|x| expr_refs(x, r));
                w.order_by.iter().for_each(|o| expr_refs(&o.expr, r));
            }
        }
        _ => {}
    }
}

fn flatten_from<'a>(twj: &'a TableWithJoins, out: &mut Vec<(&'a ObjectName, Option<String>)>, on: &mut Vec<&'a Expr>, subs: &mut Vec<&'a Query>) {
    fn factor<'a>(f: &'a TableFactor, out: &mut Vec<(&'a ObjectName, Option<String>)>, on: &mut Vec<&'a Expr>, subs: &mut Vec<&'a Query>) {
        match f {
            TableFactor::Table { name, alias, .. } => out.push((name, alias.as_ref().map(|a| a.name.to_ascii_lowercase()))),
            TableFactor::Derived { subquery, .. } => subs.push(subquery),
            TableFactor::NestedJoin(n) => flatten_from(n, out, on, subs),
            TableFactor::TableFunction { .. } => {}
        }
    }
    factor(&twj.relation, out, on, subs);
    for j in &twj.joins {
        factor(&j.relation, out, on, subs);
        if let Some(e) = &j.on {
            on.push(e);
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
) -> CasResult<()> {
    let base = ctes.len();
    for cte in &q.ctes {
        ctes.push(cte.name.to_ascii_lowercase());
        check_query(engine, session, c, &cte.query, ctes)?;
    }
    check_set_expr(engine, session, c, &q.body, ctes, &q.order_by)?;
    ctes.truncate(base);
    Ok(())
}

fn check_set_expr<'a>(
    engine: &Engine,
    session: &SessionState,
    c: &Caller,
    se: &'a SetExpr,
    ctes: &mut Vec<String>,
    order_by: &'a [cassql_sql_parser::OrderByExpr],
) -> CasResult<()> {
    match se {
        SetExpr::Query(q) => check_query(engine, session, c, q, ctes),
        SetExpr::SetOperation { left, right, .. } => {
            check_set_expr(engine, session, c, left, ctes, order_by)?;
            check_set_expr(engine, session, c, right, ctes, order_by)
        }
        SetExpr::Values(_) => Ok(()),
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
            order_by.iter().for_each(|o| expr_refs(&o.expr, &mut refs));
            let mut tables = Vec::new();
            let mut on = Vec::new();
            for twj in &sel.from {
                flatten_from(twj, &mut tables, &mut on, &mut refs.subs);
            }
            on.iter().for_each(|e| expr_refs(e, &mut refs));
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
            }
            for q in refs.subs {
                check_query(engine, session, c, q, ctes)?;
            }
            Ok(())
        }
    }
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

/// Gancho do executor: chamado antes de cada statement. sysadmin (sem EXECUTE AS USER) passa direto.
pub(crate) fn check_stmt(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    if session.proc_depth > 0 && !engine.auth.is_dynamic(session.session_id) {
        return Ok(()); // cadeia de propriedade: o que roda dentro de procedure/trigger/funcao nao e rechecado
    }
    let c = caller(engine, session);
    if !engine.auth.login_exists(&c.login) {
        return Ok(()); // autenticacao desligada / login interno
    }
    if engine.auth.is_sysadmin_caller(&c) {
        return Ok(());
    }
    let db = session.current_db.as_str();
    match stmt {
        Statement::Query(q) => {
            check_query(engine, session, &c, q, &mut Vec::new())?;
            if let SetExpr::Select(s) = &q.body {
                if let Some(into) = &s.into {
                    if !is_special(into.name()) {
                        let (d, sc) = db_schema_of(session, into);
                        engine.auth.authorize_database(&c, &d, Permission::CreateTable)?;
                        engine.auth.authorize_schema_alter(&c, &d, &sc)?;
                    }
                }
            }
            Ok(())
        }
        Statement::Insert { table, columns, source, .. } => {
            let cols: Vec<String> = columns.iter().map(|x| x.to_ascii_lowercase()).collect();
            check_obj(engine, session, &c, table, Permission::Insert, &cols, None)?;
            if let InsertSource::Query(q) = source {
                check_query(engine, session, &c, q, &mut Vec::new())?;
            }
            Ok(())
        }
        Statement::Update { target, assignments, from, where_clause, .. } => {
            let target = alias_target(target, from);
            let cols: Vec<String> = assignments.iter().map(|a| a.target.name().to_ascii_lowercase()).collect();
            check_obj(engine, session, &c, &target, Permission::Update, &cols, None)?;
            if where_clause.is_some() || !from.is_empty() {
                check_obj(engine, session, &c, &target, Permission::Select, &[String::new()], None)?;
            }
            check_from(engine, session, &c, from)
        }
        Statement::Delete { target, from, where_clause, .. } => {
            let target = alias_target(target, from);
            check_obj(engine, session, &c, &target, Permission::Delete, &[], None)?;
            if where_clause.is_some() || !from.is_empty() {
                check_obj(engine, session, &c, &target, Permission::Select, &[String::new()], None)?;
            }
            check_from(engine, session, &c, from)
        }
        Statement::Merge { target, clauses, .. } => {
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
        Statement::CreateTable { name, .. } => create_check(engine, session, &c, name, Permission::CreateTable),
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
        Statement::AlterTable { name, .. } => check_obj(
            engine, session, &c, name, Permission::Alter, &[],
            Some((4902, obj_not_found("{}"))),
        ),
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
    if !engine.auth.login_exists(&c.login) || engine.auth.is_sysadmin_caller(&c) {
        return 7;
    }
    if engine.auth.has_server_permission(&c, Permission::CreateAnyDatabase) { 2 } else { 0 }
}

/// Comandos so de sysadmin (DBCC CHECKPRIMARYFILE le arquivos do servidor; sp_fulltext_service), como no SQL Server.
/// Chamado pelo proprio handler: DBCC/EXEC rodam no caminho procedural, que nao passa por `check_stmt`.
pub(crate) fn require_sysadmin(engine: &Engine, session: &SessionState, command: &str) -> CasResult<()> {
    let c = caller(engine, session);
    if !engine.auth.login_exists(&c.login) || engine.auth.is_sysadmin_caller(&c) {
        return Ok(());
    }
    Err(sql_err(2571, format!("User '{}' does not have permission to run {}.", c.login, command)))
}

fn check_from(engine: &Engine, session: &SessionState, c: &Caller, from: &[TableWithJoins]) -> CasResult<()> {
    let mut tables = Vec::new();
    let mut on = Vec::new();
    let mut subs: Vec<&Query> = Vec::new();
    for twj in from {
        flatten_from(twj, &mut tables, &mut on, &mut subs);
    }
    for (n, _) in tables {
        check_obj(engine, session, c, n, Permission::Select, &[String::new()], None)?;
    }
    for q in subs {
        check_query(engine, session, c, q, &mut Vec::new())?;
    }
    Ok(())
}

/// `UPDATE x SET .. FROM dbo.t x`: `x` e alias; devolve a tabela real.
fn alias_target(target: &ObjectName, from: &[TableWithJoins]) -> ObjectName {
    if target.parts.len() == 1 {
        let mut tables = Vec::new();
        let mut on = Vec::new();
        let mut subs = Vec::new();
        for twj in from {
            flatten_from(twj, &mut tables, &mut on, &mut subs);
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
    let c = caller(engine, session);
    if !engine.auth.login_exists(&c.login) || engine.auth.is_sysadmin_caller(&c) {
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
pub(crate) fn exec_security(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    out: &mut ExecResult,
) -> CasResult<()> {
    let c = caller(engine, session);
    let db = session.current_db.clone();
    match stmt {
        Statement::CreateLogin { name, password, options } => {
            if !engine.auth.can_manage_logins(&c) {
                return Err(no_perm());
            }
            let pw = password.as_deref().unwrap_or("CasSQL!Temp2025");
            let check_policy = opt(options, "CHECK_POLICY").map(on_off).unwrap_or(false);
            let check_exp = opt(options, "CHECK_EXPIRATION").map(on_off).unwrap_or(false);
            let must = opt(options, "MUST_CHANGE").is_some();
            engine
                .auth
                .create_login_ex(name, pw, opt(options, "DEFAULT_DATABASE"), check_policy, check_exp, must)?;
            out.message = format!("Login '{}' created.", name);
        }
        Statement::AlterLogin { name, password, enable, unlock, options } => {
            let self_login = name.eq_ignore_ascii_case(&c.login);
            let manage = engine.auth.can_manage_logins(&c);
            if !manage && !self_login {
                return Err(sql_err(15151, cannot_find("login", name, "alter")));
            }
            if !manage && (enable.is_some() || *unlock || opt(options, "CHECK_POLICY").is_some()) {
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
            engine.auth.drop_login_ex(name)?;
            out.message = format!("Login '{}' dropped.", name);
        }
        Statement::CreateUser { name, for_login, default_schema, without_login } => {
            if !engine.auth.can_manage_principals(&c, &db, true) {
                return Err(no_perm());
            }
            let login = if *without_login { "" } else { for_login.as_deref().unwrap_or(name.as_str()) };
            engine.auth.create_user_ex(&db, name, login, default_schema.as_deref())?;
            out.message = format!("User '{}' created.", name);
        }
        Statement::AlterUser { name, default_schema, new_name, login } => {
            if !engine.auth.can_manage_principals(&c, &db, true) {
                return Err(sql_err(15151, cannot_find("user", name, "alter")));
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
                if !*if_exists {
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
                if !*if_exists {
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
                // NOTE: EXECUTE AS CALLER/OWNER/SELF so tem sentido no cabecalho de procedure (ignorado aqui).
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
            for l in engine.auth.list_logins() {
                let mut r = vec![
                    text(&l.name),
                    SqlValue::I32(l.principal_id),
                    SqlValue::Bytes(l.sid.clone()),
                    text("S"),
                    text("SQL_LOGIN"),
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
                        SqlValue::I32(if is_role { 0 } else if p.has_login { 1 } else { 0 }),
                        text(if is_role { "NONE" } else if p.has_login { "INSTANCE" } else { "NONE" }),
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

/// NOTE: o `KeyHierarchy` e aberto sob demanda por diretorio de dados (a struct `Engine` pertence ao RT).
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
            // NOTE: certificado = material aleatorio (sem X.509 real); registra metadados e protege a chave privada.
            let mut pubk = vec![0u8; 32];
            let mut privk = vec![0u8; 32];
            rand_fill(&mut pubk);
            rand_fill(&mut privk);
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
            // NOTE: ASYMMETRIC KEY e ALTER CERTIFICATE/SYMMETRIC KEY aceitos sem efeito.
        }
    }
    Ok(())
}

fn rand_fill(buf: &mut [u8]) {
    use std::time::{SystemTime, UNIX_EPOCH};
    static CTR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x9E37_79B9_7F4A_7C15);
    let mut x = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        ^ CTR.fetch_add(0xA076_1D64_78BD_642F, std::sync::atomic::Ordering::Relaxed);
    for b in buf.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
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
        // NOTE: KEY_GUID devolve o proprio nome da chave (existente), que ENCRYPTBYKEY aceita; sem GUID real.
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