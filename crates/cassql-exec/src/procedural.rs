use crate::eval::{
    apply_assign_op, data_type_to_sql_type, eval_bool, eval_expr, parse_sql_type_str,
    preprocess_sql_with_catalog, resolve_object_with_synonym, RowContext,
};
use crate::query::{string_table_to_result_set, widen_inferred_type};
use crate::{
    CatchErrorInfo, CteMap, Engine, ExecResult, PreparedStmt, ResultSet, SessionState, TypedColumn,
};
use cassql_admin::{format_helptext, IndexHelpEntry};
use cassql_catalog::{
    system_type_id_for_name, ConstraintKind, FunctionKind, FunctionMeta, ProcedureMeta,
    ReferentialAction,
};
use cassql_core::{CasError, CasResult, IsolationLevel, TxnId};
use cassql_sql_parser::{
    parse_sql, DeclareItem, ExecStmt, ExecTarget, Expr, IsolationLevelAst, SetOption, Statement,
};
use cassql_txn::{LockMode, LockResource};
use cassql_types::{implicit_convert, Collation, SqlType, SqlValue};
use std::collections::HashMap;

/// Resultados, contagens e mensagens que um lote pode acumular: ficam na memória até ele acabar. Conta itens, e não bytes.
const MAX_BATCH_RESULTS: usize = if cfg!(test) { 2_000 } else { 5_000_000 };

/// Soma ao lote o que `out` ganhou desde `start`, o par (itens em `out`, itens do lote). O que uma chamada já contou não entra de novo.
fn count_results(session: &mut SessionState, out: &ExecResult, start: (usize, usize)) {
    session.results = session.results.max(start.1 + held(out).saturating_sub(start.0));
}

fn held(out: &ExecResult) -> usize {
    out.events.len().max(out.info_messages.len())
}

/// A cada volta de um laço. Quem não acumulou nada desde `start` segue: o CATCH do 701 pode ter laço.
fn check_results(session: &mut SessionState, start: (usize, usize)) -> CasResult<()> {
    if session.results <= MAX_BATCH_RESULTS || session.results == start.1 {
        return Ok(());
    }
    // Como o THROW: encerra o lote, menos dentro de TRY.
    session.batch_abort = true;
    Err(CasError::Sql {
        number: 701,
        message: format!("The batch produced more than {MAX_BATCH_RESULTS} results and messages, which stay in memory until it ends. \
            Use SET NOCOUNT ON, remove PRINT or SELECT from the loop, or split the batch."),
    })
}

const MAX_PROC_DEPTH: usize = 32;

/// Control-flow signal returned by procedural statement execution.
#[derive(Debug, Clone)]
pub enum FlowControl {
    Normal,
    Break,
    Continue,
    Return(Option<SqlValue>),
    ReturnClr(SqlValue, Box<cassql_types::ClrUdtType>),
    Goto(String),
}

/// Executes a sequence of T-SQL statements with support for `GOTO` labels, `BREAK`/`CONTINUE`,
/// `RETURN`, `TRY`/`CATCH`, `IF`/`ELSE`, and `WHILE`.
pub fn exec_statements(
    engine: &Engine,
    session: &mut SessionState,
    stmts: &[Statement],
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<FlowControl> {
    // ADM: carrega 1x o estado READ_ONLY/SINGLE_USER persistido no catálogo.
    if !engine.admin.lock().unwrap().access_synced() {
        {
            let entries = engine
                .catalog
                .lock()
                .unwrap()
                .list_databases()
                .into_iter()
                .map(|d| {
                    (
                        d.name.clone(),
                        cassql_admin::DbAccess {
                            read_only: d.is_read_only,
                            user_access: d.user_access.clone(),
                            collation: None,
                        },
                    )
                })
                .collect();
            engine.admin.lock().unwrap().load_db_access(entries);
        }
    }
    // Index all labels in this statement block for GOTO support
    let mut labels: HashMap<String, usize> = HashMap::new();
    for (idx, st) in stmts.iter().enumerate() {
        if let Statement::Label(lbl) = st {
            labels.insert(lbl.to_ascii_lowercase(), idx);
        }
    }

    let mut pc = 0usize;
    let start = (held(out), session.results);
    while pc < stmts.len() {
        let stmt = &stmts[pc];
        let flow = match exec_single_statement(engine, session, stmt, raw_sql, out) {
            Ok(f) => f,
            Err(e) => {
                // O 2801 é interno: o comando que não pôde recomeçar devolve 1222, com a mensagem de que a tabela mudou.
                let e = match e {
                    CasError::Sql { number: crate::STALE_TABLE, message } => CasError::Sql { number: 1222, message },
                    e => e,
                };
                // RT: erro de statement nao aborta o lote (regras do SQL Server); o restante roda.
                crate::absorb_partial(session, out);
                // Contrato: erro na ULTIMA instrucao do bloco propaga como Err (API antiga de Engine::execute para
                // instrucao unica); so ha continuacao quando existe instrucao seguinte para executar.
                if pc + 1 < stmts.len() && crate::statement_error_continues(session, &e) {
                    let dml = matches!(
                        stmt,
                        Statement::Insert { .. }
                            | Statement::Update { .. }
                            | Statement::Delete { .. }
                            | Statement::Merge { .. }
                    );
                    crate::record_stmt_error(session, out, &e, dml);
                    count_results(session, out, start);
                    pc += 1;
                    continue;
                }
                return Err(e);
            }
        };
        count_results(session, out, start);
        match flow {
            FlowControl::Normal => pc += 1,
            FlowControl::Break | FlowControl::Continue | FlowControl::Return(_) | FlowControl::ReturnClr(..) => {
                return Ok(flow);
            }
            FlowControl::Goto(target) => {
                if let Some(&target_pc) = labels.get(&target.to_ascii_lowercase()) {
                    if target_pc < pc {
                        check_results(session, start)?;
                    }
                    pc = target_pc + 1;
                } else {
                    return Ok(FlowControl::Goto(target));
                }
            }
        }
    }
    Ok(FlowControl::Normal)
}

pub fn exec_single_statement(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<FlowControl> {
    if matches!(stmt, Statement::Label(_)) || session.function_depth != 0 && session.utf8_databases.is_some() {
        return exec_statement_with_collation(engine, session, stmt, raw_sql, out);
    }
    let utf8_databases = engine.catalog.lock().unwrap().utf8_databases().into();
    let previous = session.utf8_databases.replace(utf8_databases);
    let result = exec_statement_with_collation(engine, session, stmt, raw_sql, out);
    session.utf8_databases = previous;
    result
}

fn exec_statement_with_collation(
    engine: &Engine,
    session: &mut SessionState,
    stmt: &Statement,
    raw_sql: Option<&str>,
    out: &mut ExecResult,
) -> CasResult<FlowControl> {
    crate::ensure_not_killed(engine, session)?;
    session.effects += 1;
    session.permissions_seen = engine.auth.permission_versions();
    session.permission_databases = Default::default();
    let empty_row = RowContext::empty();
    let empty_ctes = CteMap::new();

    crate::ensure_not_canceled(session)?;
    if matches!(stmt, Statement::AvailabilityGroup { .. }) {
        return Err(CasError::Sql { number: 40510, message: "Comandos de grupo de disponibilidade exigem um cluster Raft e um lote só com o comando.".into() });
    }
    if let Some(done) = crate::change_set::define(engine, session, stmt, raw_sql)? {
        merge_exec_result(out, done);
        return Ok(FlowControl::Normal);
    }
    match stmt {
        Statement::Label(l) => {
            // RT: marcador de linha emitido por `parse_batches_lined`/`parse_sql_lined`.
            if let Some(n) = l.strip_prefix(cassql_sql_parser::LINE_MARKER_PREFIX) {
                if let Ok(n) = n.parse::<i32>() {
                    session.cur_line = n;
                }
            }
            Ok(FlowControl::Normal)
        }
        Statement::Goto(lbl) => Ok(FlowControl::Goto(lbl.clone())),
        Statement::Break => Ok(FlowControl::Break),
        Statement::Continue => Ok(FlowControl::Continue),
        Statement::Return(expr_opt) => {
            let val = match expr_opt {
                Some(e) => {
                    crate::sec::check_expr_subqueries(engine, session, e)?;
                    let value = eval_expr(engine, session, e, &empty_row, &empty_ctes, None)?;
                    if session.function_depth > 0 {
                        if let Some(ty) = crate::eval::udt_expr_type(engine, session, &empty_row, e)? {
                            return Ok(FlowControl::ReturnClr(value, Box::new(ty)));
                        }
                    }
                    Some(value)
                }
                None => None,
            };
            if let Some(ref v) = val {
                if let Ok(code) = v.to_i64() {
                    out.return_status = Some(code as i32);
                }
            } else {
                out.return_status = Some(0);
            }
            Ok(FlowControl::Return(val))
        }
        Statement::Block(inner) => exec_statements(engine, session, inner, raw_sql, out),
        Statement::Declare { items } => {
            for item in items {
                match item {
                    DeclareItem::Var {
                        name,
                        data_type,
                        default,
                    } => {
                        // CAT2: `DECLARE @t dbo.tipo_tabela` (TVP) / `DECLARE @v tipo_alias`
                        let mut data_type = data_type;
                        let alias_dt;
                        if let cassql_sql_parser::DataType::Custom(o) = data_type {
                            let builtin_sysname = cassql_core::det::is_local_query() && o.parts.len() == 1 && o.name().eq_ignore_ascii_case("sysname");
                            let found = {
                                let cat = engine.catalog.lock().unwrap();
                                if builtin_sysname { None } else { cat.find_user_type(&session.current_db, o.schema(), o.name()).cloned() }
                            };
                            if let Some(ut) = found {
                                if let Some(ty) = ut.clr_type() {
                                    let raw = if let Some(expr) = default {
                                        crate::sec::check_expr_subqueries(engine, session, expr)?;
                                        if let Some(source) = crate::eval::udt_expr_type(engine, session, &empty_row, expr)? {
                                            crate::eval::check_clr_assignment(&source, &ty.name, Some(&ty), false)?;
                                        }
                                        eval_expr(engine, session, expr, &empty_row, &empty_ctes, None)?
                                    } else { SqlValue::Null };
                                    let val = crate::clr::coerce_udt(engine, session, &ty, raw)?;
                                    session.variables.insert(name.to_ascii_lowercase(), val);
                                    note_clr_type(&mut session.variables, name, &ty)?;
                                    continue;
                                }
                                if ut.is_table_type {
                                    check_function_table_declaration(session, name)?;
                                    crate::sec::check_table_type(engine, session, &ut)?;
                                    let meta = table_type_meta(name, &ut);
                                    for ty in meta.columns.iter().filter_map(|col| col.clr_type.as_ref()) { crate::clr::authorize_type(engine, session, ty)?; }
                                    session.temp_tables.insert(name.to_ascii_lowercase(), (meta, Vec::new()));
                                    continue;
                                }
                                alias_dt = cassql_sql_parser::DataType::Custom(
                                    cassql_sql_parser::ObjectName::from_parts(vec![ut.base_type.clone()]),
                                );
                                data_type = &alias_dt;
                            }
                        }
                        let target_ty = match data_type {
                            cassql_sql_parser::DataType::Custom(o) => parse_sql_type_str(o.name()),
                            other => data_type_to_sql_type(other),
                        };
                        let val = match default {
                            Some(e) => {
                                crate::sec::check_expr_subqueries(engine, session, e)?;
                                let raw =
                                    eval_expr(engine, session, e, &empty_row, &empty_ctes, None)?;
                                if let Some(source) = crate::eval::udt_expr_type(engine, session, &empty_row, e)? {
                                    crate::eval::check_clr_assignment(&source, &crate::eval::data_type_to_string(data_type), None, false)?;
                                }
                                if raw.is_null() {
                                    SqlValue::Null
                                } else if let cassql_sql_parser::DataType::Custom(o) = data_type {
                                    // P3: DECLARE @v json / vector(n) = '...'
                                    implicit_convert(&crate::eval::check_native_type(o.name(), raw)?, &target_ty)?
                                } else {
                                    implicit_convert(&raw, &target_ty)?
                                }
                            }
                            None => SqlValue::Null,
                        };
                        session.variables.insert(name.to_ascii_lowercase(), val);
                        note_var_type(&mut session.variables, name, &target_ty);
                        if matches!(data_type, cassql_sql_parser::DataType::Text | cassql_sql_parser::DataType::NText | cassql_sql_parser::DataType::Image) {
                            session.variables.insert(format!("decl:{}", name.to_ascii_lowercase()), SqlValue::String(crate::eval::data_type_to_string(data_type)));
                        }
                    }
                    DeclareItem::TableVar {
                        name,
                        columns,
                        constraints,
                    } => {
                        check_function_table_declaration(session, name)?;
                        // DEFAULT, CHECK e coluna computada com função de usuário: EXECUTE de quem declara (NEO4A r18)
                        crate::sec::check_table_def(engine, session, columns, constraints)?;
                        let mut meta =
                            crate::build_temp_table_meta(name, columns, constraints, "tempdb");
                        crate::apply_alias_types(&engine.catalog.lock().unwrap(), &session.current_db, columns, &mut meta.columns)?;
                        if cassql_catalog::has_clr_types() {
                            let db = session.current_db.clone();
                            crate::check_clr_defaults(engine, session, &db, &meta.columns)?;
                        }
                        for ty in meta.columns.iter().filter_map(|col| col.clr_type.as_ref()) { crate::clr::authorize_type(engine, session, ty)?; }
                        crate::validate_udt_keys(name, &meta.columns, &meta.constraints)?;
                        session
                            .temp_tables
                            .insert(name.to_ascii_lowercase(), (meta, Vec::new()));
                    }
                }
            }
            Ok(FlowControl::Normal)
        }
        Statement::SetVariable { name, op, value } => {
            crate::sec::check_expr_subqueries(engine, session, value)?;
            if let Some(source) = crate::eval::udt_expr_type(engine, session, &empty_row, value)? {
                check_clr_variable_assignment(session, name, &source)?;
            }
            let rhs = eval_expr(engine, session, value, &empty_row, &empty_ctes, None)?;
            let key = name.to_ascii_lowercase();
            check_binary_var_assignment(session, &key, || crate::eval::unicode_expr(engine, session, &empty_row, &empty_ctes, value))?;
            let cur = session
                .variables
                .get(&key)
                .cloned()
                .unwrap_or(SqlValue::Null);
            let next = apply_assign_op(&cur, *op, &rhs, || (operand_var_type(&session.variables, &key),
                crate::eval::operand_type(engine, session, &empty_row, &empty_ctes, value)))?;
            let next = coerce_var_assignment(engine, session, &key, next)?;
            session.variables.insert(key, next);
            Ok(FlowControl::Normal)
        }
        Statement::SetOption(opt) => {
            exec_set_option(engine, session, opt)?;
            Ok(FlowControl::Normal)
        }
        Statement::If {
            condition,
            then_branch,
            else_branch,
        } => {
            crate::sec::check_expr_subqueries(engine, session, condition)?;
            let cond = eval_bool(engine, session, condition, &empty_row, &empty_ctes, None)?;
            if cond {
                exec_single_statement(engine, session, then_branch, raw_sql, out)
            } else if let Some(eb) = else_branch {
                exec_single_statement(engine, session, eb, raw_sql, out)
            } else {
                Ok(FlowControl::Normal)
            }
        }
        Statement::While { condition, body } => {
            crate::sec::check_expr_subqueries(engine, session, condition)?;
            let start = (held(out), session.results);
            while eval_bool(engine, session, condition, &empty_row, &empty_ctes, None)? {
                let flow = exec_single_statement(engine, session, body, raw_sql, out)?;
                count_results(session, out, start);
                match flow {
                    FlowControl::Normal | FlowControl::Continue => check_results(session, start)?,
                    FlowControl::Break => break,
                    other @ (FlowControl::Return(_) | FlowControl::ReturnClr(..) | FlowControl::Goto(_)) => return Ok(other),
                }
            }
            Ok(FlowControl::Normal)
        }
        Statement::TryCatch {
            try_body,
            catch_body,
        } => {
            session.try_depth += 1;
            let res = exec_statements(engine, session, try_body, raw_sql, out);
            session.try_depth -= 1;
            match res {
                Ok(flow) => Ok(flow),
                // Cancelamento do cliente: o CATCH não roda.
                Err(err @ CasError::Sql { number: 3617, .. }) => Err(err),
                Err(err) if crate::change_set::ends_batch(&err) => Err(err),
                Err(err) => {
                    if !cassql_core::det::is_active() && (crate::aborts_batch(&err) || session.xact_abort) {
                        if let Some(tid) = session.current_txn {
                            engine.txn.lock().unwrap().mark_uncommittable(tid)?;
                        }
                    }
                    crate::absorb_partial(session, out);
                    let ee = crate::exec_error_from(session, &err);
                    let info = CatchErrorInfo {
                        number: ee.number,
                        message: ee.message.clone(),
                        severity: ee.severity,
                        state: ee.state,
                        procedure: if ee.procedure.is_empty() { None } else { Some(ee.procedure.clone()) },
                        line: ee.line,
                    };
                    session.batch_abort = false;
                    session.last_error = info.number;
                    let prev_catch = session.catch_error.replace(info);
                    let catch_res = exec_statements(engine, session, catch_body, raw_sql, out);
                    session.catch_error = prev_catch;
                    catch_res
                }
            }
        }
        Statement::Throw {
            error_number,
            message,
            state,
        } => {
            if error_number.is_none() && message.is_none() {
                // Re-throw current CATCH error
                if let Some(ce) = session.catch_error.clone() {
                    session.raised = Some(ce.clone());
                    session.batch_abort = true;
                    return Err(CasError::Sql {
                        number: ce.number,
                        message: ce.message.clone(),
                    });
                }
                return Err(CasError::Sql {
                    number: 10704,
                    message: "THROW without parameters can only be used inside a CATCH block."
                        .into(),
                });
            }
            // THROW, RAISERROR, WAITFOR e KILL avaliam expressões fora de um SELECT: sem conferir, um usuário sem SELECT lia a
            // tabela pela mensagem do erro (`THROW 50000, (SELECT TOP 1 seg FROM dbo.seg), 1`) (NEO2A r16)
            for e in [error_number, message, state].into_iter().flatten() {
                crate::sec::check_expr_subqueries(engine, session, e)?;
            }
            let num = match error_number {
                Some(e) => eval_expr(engine, session, e, &empty_row, &empty_ctes, None)?.to_i64()?
                    as i32,
                None => 50000,
            };
            let msg = match message {
                Some(e) => {
                    eval_expr(engine, session, e, &empty_row, &empty_ctes, None)?.to_string_repr()
                }
                None => String::new(),
            };
            let st = match state {
                Some(e) => eval_expr(engine, session, e, &empty_row, &empty_ctes, None)?
                    .to_i64()
                    .unwrap_or(1),
                None => 1,
            };
            session.raised = Some(CatchErrorInfo {
                number: num,
                message: msg.clone(),
                severity: 16,
                state: st.clamp(0, 255) as u8,
                procedure: None,
                line: 1,
            });
            session.batch_abort = true;
            Err(CasError::Sql {
                number: num,
                message: msg,
            })
        }
        Statement::Raiserror {
            message,
            severity,
            state,
            args,
            ..
        } => {
            for e in [message, severity, state].into_iter().chain(args) {
                crate::sec::check_expr_subqueries(engine, session, e)?;
            }
            let msg_val = eval_expr(engine, session, message, &empty_row, &empty_ctes, None)?;
            let mut raw_msg = msg_val.to_string_repr();
            let mut msg_no: i32 = 50000;
            // RT2: RAISERROR(<numero>, ...) usa a mensagem do catalogo (sp_addmessage); sem ela, 18054.
            if matches!(msg_val, SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_)) {
                let n = msg_val.to_i64().unwrap_or(0) as i32;
                if n >= 50000 {
                    match user_messages().lock().unwrap().get(&n) {
                        Some((_, t)) => {
                            raw_msg = t.clone();
                            msg_no = n;
                        }
                        None => {
                            return Err(CasError::Sql {
                                number: 18054,
                                message: format!(
                                    "Error {}, severity 16, state 1 was raised, but no message with that error number was found in sys.messages. If error is larger than 50000, make sure the user-defined message is added using sp_addmessage.",
                                    n
                                ),
                            });
                        }
                    }
                }
            }
            let sev =
                eval_expr(engine, session, severity, &empty_row, &empty_ctes, None)?.to_i64()?;
            let mut fmt_args = Vec::with_capacity(args.len());
            for a in args {
                fmt_args.push(eval_expr(engine, session, a, &empty_row, &empty_ctes, None)?);
            }
            let formatted = format_raiserror(&raw_msg, &fmt_args);
            let st = eval_expr(engine, session, state, &empty_row, &empty_ctes, None)?
                .to_i64()
                .unwrap_or(1);
            if sev <= 10 {
                out.push_info(formatted);
                Ok(FlowControl::Normal)
            } else {
                session.raised = Some(CatchErrorInfo {
                    number: msg_no,
                    message: formatted.clone(),
                    severity: sev.clamp(0, 25) as u8,
                    state: st.clamp(1, 255) as u8,
                    procedure: None,
                    line: 1,
                });
                Err(CasError::Sql {
                    number: msg_no,
                    message: formatted,
                })
            }
        }
        Statement::Print(expr) => {
            crate::sec::no_subqueries([expr])?;
            crate::sec::check_expr_subqueries(engine, session, expr)?;
            let v = eval_expr(engine, session, expr, &empty_row, &empty_ctes, None)?;
            if !v.is_null() {
                out.push_info(v.to_string_repr());
            }
            Ok(FlowControl::Normal)
        }
        Statement::Dbcc {
            command,
            args,
            options,
        } => {
            // os argumentos são avaliados fora de um SELECT: `DBCC CHECKIDENT((SELECT seg ..))` devolvia o valor na mensagem do erro
            // 2501 (NEO3A r17)
            for a in args {
                crate::sec::check_expr_subqueries(engine, session, a)?;
            }
            exec_dbcc(engine, session, command, args, options, out)?;
            Ok(FlowControl::Normal)
        }
        Statement::Exec(exec_stmt) => {
            exec_exec_stmt(engine, session, exec_stmt, out)?;
            Ok(FlowControl::Normal)
        }
        Statement::Reconfigure { with_override } => {
            // mesmo caso do ALTER DATABASE: o 5812 de `sec.rs` nunca saía por este caminho
            crate::sec::check_stmt(engine, session, stmt)?;
            crate::ensure_session_can_write(engine, session)?;
            let mut admin = engine.admin.lock().unwrap();
            admin.reconfigure(*with_override)?;
            if admin.get_option("clr enabled").is_some_and(|option| option.run_value == 0) {
                crate::clr::clear(engine);
            }
            out.message = "Configuration option changed. Run the RECONFIGURE statement to install.".into();
            Ok(FlowControl::Normal)
        }
        Statement::Kill { spid } => {
            // ALTER ANY CONNECTION (6102); antes qualquer login derrubava a sessão de outro, inclusive a do sa (NEO2A r16)
            crate::sec::check_stmt(engine, session, stmt)?;
            let v = eval_expr(engine, session, spid, &empty_row, &empty_ctes, None)?;
            exec_kill(engine, session, v.to_i64()?, out)?;
            Ok(FlowControl::Normal)
        }
        Statement::WaitFor { kind, value } => {
            crate::sec::check_expr_subqueries(engine, session, value)?;
            let v = eval_expr(engine, session, value, &empty_row, &empty_ctes, None)?;
            exec_waitfor(engine, session, *kind, &v.to_string_repr())?;
            Ok(FlowControl::Normal)
        }
        Statement::DeclareCursor { name, query, .. } => {
            // "INTO aren't allowed within select_statement of a cursor declaration" (Learn: DECLARE CURSOR). Sem esta recusa o
            // `OPEN` criava a tabela (e, com `INTO` numa união, sem conferir CREATE TABLE) e o cursor ficava vazio.
            if crate::query::leftmost_select_into(&query.body).is_some() {
                return Err(CasError::Sql { number: 156, message: "Incorrect syntax near the keyword 'INTO'.".into() });
            }
            sweep_dead_cursors(engine);
            // CAT2: `SET @c = CURSOR FOR ...`: o cursor ganha nome interno único e a variável @c guarda esse nome
            // (assim OPEN/FETCH/CLOSE/DEALLOCATE @c e parâmetro CURSOR VARYING OUTPUT resolvem pela variável).
            let key = if name.starts_with('@') {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                let internal = format!("~cur{}_{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst), name.trim_start_matches('@').to_ascii_lowercase());
                session.variables.insert(name.to_ascii_lowercase(), SqlValue::String(internal.clone()));
                (session.session_id, internal)
            } else {
                (session.session_id, name.trim_start_matches('@').to_ascii_lowercase())
            };
            let mut map = cursors().lock().unwrap();
            if map.contains_key(&key) {
                return Err(CasError::Sql {
                    number: 16915,
                    message: format!("A cursor with the name '{}' already exists.", name),
                });
            }
            map.insert(key, CursorState { query: (**query).clone(), result: None, pos: -1 });
            Ok(FlowControl::Normal)
        }
        Statement::OpenCursor { name } => {
            exec_open_cursor(engine, session, name)?;
            Ok(FlowControl::Normal)
        }
        Statement::FetchCursor { direction, name, into } => {
            exec_fetch_cursor(engine, session, direction, name, into, out)?;
            Ok(FlowControl::Normal)
        }
        Statement::CloseCursor { name } => {
            let key = (session.session_id, resolve_cursor_key(session, name)); // CAT2
            let mut map = cursors().lock().unwrap();
            let c = map.get_mut(&key).ok_or_else(|| cursor_missing(name))?;
            if c.result.is_none() {
                return Err(CasError::Sql {
                    number: 16917,
                    message: "Cursor is not open.".to_string(),
                });
            }
            c.result = None;
            c.pos = -1;
            Ok(FlowControl::Normal)
        }
        Statement::DeallocateCursor { name } => {
            let key = (session.session_id, resolve_cursor_key(session, name)); // CAT2
            if cursors().lock().unwrap().remove(&key).is_none() {
                return Err(cursor_missing(name));
            }
            Ok(FlowControl::Normal)
        }
        Statement::AlterDatabase { name, action, query_store } => {
            // o caminho procedural não passava por `check_stmt`: qualquer login alterava (e deixava OFFLINE) banco alheio,
            // e o 5011 de `sec.rs` nunca saía (R15-C2)
            crate::sec::check_stmt(engine, session, stmt)?;
            if !cassql_core::det::is_active() && session.current_txn.is_some() {
                return Err(CasError::Sql {
                    number: 226,
                    message: "ALTER DATABASE statement not allowed within multi-statement transaction.".into(),
                });
            }
            match query_store {
                Some(change) => crate::query_store::alter(engine, session, name, action, change, out)?,
                None => exec_alter_database_w3(engine, session, name, action, out)?,
            }
            Ok(FlowControl::Normal)
        }
        Statement::DropDatabase { names, .. } => {
            // Sessões e SPIDs são locais. O aplicador confere as transações replicadas.
            for n in names.iter().filter(|_| !cassql_core::det::is_raft_sql_v3()) {
                wait_killed_sessions(engine, n);
                if db_in_use_by_others(engine, session, n) {
                    return Err(CasError::Sql {
                        number: 3702,
                        message: format!(
                            "Cannot drop database \"{}\" because it is currently in use.",
                            n
                        ),
                    });
                }
            }
            crate::exec_non_procedural_statement(engine, session, stmt, raw_sql, out)?;
            Ok(FlowControl::Normal)
        }
        Statement::Restore { database: Some(n), .. } if db_in_use_by_others(engine, session, n) => {
            Err(CasError::Sql {
                number: 3101,
                message: format!(
                    "Exclusive access could not be obtained because the database '{}' is in use.",
                    n
                ),
            })
        }
        other => {
            crate::exec_non_procedural_statement(engine, session, other, raw_sql, out)?;
            Ok(FlowControl::Normal)
        }
    }
}

// ponytail: cursores vivem num mapa global por (spid, nome) porque SessionState pertence a outro pacote;
// não são limpos quando a sessão TDS fecha (vazamento pequeno). Sempre materializados (STATIC) — sem KEYSET/DYNAMIC.
struct CursorState {
    query: cassql_sql_parser::Query,
    result: Option<ResultSet>,
    pos: i64,
}

fn cursors() -> &'static std::sync::Mutex<HashMap<(u16, String), CursorState>> {
    static C: std::sync::OnceLock<std::sync::Mutex<HashMap<(u16, String), CursorState>>> =
        std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// ADM: valor de CURSOR_STATUS para o cursor `name` da sessão (-3 inexistente, -1 fechado, 0 vazio, 1 com linhas).
pub(crate) fn cursor_status(session_id: u16, name: &str) -> i32 {
    let key = (session_id, name.trim_start_matches('@').to_ascii_lowercase());
    match cursors().lock().unwrap().get(&key) {
        None => -3,
        Some(c) => match &c.result {
            None => -1,
            Some(rs) if rs.rows.is_empty() => 0,
            Some(_) => 1,
        },
    }
}

/// Fim da sessão: apaga todos os cursores dela (o spid pode ser entregue de novo a outra conexão).
pub(crate) fn drop_session_cursors(spid: u16) {
    cursors().lock().unwrap_or_else(|e| e.into_inner()).retain(|(sid, _), _| *sid != spid);
}

/// ADM: descarta cursores de sessões que já fecharam (só quando o registro de diagnóstico tem sessões).
fn sweep_dead_cursors(engine: &Engine) {
    let live: Vec<u16> = engine.diag.list_sessions().iter().map(|s| s.session_id as u16).collect();
    if live.is_empty() {
        return;
    }
    cursors().lock().unwrap().retain(|(sid, _), _| live.contains(sid));
}

fn cursor_missing(name: &str) -> CasError {
    CasError::Sql {
        number: 16916,
        message: format!("A cursor with the name '{}' does not exist.", name),
    }
}

/// CAT2: nome interno do cursor: `@var` resolve pelo valor da variável (cursor criado por `SET @c = CURSOR FOR`
/// ou recebido por parâmetro CURSOR OUTPUT); senão o próprio nome.
pub(crate) fn resolve_cursor_key(session: &SessionState, name: &str) -> String {
    if name.starts_with('@') {
        if let Some(SqlValue::String(s)) = session.variables.get(&name.to_ascii_lowercase()) {
            if s.starts_with("~cur") {
                return s.clone();
            }
        }
    }
    name.trim_start_matches('@').to_ascii_lowercase()
}

/// CAT2: linha corrente do cursor para `WHERE CURRENT OF` (colunas do resultado + valores). 16929 cursor fechado/inexistente,
/// 16930 cursor sem linha corrente (antes da primeira / depois da última).
pub(crate) fn cursor_current_row(session: &SessionState, name: &str) -> CasResult<(Vec<String>, Vec<SqlValue>)> {
    let key = (session.session_id, resolve_cursor_key(session, name));
    let map = cursors().lock().unwrap();
    let c = map.get(&key).ok_or_else(|| cursor_missing(name))?;
    let Some(rs) = c.result.as_ref() else {
        return Err(CasError::Sql { number: 16929, message: format!("The cursor '{}' is not open.", name) });
    };
    if c.pos < 0 || c.pos >= rs.rows.len() as i64 {
        return Err(CasError::Sql {
            number: 16930,
            message: format!("The cursor '{}' is not positioned on a row.", name),
        });
    }
    Ok((rs.columns.iter().map(|c| c.name.clone()).collect(), rs.rows[c.pos as usize].clone()))
}

fn exec_open_cursor(engine: &Engine, session: &mut SessionState, name: &str) -> CasResult<()> {
    let key = (session.session_id, resolve_cursor_key(session, name)); // CAT2
    let query = {
        let map = cursors().lock().unwrap();
        let c = map.get(&key).ok_or_else(|| cursor_missing(name))?;
        if c.result.is_some() {
            return Err(CasError::Sql { number: 16905, message: "The cursor is already open.".into() });
        }
        c.query.clone()
    };
    crate::sec::check_select_query(engine, session, &query)?;
    let rs = match crate::query::execute_query_top(engine, session, &query, &CteMap::new())? {
        crate::query::QueryExecOutcome::ResultSet(rs) => rs,
        _ => ResultSet::default(),
    };
    session.variables.insert("@@cursor_rows".into(), SqlValue::I32(rs.rows.len() as i32));
    let mut map = cursors().lock().unwrap();
    if let Some(c) = map.get_mut(&key) {
        c.result = Some(rs);
        c.pos = -1;
    }
    Ok(())
}

fn exec_fetch_cursor(
    engine: &Engine,
    session: &mut SessionState,
    direction: &cassql_sql_parser::CursorFetchDirection,
    name: &str,
    into: &[String],
    out: &mut ExecResult,
) -> CasResult<()> {
    use cassql_sql_parser::CursorFetchDirection as D;
    let empty_row = RowContext::empty();
    let empty_ctes = CteMap::new();
    let arg = match direction {
        D::Absolute(e) | D::Relative(e) => {
            // `FETCH ABSOLUTE (SELECT ..)` posicionava o cursor por um valor lido sem SELECT (NEO3A r17)
            crate::sec::check_expr_subqueries(engine, session, e)?;
            Some(eval_expr(engine, session, e, &empty_row, &empty_ctes, None)?.to_i64()?)
        }
        _ => None,
    };
    let key = (session.session_id, resolve_cursor_key(session, name)); // CAT2
    let (status, row, cols) = {
        let mut map = cursors().lock().unwrap();
        let c = map.get_mut(&key).ok_or_else(|| cursor_missing(name))?;
        let Some(rs) = c.result.as_ref() else {
            return Err(CasError::Sql { number: 16917, message: "Cursor is not open.".into() });
        };
        let n = rs.rows.len() as i64;
        let target = match direction {
            D::Next => c.pos + 1,
            D::Prior => c.pos - 1,
            D::First => 0,
            D::Last => n - 1,
            D::Absolute(_) => match arg.unwrap_or(0) {
                a if a > 0 => a - 1,
                a if a < 0 => n + a,
                _ => -1,
            },
            D::Relative(_) => c.pos + arg.unwrap_or(0),
        };
        if target < 0 || target >= n {
            c.pos = if target < 0 { -1 } else { n };
            (-1, None, rs.columns.clone())
        } else {
            c.pos = target;
            (0, Some(rs.rows[target as usize].clone()), rs.columns.clone())
        }
    };
    session.variables.insert("@@fetch_status".into(), SqlValue::I32(status));
    if let Some(row) = row {
        if into.is_empty() {
            out.push_result_set(ResultSet { columns: cols, rows: vec![row] });
        } else {
            let mut error = None;
            if cassql_catalog::has_clr_types() {
                for (var, col) in into.iter().zip(&cols) {
                    if let SqlType::ClrUdt(source) = &col.sql_type {
                        if let Err(err) = check_clr_variable_assignment(session, var, source) {
                            if !matches!(err, CasError::Sql { number: 206 | 257, .. }) { return Err(err); }
                            let key = var.to_ascii_lowercase();
                            let target = match session.variables.get(&format!("decl:{key}")) {
                                Some(SqlValue::String(name)) => name.split('(').next().unwrap_or(name).to_owned(),
                                _ => clr_var_type(&session.variables, &key).map_or_else(|| "sql_variant".into(), |ty| ty.name),
                            };
                            session.variables.insert(key, SqlValue::Null);
                            error.get_or_insert_with(|| CasError::Sql { number: 16922, message: format!(
                                "Cursor Fetch: Implicit conversion from data type {} to {target} is not allowed.", source.name) });
                        }
                    }
                }
            }
            if let Some(error) = error { return Err(error); }
            for (var, val) in into.iter().zip(row) {
                let key = var.to_ascii_lowercase();
                let val = coerce_unicode_assignment(&session.variables, &key, val)?;
                session.variables.insert(key, val);
            }
        }
    }
    Ok(())
}

/// Sessão interna do motor: não tem conexão que possa encerrá-la.
const INTERNAL_SPID: i32 = 51;

fn kill_database_sessions(engine: &Engine, session: &SessionState, db: &str) {
    for other in engine.diag.list_sessions() {
        if ![session.session_id as i32, INTERNAL_SPID].contains(&other.session_id) && other.database_name.eq_ignore_ascii_case(db) {
            engine.diag.kill_session(other.session_id);
        }
    }
}

fn db_in_use_by_others(engine: &Engine, session: &SessionState, db: &str) -> bool {
    engine.diag.killed_in_database(db) || engine.diag.list_sessions().iter().any(|s| {
        s.session_id != session.session_id as i32 && s.database_name.eq_ignore_ascii_case(db)
    })
}

/// Após `ROLLBACK IMMEDIATE`, aguarda as conexões encerradas desfazerem as transações. O encerramento interrompe a espera por
/// trava; o limite cobre o que o lote ainda faz até notá-lo, mais o rollback dele.
fn wait_killed_sessions(engine: &Engine, db: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while engine.diag.killed_in_database(db) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

pub(super) fn validate_database_collation(name: &str) -> CasResult<()> {
    if cassql_types::Collation::from_name(name).is_some() || [
        "Latin1_General_100_CI_AI_SC_UTF8", "Latin1_General_100_CS_AS_SC_UTF8",
        "Latin1_General_100_BIN2_UTF8", "Portuguese_100_CI_AS_SC_UTF8",
    ].iter().any(|supported| name.eq_ignore_ascii_case(supported)) {
        return Ok(());
    }
    Err(CasError::Sql { number: 448, message: format!("Invalid collation '{name}'.") })
}

pub(crate) fn exec_alter_database_w3(
    engine: &Engine,
    session: &mut SessionState,
    name: &str,
    action: &str,
    out: &mut ExecResult,
) -> CasResult<()> {
    crate::ensure_session_can_write(engine, session)?;
    use cassql_catalog::{DatabaseState, RecoveryModel};
    let canon = {
        let cat = engine.catalog.lock().unwrap();
        cat.get_database(name).map(|d| d.name.clone())
    }
    .ok_or_else(|| CasError::Sql {
        number: 911,
        message: format!(
            "Database '{}' does not exist. Make sure that the name is entered correctly.",
            name
        ),
    })?;
    // Mudar o estado abriria o banco sem os dados do backup que ele espera.
    if crate::ms_pending(engine, &canon)?.is_some() {
        return Err(CasError::Sql { number: 5052, message: "ALTER DATABASE is not permitted while a database is in the Restoring state.".into() });
    }
    // SEC: o motor ainda não cifra páginas; aceitar `ON` faria o usuário acreditar que os dados estão protegidos.
    // `OFF` continua aceito e limpa a marca gravada por versões anteriores.
    if let Some(on) = crate::sec::tde_action(action) {
        if on {
            return Err(CasError::Sql {
                number: 33106,
                message: "Cannot change database encryption state because no database encryption key is set. \
                          casSQL does not support transparent data encryption (TDE) in this version; no data was encrypted.".into(),
            });
        }
        engine.auth.set_database_encryption(&canon, false)?;
        out.message = format!("Database '{}' altered.", canon);
        return Ok(());
    }
    let upper = action.to_ascii_uppercase();
    let toks: Vec<&str> = upper.split_whitespace().collect();
    if crate::broker::database_option(engine, session, &canon, &toks)? {
        out.message = format!("Database '{}' altered.", canon);
        return Ok(());
    }
    let has = |w: &str| toks.contains(&w);
    if toks.first() == Some(&"SET") && has("LEDGER") {
        crate::ledger::local_only()?;
        if has("ON") || crate::ledger::database_enabled(&engine.catalog.lock().unwrap(), &canon) {
            return Err(crate::ledger::error(5058, format!("A opção LEDGER do banco '{canon}' não pode ser alterada.")));
        }
    }
    // SEC: nada seria gravado, e o acesso entre bancos segue as regras de quando os dois estão desligados.
    if let Some(p) = toks.windows(2).find(|p| toks[0] == "SET" && matches!(p[0], "TRUSTWORTHY" | "DB_CHAINING") && p[1] == "ON") {
        return Err(CasError::Sql {
            number: 5058,
            message: format!("Option '{}' cannot be set in database '{}'. casSQL does not support {} ON in this version; the option is still OFF.", p[0], canon, p[0]),
        });
    }
    // `COMPATIBILITY_LEVEL [=] [+|-]n` é lido e validado (102 / 15048) ANTES de qualquer efeito: com `SET RECOVERY SIMPLE,
    // COMPATIBILITY_LEVEL = 175` o erro chegava ao cliente depois do `RECOVERY` (ou do `OFFLINE`) já gravado.
    let compat = match toks.iter().position(|t| *t == "COMPATIBILITY_LEVEL") {
        Some(pos) => {
            // O parser entrega os símbolos pelo nome do token (`Eq`, `Minus`, `Plus`); não-número => 102.
            let mut rest = toks[pos + 1..].iter().copied().peekable();
            rest.next_if_eq(&"EQ");
            let neg = rest.next_if(|t| *t == "MINUS" || *t == "PLUS") == Some("MINUS");
            let tok = rest.next().unwrap_or("");
            let lvl = tok.parse::<i64>().map_err(|_| CasError::Sql {
                number: 102,
                // o texto chega com o nome do token (`EQ`, `LPAREN`); a mensagem cita o símbolo, como o SQL Server
                message: format!(
                    "Incorrect syntax near '{}'.",
                    match tok {
                        "" => "COMPATIBILITY_LEVEL",
                        "EQ" => "=",
                        "LPAREN" => "(",
                        "RPAREN" => ")",
                        "CONCAT" => "||",
                        "CONCATEQ" => "||=",
                        t => t,
                    }
                ),
            })?;
            let lvl = if neg { -lvl } else { lvl };
            cassql_catalog::CatalogManager::validate_compatibility_level(lvl)?;
            Some(lvl)
        }
        None => None,
    };
    // O estado é lido e gravado com o catálogo preso: um DROP no meio deixaria a sobra para o próximo banco com o nome.
    let mut cat = engine.catalog.lock().unwrap();
    crate::settle_aborts(engine, &mut cat)?;
    if toks.first() == Some(&"SET") && toks.iter().any(|word| matches!(*word, "READ_ONLY" | "OFFLINE" | "SINGLE_USER" | "RESTRICTED_USER"))
        && crate::broker_database_in_use(engine, &canon) {
        return Err(CasError::Sql { number: 5030, message: "Há uma transação do Service Broker usando o banco.".into() });
    }
    let mut access = engine.admin.lock().unwrap().db_access(&canon);

    if toks.first() == Some(&"MODIFY") && toks.get(1) == Some(&"NAME") {
        // ADM: o parser entrega "MODIFY NAME Eq novo"; o nome novo é o último token.
        let new_name = action
            .split_whitespace()
            .last()
            .map(|s| s.trim_matches(|c| c == '[' || c == ']' || c == '"' || c == ';').to_string())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("NAME") && s != "Eq")
            .ok_or_else(|| CasError::Sql { number: 102, message: "Incorrect syntax near 'NAME'.".into() })?;
        if new_name.eq_ignore_ascii_case(&canon) {
            return Ok(());
        }
        if crate::database_feature_ddl_in_progress(engine, &canon) || crate::has_open_ddl(engine, &canon)
            || crate::ledger::has_open_changes(&cat, &engine.txn.lock().unwrap(), &canon) {
            return Err(CasError::Sql { number: 5030, message: "The database could not be exclusively locked to perform the operation.".into() });
        }
        crate::sec::check_new_name(engine, &cat, &new_name)?;
        let renamed = cat.rename_database(&canon, &new_name)?;
        let created = renamed.created_at_ms;
        // Sem isto o banco perderia os usuários, e um banco novo com o nome antigo os herdaria.
        let moved = engine.auth.rename_database_security(&canon, &new_name, created).and_then(|security| {
            crate::sec::move_database_keys(engine, Some(&canon), &new_name, security).inspect_err(|_| {
                if security == cassql_auth::SecurityRename::Moved {
                    let _ = engine.auth.rename_database_security(&new_name, &canon, created);
                }
            })
        });
        if let Err(error) = moved {
            cat.rename_database(&new_name, &canon)?;
            return Err(error);
        }
        crate::clr::invalidate(engine, renamed.database_id);
        engine.admin.lock().unwrap().rename_db_access(&canon, &new_name);
        drop(cat);
        if session.current_db.eq_ignore_ascii_case(&canon) {
            session.current_db = new_name.clone();
            out.db_changed_to = Some(new_name.clone());
        }
        engine.diag.update_session_database(session.session_id as i32, &new_name);
        out.message = format!("The database name '{}' has been set.", new_name);
        return Ok(());
    }
    if let Some(pos) = toks.iter().position(|t| *t == "COLLATE") {
        let coll = action
            .split_whitespace()
            .nth(pos + 1)
            .map(|s| s.trim_matches(|c| c == '[' || c == ']' || c == ';').to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| CasError::Sql { number: 102, message: "Incorrect syntax near 'COLLATE'.".into() })?;
        validate_database_collation(&coll)?;
        cat.alter_database_collation(&canon, &coll)?;
        access.collation = Some(coll);
    }
    if has("READ_ONLY") {
        access.read_only = true;
    }
    if has("READ_WRITE") {
        access.read_only = false;
    }
    if has("SINGLE_USER") {
        access.user_access = "SINGLE_USER".into();
    } else if has("RESTRICTED_USER") {
        access.user_access = "RESTRICTED_USER".into();
    } else if has("MULTI_USER") {
        access.user_access = "MULTI_USER".into();
    }
    if upper.contains("RECOVERY SIMPLE") {
        cat.alter_database_recovery_model(&canon, RecoveryModel::Simple)?;
    } else if upper.contains("RECOVERY FULL") {
        cat.alter_database_recovery_model(&canon, RecoveryModel::Full)?;
    } else if upper.contains("RECOVERY BULK_LOGGED") {
        cat.alter_database_recovery_model(&canon, RecoveryModel::BulkLogged)?;
    }
    if has("OFFLINE") {
        cat.alter_database_state(&canon, DatabaseState::Offline)?;
    } else if has("ONLINE") {
        cat.alter_database_state(&canon, DatabaseState::Online)?;
    }
    if let Some(lvl) = compat {
        cat.alter_database_compatibility_level(&canon, lvl)?;
    }
    // ADM: persiste READ_ONLY / SINGLE_USER no catálogo (sobrevive a reinício; sys.databases lê de lá).
    cat.alter_database_access(&canon, access.read_only, &access.user_access)?;
    engine.admin.lock().unwrap().set_db_access(&canon, access);
    drop(cat);
    // `WITH ROLLBACK IMMEDIATE` (usado por SMO KillDatabase): encerra as outras sessões do banco; cada conexão
    // desfaz a própria transação ao fechar.
    // ponytail: `ROLLBACK AFTER n` é tratado como imediato; esperar n segundos só se algum cliente depender disso.
    if has("ROLLBACK") && (has("IMMEDIATE") || has("AFTER")) {
        kill_database_sessions(engine, session, &canon);
    }
    out.message = format!("Database '{}' altered.", canon);
    Ok(())
}

fn exec_kill(engine: &Engine, session: &SessionState, spid: i64, out: &mut ExecResult) -> CasResult<()> {
    if spid == session.session_id as i64 {
        return Err(CasError::Sql {
            number: 6104,
            message: "Cannot use KILL to kill your own process.".to_string(),
        });
    }
    if spid == INTERNAL_SPID as i64 {
        return Err(CasError::Sql { number: 6107, message: "Only user processes can be killed.".into() });
    }
    if !engine.diag.list_sessions().iter().any(|s| s.session_id as i64 == spid) {
        return Err(CasError::Sql {
            number: 6106,
            message: format!("Process ID {} is not a valid process ID. Choose a number between 1 and 32767.", spid),
        });
    }
    // A conexão dona é acordada, fecha o socket e desfaz a transação aberta.
    engine.diag.kill_session(spid as i32);
    out.message = format!("Process {} killed.", spid);
    Ok(())
}

fn exec_waitfor(engine: &Engine, session: &SessionState, kind: cassql_sql_parser::WaitForKind, text: &str) -> CasResult<()> {
    let bad = || CasError::Sql {
        number: 9815,
        message: "Incorrect time syntax in time string used with WAITFOR.".into(),
    };
    // aceita hh:mm[:ss[.fff]]; datetime completo ('1900-01-01 hh:mm:ss') usa só a parte da hora.
    let t = text.trim();
    let t = t.rsplit(' ').next().unwrap_or(t);
    let t = t.trim_start_matches('T');
    let mut it = t.split(':');
    let h: f64 = it.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let m: f64 = it.next().unwrap_or("0").parse().map_err(|_| bad())?;
    let s: f64 = it.next().unwrap_or("0").parse().map_err(|_| bad())?;
    let total = h * 3600.0 + m * 60.0 + s;
    let secs = match kind {
        cassql_sql_parser::WaitForKind::Delay => total,
        cassql_sql_parser::WaitForKind::Time => {
            use chrono::Timelike;
            let now = cassql_core::det::now_local().time();
            let cur = now.num_seconds_from_midnight() as f64;
            let mut d = total - cur;
            if d < 0.0 {
                d += 86400.0;
            }
            d
        }
    };
    // TYP: dorme em fatias de 50 ms; ATTENTION (cassql_types::cancel) interrompe como o Cancelar do SSMS.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs.max(0.0));
    while std::time::Instant::now() < deadline {
        crate::ensure_not_killed(engine, session)?;
        if cassql_types::cancel::requested(session.session_id) {
            return Err(CasError::Sql {
                number: 3617,
                message: "The batch was canceled by the client.".into(),
            });
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        crate::change_set::sleep(left.min(std::time::Duration::from_millis(50)));
    }
    Ok(())
}

fn format_raiserror(template: &str, args: &[SqlValue]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len() + 16);
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    let mut arg_idx = 0;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if next == '%' {
                out.push('%');
                i += 2;
                continue;
            }
            if matches!(next, 's' | 'd' | 'i' | 'u' | 'o' | 'x' | 'X') {
                if let Some(a) = args.get(arg_idx) {
                    out.push_str(&a.to_string_repr());
                    arg_idx += 1;
                }
                i += 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn exec_set_option(
    engine: &Engine,
    session: &mut SessionState,
    opt: &SetOption,
) -> CasResult<()> {
    match opt {
        SetOption::OnOff { option, .. } if option.eq_ignore_ascii_case("DEADLOCK_PRIORITY") => {
            return Err(invalid_deadlock_priority());
        }
        SetOption::OnOff { option, on } => match option.to_ascii_uppercase().as_str() {
            "NOCOUNT" => session.nocount = *on,
            "IMPLICIT_TRANSACTIONS" => session.implicit_transactions = *on,
            "XACT_ABORT" => {
                session.xact_abort = *on;
                if let Some(tid) = session.current_txn {
                    let _ = engine.txn.lock().unwrap().set_xact_abort(tid, *on);
                }
            }
            other => {
                // ponytail: ANSI_NULLS, QUOTED_IDENTIFIER, ARITHABORT etc. só são registrados (DBCC USEROPTIONS);
                // não mudam a semântica de execução. Guardado em session.variables (some ao sair de proc).
                session
                    .variables
                    .insert(format!("set:{}", other.to_ascii_lowercase()), SqlValue::Bool(*on));
            }
        },
        SetOption::IdentityInsert { table, on } => {
            crate::sec::check_alter_table(engine, session, table)?;
            if *on {
                let target = format!(
                    "{}.{}",
                    table.schema().unwrap_or("dbo").to_ascii_lowercase(),
                    table.name().to_ascii_lowercase()
                );
                session.identity_insert_table = Some(target);
            } else {
                session.identity_insert_table = None;
            }
        }
        SetOption::TransactionIsolationLevel(iso) => {
            let level = match iso {
                IsolationLevelAst::ReadUncommitted => IsolationLevel::ReadUncommitted,
                IsolationLevelAst::ReadCommitted => IsolationLevel::ReadCommitted,
                IsolationLevelAst::RepeatableRead => IsolationLevel::RepeatableRead,
                IsolationLevelAst::Serializable => IsolationLevel::Serializable,
                IsolationLevelAst::Snapshot => IsolationLevel::Snapshot,
            };
            session.isolation_level = level;
            if let Some(tid) = session.current_txn {
                let _ = engine.txn.lock().unwrap().set_isolation_level(tid, level);
            }
        }
        SetOption::Other { option, value } => {
            let key = option.to_ascii_lowercase();
            // RT: estado real da sessao (SET ROWCOUNT / LOCK_TIMEOUT / DATEFIRST / DATEFORMAT).
            // O agente TYP pode ler session.date_format ("mdy"/"dmy"/"ymd"/...) e session.date_first (1..7).
            match key.as_str() {
                "rowcount" => {
                    // RT2: SET ROWCOUNT @var
                    let v = value.trim();
                    session.row_limit = match v.strip_prefix('@') {
                        Some(_) => session
                            .variables
                            .get(&v.to_ascii_lowercase())
                            .and_then(|x| x.to_i64().ok())
                            .unwrap_or(0)
                            .max(0) as usize,
                        None => v.parse::<usize>().unwrap_or(0),
                    }
                }
                "textsize" => {
                    let v = value.trim();
                    let parsed = match v.strip_prefix('@') {
                        Some(_) => session
                            .variables
                            .get(&v.to_ascii_lowercase())
                            .and_then(|x| x.to_i64().ok())
                            .unwrap_or(2_147_483_647),
                        None => v.parse::<i64>().unwrap_or(2_147_483_647),
                    };
                    session.textsize = if parsed == 0 {
                        4096
                    } else if parsed < 0 {
                        2_147_483_647
                    } else {
                        parsed.min(i32::MAX as i64) as i32
                    };
                }
                "lock_timeout" => session.lock_timeout = value.trim().parse::<i64>().unwrap_or(-1),
                "deadlock_priority" => {
                    let value = value.trim().to_ascii_lowercase();
                    let priority = match value.as_str() {
                        "low" => Some(-5),
                        "normal" => Some(0),
                        "high" => Some(5),
                        _ if value.starts_with('@') => session.variables.get(&value)
                            .filter(|value| !value.is_null())
                            .and_then(|value| value.to_i64().ok()),
                        _ => value.parse().ok(),
                    }.filter(|priority| (-10..=10).contains(priority))
                        .ok_or_else(invalid_deadlock_priority)?;
                    session.set_deadlock_priority(engine, priority as i8)?;
                }
                "datefirst" => {
                    session.date_first = value.trim().parse::<u8>().ok().filter(|d| (1..=7).contains(d)).unwrap_or(7)
                }
                "dateformat" => {
                    session.date_format = value.trim().to_ascii_lowercase();
                    cassql_types::datetime::set_session_dateformat(&session.date_format);
                }
                // RT: SET LANGUAGE ajusta DATEFORMAT/DATEFIRST padrao (us_english mdy/7, british dmy/1, portugues dmy/7).
                "language" => {
                    let l = value.trim().trim_matches(['\'', '[', ']']).to_lowercase();
                    // nome ou alias de sys.syslanguages; "portugues" sem acento como atalho historico
                    let (fmt, first) = cassql_catalog::system_views::SQL_LANGUAGES
                        .iter()
                        .find(|x| x.3.to_lowercase() == l || x.4.to_lowercase() == l)
                        .map(|x| (x.1, x.2))
                        .unwrap_or(if l == "portugues" { ("dmy", 7) } else { ("mdy", 7) });
                    session.date_format = fmt.to_string();
                    session.date_first = first;
                    cassql_types::datetime::set_session_dateformat(fmt);
                }
                _ => {}
            }
            if matches!(
                key.as_str(),
                "textsize" | "lock_timeout" | "language" | "dateformat" | "datefirst"
            ) {
                let stored = if key == "textsize" {
                    session.textsize.to_string()
                } else {
                    value.clone()
                };
                session
                    .variables
                    .insert(format!("set:{}", key), SqlValue::String(stored));
            }
        }
    }
    Ok(())
}

fn invalid_deadlock_priority() -> CasError {
    CasError::Sql { number: 102, message: "DEADLOCK_PRIORITY exige LOW, NORMAL, HIGH ou um inteiro de -10 a 10.".into() }
}

fn session_opt_on(session: &SessionState, key: &str, default: bool) -> bool {
    match session.variables.get(&format!("set:{}", key)) {
        Some(SqlValue::Bool(b)) => *b,
        _ => default,
    }
}

fn session_opt_str(session: &SessionState, key: &str, default: &str) -> String {
    match session.variables.get(&format!("set:{}", key)) {
        Some(SqlValue::String(s)) if !s.is_empty() => s.clone(),
        _ => default.to_string(),
    }
}

/// `DBCC USEROPTIONS` rows (`Set Option` / `Value`), as SqlClient/SMO read them.
fn user_options_rows(session: &SessionState) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = vec![
        ("textsize".into(), session_opt_str(session, "textsize", "2147483647")),
        ("language".into(), session_opt_str(session, "language", "us_english")),
        ("dateformat".into(), session_opt_str(session, "dateformat", "mdy")),
        ("datefirst".into(), session_opt_str(session, "datefirst", "7")),
        ("lock_timeout".into(), session_opt_str(session, "lock_timeout", "-1")),
    ];
    let flags: [(&str, bool); 7] = [
        ("quoted_identifier", true),
        ("arithabort", true),
        ("ansi_null_dflt_on", true),
        ("ansi_warnings", true),
        ("ansi_padding", true),
        ("ansi_nulls", true),
        ("concat_null_yields_null", true),
    ];
    for (name, default) in flags {
        if session_opt_on(session, name, default) {
            rows.push((name.into(), "SET".into()));
        }
    }
    for name in ["cursor_close_on_commit", "numeric_roundabort", "arithignore", "ansi_null_dflt_off"] {
        if session_opt_on(session, name, false) {
            rows.push((name.into(), "SET".into()));
        }
    }
    if session.implicit_transactions {
        rows.push(("implicit_transactions".into(), "SET".into()));
    }
    if session.nocount {
        rows.push(("nocount".into(), "SET".into()));
    }
    if session.xact_abort {
        rows.push(("xact_abort".into(), "SET".into()));
    }
    rows.push((
        "isolation level".into(),
        match session.isolation_level {
            IsolationLevel::ReadUncommitted => "read uncommitted",
            IsolationLevel::ReadCommitted | IsolationLevel::ReadCommittedSnapshot => "read committed",
            IsolationLevel::RepeatableRead => "repeatable read",
            IsolationLevel::Serializable => "serializable",
            IsolationLevel::Snapshot => "snapshot",
        }
        .into(),
    ));
    rows
}

/// Bare identifiers in DBCC args (`DBCC CHECKDB(SalesDB)`, `RESEED`) are names, not columns.
fn dbcc_arg_str(
    engine: &Engine,
    session: &mut SessionState,
    e: &Expr,
) -> CasResult<String> {
    match e {
        Expr::Identifier(s) => Ok(s.clone()),
        Expr::CompoundIdentifier(p) => Ok(p.join(".")),
        _ => Ok(eval_expr(engine, session, e, &RowContext::empty(), &CteMap::new(), None)?
            .to_string_repr()),
    }
}

fn varchar_col(name: &str, max: u32) -> TypedColumn {
    TypedColumn {
        name: name.into(),
        sql_type: SqlType::VarChar { max: Some(max as _) },
        nullable: true,
    }
}

fn int_col(name: &str) -> TypedColumn {
    TypedColumn { name: name.into(), sql_type: SqlType::Int, nullable: true }
}

fn float_col(name: &str) -> TypedColumn {
    TypedColumn { name: name.into(), sql_type: SqlType::Float { n: 53 }, nullable: true }
}

/// `DBCC CHECKPRIMARYFILE ('file.mdf', 0|2|3)`: what the SSMS "Attach Database" dialog (SMO
/// `Server/PrimaryFile`) reads before issuing `CREATE DATABASE ... FOR ATTACH`.
/// ponytail: option 1 (full file list with sizes) is not implemented; SMO does not use it.
fn dbcc_checkprimaryfile(
    engine: &Engine,
    session: &mut SessionState,
    args: &[Expr],
    out: &mut ExecResult,
) -> CasResult<()> {
    crate::sec::require_sysadmin(engine, session, "DBCC CHECKPRIMARYFILE")?;
    let path = match args.first() {
        Some(a) => dbcc_arg_str(engine, session, a)?,
        None => String::new(),
    };
    let option = match args.get(1) {
        Some(a) => dbcc_arg_str(engine, session, a)?.trim().parse::<i32>().unwrap_or(-1),
        None => 0,
    };
    if !std::path::Path::new(&path).is_file() {
        return Err(CasError::Sql {
            number: 5120,
            message: format!(
                "Unable to open the physical file \"{}\". Operating system error 2: \"2(The system cannot find the file specified.)\".",
                path
            ),
        });
    }
    let probe = cassql_backup::mdf_reader::MdfReader::probe(std::path::Path::new(&path));
    let variant = |n: &str| TypedColumn { name: n.into(), sql_type: SqlType::SqlVariant, nullable: true };
    let nvarchar = |n: &str, max: usize| TypedColumn { name: n.into(), sql_type: SqlType::NVarChar { max: Some(max) }, nullable: true };
    let rs = match (option, probe) {
        (0, p) => ResultSet { columns: vec![int_col("IsMDF")], rows: vec![vec![SqlValue::I32(p.is_ok() as i32)]] },
        (2 | 3, Err(_)) => {
            return Err(CasError::Sql {
                number: 5171,
                message: format!("{} is not a primary database file.", path),
            })
        }
        (2, Ok(p)) => ResultSet {
            columns: vec![variant("property"), variant("value")],
            rows: vec![
                vec![SqlValue::String("Database name".into()), SqlValue::String(p.db_name)],
                vec![SqlValue::String("Database version".into()), SqlValue::I32(p.db_version as i32)],
                vec![SqlValue::String("Collation".into()), SqlValue::I32(p.collation_id as i32)],
            ],
        },
        (3, Ok(p)) => ResultSet {
            columns: vec![int_col("status"), int_col("fileid"), nvarchar("name", 128), nvarchar("filename", 260)],
            rows: p
                .files
                .into_iter()
                .map(|f| {
                    vec![
                        SqlValue::I32(f.status),
                        SqlValue::I32(f.file_id as i32),
                        SqlValue::String(f.name),
                        SqlValue::String(f.filename),
                    ]
                })
                .collect(),
        },
        _ => {
            return Err(CasError::Sql {
                number: 2526,
                message: "Incorrect DBCC statement. Check the documentation for the correct DBCC syntax and options.".into(),
            })
        }
    };
    out.push_result_set(rs);
    Ok(())
}

fn exec_dbcc(
    engine: &Engine,
    session: &mut SessionState,
    command: &str,
    args: &[Expr],
    options: &[String],
    out: &mut ExecResult,
) -> CasResult<()> {
    let upper = command.trim().to_ascii_uppercase();

    // Permissão dos DBCC (Learn, "Permissions" de cada comando). CHECKDB, CHECKTABLE, CHECKIDENT, SHRINK* e CHECKPRIMARYFILE
    // conferem dentro do próprio braço. Antes TRACEON, OPENTRAN, FREEPROCCACHE, UPDATEUSAGE, SHOWCONTIG, DBREINDEX e outros rodavam
    // para qualquer login (NEO4A r18). Só avalia os argumentos dos comandos que precisam deles.
    let precisa_args = matches!(
        upper.as_str(),
        "INPUTBUFFER" | "UPDATEUSAGE" | "OPENTRAN" | "CHECKCONSTRAINTS" | "SHOWCONTIG" | "DBREINDEX" | "CLEANTABLE" | "INDEXDEFRAG"
            | "SHOW_STATISTICS"
    );
    let (arg0, arg1) = if precisa_args {
        (
            match args.first() {
                Some(a) => Some(dbcc_arg_str(engine, session, a)?),
                None => None,
            },
            match args.get(1) {
                Some(a) => Some(dbcc_arg_str(engine, session, a)?),
                None => None,
            },
        )
    } else {
        (None, None)
    };
    crate::sec::check_dbcc_command(engine, session, &upper, arg0.as_deref(), arg1.as_deref())?;

    match upper.as_str() {
        "CHECKCONSTRAINTS" => check_constraints(engine, session, arg0.as_deref(), options, out),
        "USEROPTIONS" => {
            let rows = user_options_rows(session)
                .into_iter()
                .map(|(k, v)| vec![SqlValue::String(k), SqlValue::String(v)])
                .collect();
            out.push_result_set(ResultSet {
                columns: vec![varchar_col("Set Option", 35), varchar_col("Value", 128)],
                rows,
            });
            out.message = "DBCC execution completed. If DBCC printed error messages, contact your system administrator."
                .into();
            Ok(())
        }
        "CHECKDB" | "CHECKTABLE" | "CHECKCATALOG" | "CHECKALLOC" | "CHECKFILEGROUP" => {
            // CHECKDB(name | 0 | '') verifies `name`; no/0 argument = session database.
            let mut target = session.current_db.clone();
            if upper == "CHECKDB" || upper == "CHECKCATALOG" || upper == "CHECKALLOC" {
                if let Some(a) = args.first() {
                    let s = dbcc_arg_str(engine, session, a)?;
                    if !s.trim().is_empty() && s.trim() != "0" {
                        target = s.trim().to_string();
                    }
                }
            }
            // sysadmin ou db_owner (Learn, "Permissions" de cada comando); o CHECKTABLE do casSQL verifica o banco inteiro e devolve
            // a contagem de linhas de todas as tabelas, então exige o banco e não só a tabela (NEO3A r17)
            crate::sec::check_dbcc_db(engine, session, &upper, &target)?;
            let cat = engine.catalog.lock().unwrap();
            let admin = engine.admin.lock().unwrap();
            let report = admin.check_db_in(&cat, Some(&engine.data_dir), Some(&target))?;
            let summary = report.summary();
            let tbl = report.to_table();
            let rs = string_table_to_result_set(tbl.columns, tbl.rows);
            out.push_result_set(rs);
            out.info_messages.push(summary.clone());
            out.message = summary;
            Ok(())
        }
        "CHECKIDENT" => {
            if args.is_empty() {
                return Err(CasError::Sql {
                    number: 2501,
                    message: "Cannot find a table or object with the name ''. Check the system catalog."
                        .into(),
                });
            }
            let tbl_str = dbcc_arg_str(engine, session, &args[0])?;
            let (db, schema, tbl) =
                crate::eval::resolve_three_part_str(&session.current_db, &tbl_str);
            let col = {
                let cat = engine.catalog.lock().unwrap();
                let meta = cat.get_table_in_db(&db, &schema, &tbl).ok_or_else(|| CasError::Sql {
                    number: 2501,
                    message: format!(
                        "Cannot find a table or object with the name '{}'. Check the system catalog.",
                        tbl_str
                    ),
                })?;
                meta.columns.iter().find(|c| c.is_identity).cloned().ok_or_else(|| CasError::Sql {
                    number: 7997,
                    message: format!("'{}' does not contain an identity column.", tbl),
                })?
            };
            // dono do schema, sysadmin, db_owner ou db_ddladmin (Learn); `RESEED` por um login sem nada na tabela mudava a identidade
            // (NEO3A r17)
            crate::sec::check_dbcc_table(engine, session, "CHECKIDENT", &db, &schema, &tbl)?;
            let mode = match args.get(1) {
                Some(a) => dbcc_arg_str(engine, session, a)?.to_ascii_uppercase(),
                None => String::new(),
            };
            let cur = if col.identity_has_generated {
                col.identity_current.to_string()
            } else {
                "NULL".to_string()
            };
            if mode == "RESEED" { crate::check_writable(engine, session, &db)?; }
            if mode == "RESEED" && args.len() >= 3 {
                crate::ensure_session_can_write(engine, session)?;
                let new_val = dbcc_arg_str(engine, session, &args[2])?
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| CasError::Sql {
                        number: 2528,
                        message: "DBCC execution completed. If DBCC printed error messages, contact your system administrator."
                            .into(),
                    })?;
                let mut cat = engine.catalog.lock().unwrap();
                crate::settle_aborts(engine, &mut cat)?;
                cat.reseed_identity(&db, &schema, &tbl, new_val)?;
                out.message = format!(
                    "Checking identity information: current identity value '{}'.",
                    cur
                );
            } else if mode == "RESEED" {
                // RESEED sem valor: reajusta para o valor atual da coluna.
                out.message = format!(
                    "Checking identity information: current identity value '{}', current column value '{}'.",
                    cur, cur
                );
            } else {
                out.message = format!(
                    "Checking identity information: current identity value '{}', current column value '{}'.",
                    cur, cur
                );
            }
            out.info_messages.push(out.message.clone());
            out.info_messages.push(
                "DBCC execution completed. If DBCC printed error messages, contact your system administrator."
                    .into(),
            );
            Ok(())
        }
        "SHOWCONTIG" => {
            let tbl_arg = match args.first() {
                Some(a) => Some(dbcc_arg_str(engine, session, a)?),
                None => None,
            };
            let cat = engine.catalog.lock().unwrap();
            let tables = match tbl_arg {
                Some(ref t) => {
                    let (db, schema, name) =
                        crate::eval::resolve_three_part_str(&session.current_db, t);
                    cat.get_table_in_db(&db, &schema, &name)
                        .filter(|m| !m.internal)
                        .cloned()
                        .map(|m| vec![(db, m)])
                        .ok_or_else(|| CasError::Sql {
                            number: 2501,
                            message: format!(
                                "Cannot find a table or object with the name '{}'. Check the system catalog.",
                                t
                            ),
                        })?
                }
                None => cat
                    .list_tables_in_db(&session.current_db, None)
                    .into_iter()
                    .map(|m| (session.current_db.clone(), m))
                    .collect(),
            };
            let mut rows = Vec::new();
            for (db, t) in tables {
                let nrows = cat.storage_ref().scan_rows(&t.storage_key).map(|r| r.len()).unwrap_or(0);
                let pages = cat.storage_ref().table_pages(&t.storage_key).map(|p| p.len()).unwrap_or(1);
                rows.push(vec![
                    SqlValue::String(t.name.clone()),
                    SqlValue::I32(cat.get_object_id(&db, &t.schema, &t.name).unwrap_or(0)),
                    SqlValue::I32(0),
                    SqlValue::I32(0),
                    SqlValue::I32(pages as i32),
                    SqlValue::I32(nrows as i32),
                    SqlValue::F64(100.0),
                ]);
            }
            out.push_result_set(ResultSet {
                columns: vec![
                    varchar_col("ObjectName", 128),
                    int_col("ObjectId"),
                    int_col("IndexId"),
                    int_col("Level"),
                    int_col("Pages"),
                    int_col("Rows"),
                    float_col("ScanDensity"),
                ],
                rows,
            });
            Ok(())
        }
        "SQLPERF" => {
            let which = match args.first() {
                Some(a) => dbcc_arg_str(engine, session, a)?.to_ascii_uppercase(),
                None => String::new(),
            };
            if which.starts_with("LOGSPACE") {
                let cat = engine.catalog.lock().unwrap();
                let rows = cat
                    .list_databases()
                    .into_iter()
                    .map(|d| {
                        vec![
                            SqlValue::String(d.name),
                            SqlValue::F32(1.0),
                            SqlValue::F32(1.0),
                            SqlValue::I32(0),
                        ]
                    })
                    .collect();
                out.push_result_set(ResultSet {
                    columns: vec![
                        varchar_col("Database Name", 128),
                        TypedColumn { name: "Log Size (MB)".into(), sql_type: SqlType::Real, nullable: true },
                        TypedColumn { name: "Log Space Used (%)".into(), sql_type: SqlType::Real, nullable: true },
                        int_col("Status"),
                    ],
                    rows,
                });
            }
            out.info_messages.push(
                "DBCC execution completed. If DBCC printed error messages, contact your system administrator."
                    .into(),
            );
            Ok(())
        }
        "OPENTRAN" => {
            let msg = match session.current_txn {
                Some(tid) => format!(
                    "Transaction information for database '{}'.\n\nOldest active transaction:\n    SPID (server process ID): {}\n    UID (user ID) : -1\n    Name          : user_transaction\n    LSN           : (0:0:{})",
                    session.current_db, session.session_id, tid.0
                ),
                None => format!(
                    "Transaction information for database '{}'.\n\nNo active open transactions.",
                    session.current_db
                ),
            };
            out.info_messages.push(msg.clone());
            out.info_messages.push(
                "DBCC execution completed. If DBCC printed error messages, contact your system administrator."
                    .into(),
            );
            out.message = msg;
            Ok(())
        }
        "CHECKPRIMARYFILE" => dbcc_checkprimaryfile(engine, session, args, out),
        "SHRINKDATABASE" | "SHRINKFILE" => {
            // sysadmin ou db_owner (Learn); `DBCC SHRINKDATABASE(banco)` confere o banco citado
            let mut alvo = session.current_db.clone();
            if upper == "SHRINKDATABASE" {
                if let Some(a) = args.first() {
                    let s = dbcc_arg_str(engine, session, a)?;
                    if !s.trim().is_empty() && s.trim() != "0" {
                        alvo = s.trim().to_string();
                    }
                }
            }
            crate::sec::check_dbcc_db(engine, session, &upper, &alvo)?;
            out.message = format!("DBCC {} execution completed.", upper);
            out.info_messages.push(out.message.clone());
            Ok(())
        }
        "FREEPROCCACHE" | "DROPCLEANBUFFERS" => {
            out.message = format!("DBCC {} execution completed.", upper);
            out.info_messages.push(out.message.clone());
            Ok(())
        }
        _ => {
            out.message = format!("DBCC {} execution completed.", upper);
            out.info_messages.push(out.message.clone());
            Ok(())
        }
    }
}

fn check_constraints(
    engine: &Engine, session: &mut SessionState, target: Option<&str>, options: &[String], out: &mut ExecResult,
) -> CasResult<()> {
    let optional = |name: &str| options.iter().any(|opt| opt.eq_ignore_ascii_case(name));
    let all = optional("ALL_CONSTRAINTS");
    let limit = if optional("ALL_ERRORMSGS") { usize::MAX } else { 200 };
    let (db, schema, name) = target.map(|t| crate::eval::resolve_three_part_str(&session.current_db, t))
        .unwrap_or_else(|| (session.current_db.clone(), String::new(), String::new()));
    let id = target.and_then(|t| t.trim().parse::<i32>().ok());
    let tables = engine.catalog.lock().unwrap().list_tables_in_db(&db, None);
    let mut matched = target.is_none();
    let mut rows = Vec::new();
    for table in tables {
        let named = |object: &str, object_id| id.map_or_else(
            || (schema.is_empty() || table.schema.eq_ignore_ascii_case(&schema)) && object.eq_ignore_ascii_case(&name),
            |id| object_id == id,
        );
        let whole_table = target.is_none() || named(&table.name, table.object_id);
        matched |= whole_table;
        for c in &table.constraints {
            let explicit = !whole_table && named(&c.name, c.object_id);
            matched |= explicit;
            if !(explicit || whole_table && (!c.is_disabled || all)) {
                continue;
            }
            let (mut columns, keys) = match &c.kind {
                ConstraintKind::Check { expr_sql } => {
                    let tokens = crate::tokenize_spanned(expr_sql)?;
                    let columns = table.columns.iter().enumerate().filter(|(_, column)| tokens.iter().any(|token|
                        matches!(&token.token, crate::Token::Ident(s) if s.eq_ignore_ascii_case(&column.name))))
                        .map(|(i, _)| i).collect::<Vec<_>>();
                    (columns, None)
                }
                ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, .. } => {
                    let parent = engine.catalog.lock().unwrap().get_table_in_db(&db, ref_schema, ref_table).cloned();
                    let mut keys = std::collections::HashSet::new();
                    if let Some(parent) = parent {
                        let (_, parent_cols) = crate::fk_columns(&table, columns, &parent, ref_columns);
                        for record in crate::committed_scan(engine, session, &parent.storage_key)? {
                            crate::ensure_not_interrupted(engine, session)?;
                            let fields = serde_json::from_slice::<Vec<SqlValue>>(&record)?;
                            keys.insert(crate::perf_key_bytes(&fields, &parent_cols, session.collation));
                        }
                    }
                    (crate::positions(&table, columns), Some(keys))
                }
                _ => continue,
            };
            if columns.is_empty() {
                columns.extend(0..table.columns.len());
            }
            for record in crate::committed_scan(engine, session, &table.storage_key)? {
                crate::ensure_not_interrupted(engine, session)?;
                let values = serde_json::from_slice::<Vec<SqlValue>>(&record)?;
                match crate::check_row_constraint(engine, session, &table, &values, c, keys.as_ref()) {
                    Ok(()) => continue,
                    Err(CasError::Sql { number: 547, .. }) => {}
                    Err(error) => return Err(error),
                }
                let predicate = columns.iter().map(|&i| {
                    let name = table.columns[i].name.replace(']', "]]");
                    match values.get(i) {
                        None | Some(SqlValue::Null) => format!("[{name}] IS NULL"),
                        Some(v) => format!("[{name}] = '{}'", v.to_string_repr().replace('\'', "''")),
                    }
                }).collect::<Vec<_>>().join(" AND ");
                rows.push(vec![SqlValue::String(format!("{}.{}", table.schema, table.name)),
                    SqlValue::String(c.name.clone()), SqlValue::String(predicate)]);
                if rows.len() == limit {
                    break;
                }
            }
            if rows.len() == limit { break; }
        }
        if rows.len() == limit { break; }
    }
    if !matched {
        return Err(CasError::Sql { number: 2501, message: format!(
            "Cannot find a table or constraint named '{}' in database '{db}'.", target.unwrap_or_default()) });
    }
    out.push_result_set(ResultSet {
        columns: vec![varchar_col("Table", 517), varchar_col("Constraint", 128), varchar_col("Where", 8000)],
        rows,
    });
    if !optional("NO_INFOMSGS") {
        out.info_messages.push("DBCC execution completed. If DBCC printed error messages, contact your system administrator.".into());
    }
    Ok(())
}

fn user_messages() -> &'static std::sync::Mutex<HashMap<i32, (u8, String)>> {
    static M: std::sync::OnceLock<std::sync::Mutex<HashMap<i32, (u8, String)>>> = std::sync::OnceLock::new();
    M.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// RT2: marcador de argumento DEFAULT em `EXEC` (consumido em `exec_user_procedure`).
pub(crate) const DEFAULT_ARG_MARK: &str = "\u{1}default";

/// RT2: avalia o `DEFAULT` declarado de um parametro (NULL se nao houver).
fn eval_param_default(
    engine: &Engine,
    session: &mut SessionState,
    def_sql: &str,
    ptype: &SqlType,
) -> CasResult<SqlValue> {
    let parsed = parse_sql(&format!("SELECT {}", def_sql))?;
    if let Some(Statement::Query(q)) = parsed.into_iter().next() {
        if let cassql_sql_parser::SetExpr::Select(sel) = q.body {
            if let Some(cassql_sql_parser::SelectItem::Expr { expr, .. }) = sel.projection.into_iter().next() {
                let dv = eval_expr(engine, session, &expr, &RowContext::empty(), &CteMap::new(), None)?;
                return Ok(if dv.is_null() { SqlValue::Null } else { implicit_convert(&dv, ptype).unwrap_or(dv) });
            }
        }
    }
    Ok(SqlValue::Null)
}

fn exec_exec_stmt(
    engine: &Engine,
    session: &mut SessionState,
    exec_stmt: &ExecStmt,
    out: &mut ExecResult,
) -> CasResult<()> {
    let empty_row = RowContext::empty();
    let empty_ctes = CteMap::new();

    // `EXEC @nome`: a variável guarda só o nome da procedure; daqui em diante vale a chamada comum, com as mesmas permissões.
    // No aplicador e na leitura do Raft o nome precisa estar no texto conferido antes: segue o 2812.
    if let ExecTarget::Procedure(obj) = &exec_stmt.target {
        if obj.parts.len() == 1 && obj.name().starts_with('@') && !cassql_core::det::is_active() && !cassql_core::det::is_local_query() {
            let name = eval_expr(engine, session, &Expr::Variable(obj.name().to_string()), &empty_row, &empty_ctes, None)?;
            let name = if name.is_null() { String::new() } else { name.to_string_repr() };
            let target = match parse_sql(&format!("EXEC {name}")).as_deref() {
                Ok([Statement::Exec(ExecStmt { return_var: None, target: ExecTarget::Procedure(target), args })])
                    if args.is_empty() && !target.name().starts_with('@') => target.clone(),
                _ => return Err(CasError::Sql { number: 2812, message: format!("Could not find stored procedure '{name}'.") }),
            };
            let call = ExecStmt { target: ExecTarget::Procedure(target), ..exec_stmt.clone() };
            return exec_exec_stmt(engine, session, &call, out);
        }
    }

    match &exec_stmt.target {
        ExecTarget::DynamicSql(sql_expr) => {
            // `EXEC ('..' + (SELECT ..))`: a subconsulta do texto era avaliada sem conferir SELECT (NEO3A r17)
            crate::sec::check_expr_subqueries(engine, session, sql_expr)?;
            let sql_val = eval_expr(engine, session, sql_expr, &empty_row, &empty_ctes, None)?;
            if sql_val.is_null() {
                return Ok(());
            }
            let dyn_sql = sql_val.to_string_repr();
            if cassql_core::det::is_local_query() {
                // O chamador Raft já conferiu o literal. Evite o encerramento de lote de SQL dinâmico,
                // que pode tentar desfazer uma transação do motor.
                let statements = parse_sql(&dyn_sql)?;
                let [statement @ Statement::Query(_)] = statements.as_slice() else {
                    return Err(CasError::Sql { number: 40510, message: "SQL dinâmico fora do subconjunto de leitura Raft.".into() });
                };
                exec_single_statement(engine, session, statement, None, out)?;
                return Ok(());
            }
            // SEC: SQL dinamico dentro de procedure quebra a cadeia de propriedade
            let db = session.current_db.clone();
            let set_scope = session.set_scope_save(); // RT2
            let sub = with_dynamic_variables(session, |s, _| crate::sec::in_dynamic(engine, s, true,
                |s| engine.execute_in_session(s, &dyn_sql)));
            session.set_scope_end(engine, set_scope, sub.is_err()); // RT2
            let mut sub = sub?;
            sub.db_changed_to = db_left(session, &db);
            merge_exec_result(out, sub);
            Ok(())
        }
        ExecTarget::Procedure(obj) => {
            let mut params: Vec<(Option<String>, SqlValue, bool)> =
                Vec::with_capacity(exec_stmt.args.len());
            let mut output_var_targets: Vec<(usize, String)> = Vec::new();
            let mut types = Vec::new();

            for (idx, arg) in exec_stmt.args.iter().enumerate() {
                // `EXEC p (SELECT ..)`, `sp_executesql @p = (SELECT ..)` e `INSERT .. EXEC p (SELECT ..)` (NEO3A r17)
                crate::sec::check_expr_subqueries(engine, session, &arg.value)?;
                if arg.output {
                    if let Expr::Variable(ref var_name) = arg.value {
                        output_var_targets.push((idx, var_name.to_ascii_lowercase()));
                    }
                }
                // CAT2: `EXEC p @tvp` com variável de tabela => marcador consumido por exec_user_procedure
                let val = match &arg.value {
                    Expr::Identifier(s) if idx == 0 && obj.name().eq_ignore_ascii_case("sp_MShelpindex") => SqlValue::String(s.clone()),
                    Expr::Variable(v) if session.temp_tables.contains_key(&v.to_ascii_lowercase()) => {
                        SqlValue::String(format!("\u{1}tvp:{}", v))
                    }
                    Expr::Default => SqlValue::String(DEFAULT_ARG_MARK.to_string()), // RT2
                    _ => eval_expr(engine, session, &arg.value, &empty_row, &empty_ctes, None)?,
                };
                params.push((arg.name.clone(), val, arg.output));
                if let Some(ty) = crate::eval::udt_expr_type(engine, session, &empty_row, &arg.value)? {
                    types.resize(idx, SqlType::SqlVariant);
                    types.push(SqlType::ClrUdt(Box::new(ty)));
                }
            }

            let proc_name = crate::eval::join_name_parts(&obj.parts);
            let sub = match execute_typed_procedure_call(engine, session, &proc_name, &params, &types) {
                Ok(sub) => sub,
                Err(err @ CasError::ProcedureParameterConversion(_)) if !cassql_core::det::is_active()
                    && obj.name().eq_ignore_ascii_case("sp_executesql") => {
                    if let Some(ret_var) = &exec_stmt.return_var {
                        session.variables.insert(ret_var.to_ascii_lowercase(), SqlValue::I32(8114));
                    }
                    return Err(err);
                }
                Err(err) => return Err(err),
            };

            // RT: nome real do parametro na posicao `idx` (EXEC p 5, 6, @o OUTPUT com DEFAULT no meio).
            let positional_names: Vec<String> = if obj.name().starts_with('#') {
                session
                    .temp_procs
                    .get(&obj.name().to_ascii_lowercase())
                    .map(|p| p.params.iter().map(|x| x.name.to_ascii_lowercase()).collect())
                    .unwrap_or_default()
            } else if obj.name().eq_ignore_ascii_case("sp_executesql") {
                let declared = parse_param_decl_list(&dynamic_declarations(&params), engine, &session.current_db);
                ["@stmt".into(), "@params".into()].into_iter().chain(declared.into_iter().map(|(name, _, _)| name.to_ascii_lowercase())).collect()
            } else {
                let cat = engine.catalog.lock().unwrap();
                let (db, schema, name) = resolve_object_with_synonym(&cat, &session.current_db, obj);
                cat.get_procedure_in_db(&db, &schema, &name)
                    .map(|p| p.params.iter().map(|x| x.name.to_ascii_lowercase()).collect())
                    .unwrap_or_default()
            };

            // Propagate OUTPUT parameter values back into caller variables!
            let mut output_error = None;
            for (out_pos, (idx, var_key)) in output_var_targets.into_iter().enumerate() {
                let param_name_hint = params[idx]
                    .0
                    .as_ref()
                    .map(|n| n.to_ascii_lowercase())
                    .or_else(|| positional_names.get(idx).cloned());
                let matched_val = if let Some(ref pname) = param_name_hint {
                    sub.output_params
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(pname))
                } else {
                    sub.output_params
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&var_key))
                        .or_else(|| sub.output_params.get(idx))
                        // CAT: OUTPUT posicional (xp_instance_regread do SMO): o n-ésimo OUTPUT é o n-ésimo valor devolvido.
                        .or_else(|| sub.output_params.get(out_pos))
                };
                if let Some((param, value)) = matched_val {
                    if let Some(SqlType::ClrUdt(source)) = sub.output_types.get(&param.to_ascii_lowercase()) {
                        if let Err(error) = check_clr_variable_assignment(session, &var_key, source) {
                            session.variables.insert(var_key, SqlValue::Null);
                            output_error.get_or_insert(error);
                            continue;
                        }
                    }
                    let v = coerce_unicode_assignment(&session.variables, &var_key, value.clone())?;
                    session.variables.insert(var_key, v);
                }
            }

            // Assign return status variable (`EXEC @rc = dbo.MyProc`)
            if let Some(ref ret_var) = exec_stmt.return_var {
                let rc = sub.return_status.unwrap_or(0);
                session
                    .variables
                    .insert(ret_var.to_ascii_lowercase(), SqlValue::I32(rc));
            }

            merge_exec_result(out, sub);
            if let Some(error) = output_error { return Err(error); }
            Ok(())
        }
    }
}

/// As saídas e o código de retorno ficam de fora: são só da chamada que os produziu, e não do módulo ou lote que a fez.
pub(crate) fn merge_exec_result(dst: &mut ExecResult, src: ExecResult) {
    // RT: preserva a ordem real dos eventos (result sets, contagens, erros, mensagens).
    let mut src_sets: Vec<Option<ResultSet>> = src.result_sets.into_iter().map(Some).collect();
    for ev in src.events {
        match ev {
            crate::ExecEvent::ResultSet(i) => {
                if let Some(rs) = src_sets.get_mut(i).and_then(|s| s.take()) {
                    dst.push_result_set(rs);
                }
            }
            other => dst.events.push(other),
        }
    }
    for rs in src_sets.into_iter().flatten() {
        dst.push_result_set(rs);
    }
    dst.rows_affected += src.rows_affected;
    dst.info_messages.extend(src.info_messages);
    if !src.message.is_empty() {
        dst.message = src.message;
    }
    if src.db_changed_to.is_some() {
        dst.db_changed_to = src.db_changed_to;
    }
}

/// Banco a avisar ao cliente na saída de um módulo: o `USE` de dentro acaba com ele, e só a troca do nome do banco fica.
fn db_left(session: &SessionState, before: &str) -> Option<String> {
    (session.current_db != before).then(|| session.current_db.clone())
}

/// Core stored procedure / RPC dispatcher used by BOTH `EXEC` statements and `Engine::execute_rpc`.
pub fn execute_procedure_call(
    engine: &Engine,
    session: &mut SessionState,
    proc_name: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    execute_typed_procedure_call(engine, session, proc_name, params, &[])
}

pub(crate) fn execute_typed_procedure_call(engine: &Engine, session: &mut SessionState, proc_name: &str,
    params: &[(Option<String>, SqlValue, bool)], types: &[SqlType]) -> CasResult<ExecResult> {
    let db = session.current_db.clone();
    let mut result = call_procedure(engine, session, proc_name, params, types);
    if let Ok(out) = &mut result {
        out.db_changed_to = db_left(session, &db);
    }
    result
}

fn call_procedure(
    engine: &Engine,
    session: &mut SessionState,
    proc_name: &str,
    params: &[(Option<String>, SqlValue, bool)],
    types: &[SqlType],
) -> CasResult<ExecResult> {
    let parts = crate::eval::name_parts(proc_name);
    let cleaned = parts.join(".");
    if let [db, rest @ ..] = parts.as_slice() {
        if rest.len() > 1 && !db.eq_ignore_ascii_case(&session.current_db) && engine.catalog.lock().unwrap().database_exists(db) {
            let rest = crate::eval::join_name_parts(rest);
            return crate::sec::in_database(engine, session, db, |s| call_procedure(engine, s, &rest, params, types));
        }
    }
    let short_lower = cleaned
        .rsplit('.')
        .next()
        .unwrap_or(&cleaned)
        .to_ascii_lowercase();

    crate::change_set::check_procedure(engine, session, &cleaned, &short_lower)?;
    let udt_rpc = types.iter().any(|ty| matches!(ty, SqlType::ClrUdt(_)));
    if udt_rpc {
        match short_lower.as_str() {
            "sp_executesql" if types.iter().take(2).all(|ty| !matches!(ty, SqlType::ClrUdt(_))) => return exec_sp_executesql_typed(engine, session, params, types),
            "sp_execute" if !matches!(types.first(), Some(SqlType::ClrUdt(_))) => return exec_sp_execute(engine, session, params, types),
            "sp_prepexec" => return exec_sp_prepexec(engine, session, params, types),
            "sp_executesql" | "sp_execute" => return Err(crate::clr::udt_value_unavailable()),
            _ => {}
        }
    }
    if !udt_rpc {
    if let Some(result) = crate::ledger::system_proc(engine, session, &cleaned, &short_lower, params) {
        return result;
    }
    if let Some(result) = crate::query_store::system_proc(engine, session, &cleaned, &short_lower, params) {
        return result;
    }

    // SEC: procedures de sistema de seguranca (sp_addsrvrolemember, sp_password, sp_helpuser...)
    if let Some(r) = crate::sec::system_proc(engine, session, &short_lower, params) {
        return r;
    }

    // AGT: SQL Server Agent (msdb.dbo.sp_*job*/schedule/operator/alert/category/notification, xp_sqlagent_*).
    if cassql_agent::AgentManager::handles_proc(&short_lower) {
        return agt_exec_proc(engine, session, &short_lower, params);
    }

    // Objeto ou catálogo de outro banco, citado no argumento.
    let named: &[Option<String>] = match short_lower.as_str() {
        "sp_help" | "sp_helptext" | "sp_helpindex" | "sp_helpconstraint" | "sp_spaceused" | "sp_special_columns" | "sp_table_privileges" => {
            &[params.first().map(|(_, v, _)| crate::eval::resolve_three_part_str(&session.current_db, &v.to_string_repr()).0)]
        }
        "sp_columns" | "sp_columns_100" | "sp_pkeys" | "sp_fkeys" | "sp_statistics" | "sp_statistics_100" | "sp_stored_procedures" => &[
            sproc_opt_str(params, &["@table_qualifier", "@sp_qualifier", "@pktable_qualifier"], 2),
            sproc_opt_str(params, &["@fktable_qualifier"], 5),
        ],
        _ => &[],
    };
    named.iter().flatten().try_for_each(|db| crate::sec::check_foreign_db(engine, session, db))?;

    // 1. Built-in SQL Server system stored procedures & TDS RPC procedures
    match short_lower.as_str() {
        // TYP: sp_set_session_context @key, @value [, @read_only] -> SESSION_CONTEXT(key)
        "sp_set_session_context" => {
            let get = |n: &str, i: usize| {
                params
                    .iter()
                    .find(|(pn, _, _)| pn.as_deref().is_some_and(|p| p.trim_start_matches('@').eq_ignore_ascii_case(n)))
                    .or_else(|| params.get(i))
                    .map(|(_, v, _)| v.clone())
                    .unwrap_or(SqlValue::Null)
            };
            let key = get("key", 0).to_string_repr().to_ascii_lowercase();
            session.session_context.insert(key, get("value", 1));
            return Ok(ExecResult::default());
        }
        "sp_addextendedproperty" | "sp_updateextendedproperty" | "sp_dropextendedproperty" => {
            return exec_cat_extended_property(engine, session, short_lower.as_str(), params) // CAT
        }
        // BAK: sp_addumpdevice / sp_dropdevice / sp_helpdevice / sp_delete_backuphistory / sp_delete_database_backuphistory
        "sp_addumpdevice" | "sp_dropdevice" | "sp_helpdevice" | "sp_delete_backuphistory"
        | "sp_delete_database_backuphistory" => {
            match short_lower.as_str() {
                "sp_helpdevice" => {}
                "sp_addumpdevice" | "sp_dropdevice" => crate::sec::require_server_role(engine, session, "diskadmin")?,
                _ => crate::sec::require_server_role(engine, session, "sysadmin")?,
            }
            if short_lower != "sp_helpdevice" {
                crate::ensure_session_can_write(engine, session)?;
            }
            return crate::bak_exec_proc(engine, short_lower.as_str(), params)
        }
        "sp_executesql" => return exec_sp_executesql(engine, session, params),
        "sp_prepare" => return exec_sp_prepare(session, params),
        "sp_execute" => return exec_sp_execute(engine, session, params, types),
        "sp_prepexec" => return exec_sp_prepexec(engine, session, params, types),
        "sp_unprepare" => return exec_sp_unprepare(session, params),
        "sp_configure" => return exec_sp_configure(engine, session, params),
        "sp_add_trusted_assembly" | "sp_drop_trusted_assembly" => {
            return crate::clr::trust_proc(engine, session, short_lower == "sp_add_trusted_assembly", params);
        }
        // SMO ServerConnection.UserProfile (Script > "Acao de Script no Trabalho", Agent): bitmask de privilegios.
        "sp_msdbuserpriv" => {
            let mode = params.first().map(|(_, v, _)| v.to_string_repr().to_ascii_lowercase()).unwrap_or_default();
            let v = if mode.starts_with("serv") { crate::sec::server_user_profile(engine, session) } else { 0 };
            let mut res = ExecResult::default();
            res.push_result_set(ResultSet { columns: vec![int_col("")], rows: vec![vec![SqlValue::I32(v)]] });
            res.return_status = Some(v);
            return Ok(res);
        }
        // SSMS Propriedades do Servidor > Avancado > "Opcao de Atualizacao de Texto Completo" (FullTextService).
        "sp_fulltext_service" => {
            crate::sec::require_sysadmin(engine, session, "sp_fulltext_service")?;
            let arg = |name: &str, pos: usize| {
                params
                    .iter()
                    .find(|(n, _, _)| n.as_deref().is_some_and(|n| n.trim_start_matches('@').eq_ignore_ascii_case(name)))
                    .or_else(|| params.get(pos).filter(|(n, _, _)| n.is_none()))
                    .map(|(_, v, _)| v.clone())
            };
            let action = arg("action", 0).map(|v| v.to_string_repr().to_ascii_lowercase()).unwrap_or_default();
            let value = arg("value", 1).and_then(|v| v.to_i64().ok());
            let key = match action.as_str() {
                "upgrade_option" => "upgradeoption",
                "verify_signature" => "verifysignature",
                "load_os_resources" => "loadosresources",
                "connect_timeout" => "connecttimeout",
                "data_timeout" => "datatimeout",
                "resource_usage" => "resourceusage",
                // acoes sem valor (clean_up, update_languages, restart_all_fdhosts): nada a fazer sem full-text
                "clean_up" | "update_languages" | "restart_all_fdhosts" => "",
                _ => {
                    return Err(CasError::Sql {
                        number: 15600,
                        message: "An invalid parameter or option was specified for procedure 'sp_fulltext_service'.".into(),
                    })
                }
            };
            if !key.is_empty() {
                let Some(v) = value else {
                    return Err(CasError::Sql {
                        number: 15600,
                        message: "An invalid parameter or option was specified for procedure 'sp_fulltext_service'.".into(),
                    });
                };
                cassql_funcs::system_funcs::fulltext_service_options().lock().unwrap().insert(key.to_string(), v as i32);
            }
            return Ok(ExecResult {
                return_status: Some(0),
                ..Default::default()
            });
        }
        "sp_help" => return exec_sp_help(engine, session, params),
        "sp_helpdb" => return exec_sp_helpdb(engine, session, params),
        "sp_helpindex" => return exec_sp_helpindex(engine, session, params),
        "sp_helptext" => return exec_sp_helptext(engine, session, params),
        "sp_helptrigger" => return exec_sp_helptrigger(engine, session, params),
        "sp_mstablechecks" | "sp_mshelpindex" | "sp_mshelpcolumns" => return designer_table(engine, session, &short_lower, params),
        "sp_msobjectprivs" if params.len() == 1 => return designer_table(engine, session, &short_lower, params),
        "sp_msdependencies" if params.len() == 5 && params[1].1.is_null() && params[2].1.to_i64().ok() == Some(0x60005)
            && params[3].1.is_null() && params[4].1.to_i64().ok() == Some(1) => return designer_table(engine, session, &short_lower, params),
        "sp_mstablerefs" if sproc_opt_str(params, &["@direction"], 2).is_some_and(|d| d.eq_ignore_ascii_case("both")) => {
            return designer_refs(engine, session, params);
        }
        "sp_help_fulltext_catalogs" => return exec_sp_help_fulltext_catalogs(session, params),
        "sp_spaceused" => return exec_sp_spaceused(engine, session, params),
        "sp_who" => return exec_sp_who(engine, session, false),
        "sp_who2" => return exec_sp_who(engine, session, true),
        "sp_databases" => return exec_sp_databases(engine),
        "sp_helpconstraint" => return exec_sp_helpconstraint(engine, session, params),
        "sp_depends" => return Ok(w3_result(
            vec![varchar_col("name", 257), varchar_col("type", 16), varchar_col("updated", 7), varchar_col("selected", 8), varchar_col("column", 128)],
            vec![],
        )),
        "sp_special_columns" => return exec_sp_special_columns(engine, session, params),
        "sp_table_privileges" => return exec_sp_table_privileges(engine, session, params),
        "sp_enumerrorlogs" | "sp_readerrorlog" | "xp_readerrorlog" | "sp_cycle_errorlog" | "sp_cycle_agent_errorlog" => {
            return exec_error_log(engine, session, &short_lower, params)
        }
        // ponytail: mensagens do usuário não são guardadas (RAISERROR com msg_id ainda não consulta sys.messages).
        // RT2: mensagens de usuario (50001+) guardadas em memoria para RAISERROR(<numero>, ...).
        // ponytail: nao persiste entre reinicios nem aparece em sys.messages; subir para o catalogo se precisar.
        "sp_addmessage" | "sp_dropmessage" => {
            crate::sec::require_server_role(engine, session, "serveradmin")?;
            let num = find_param_by_name_or_pos(params, "@msgnum", 0).and_then(|v| v.to_i64().ok());
            if let Some(n) = num {
                let mut m = user_messages().lock().unwrap();
                if short_lower == "sp_dropmessage" {
                    m.remove(&(n as i32));
                } else {
                    let sev = find_param_by_name_or_pos(params, "@severity", 1)
                        .and_then(|v| v.to_i64().ok())
                        .unwrap_or(16) as u8;
                    let text = find_param_by_name_or_pos(params, "@msgtext", 2)
                        .map(|v| v.to_string_repr())
                        .unwrap_or_default();
                    let replace = find_param_by_name_or_pos(params, "@replace", 5)
                        .map(|v| v.to_string_repr().eq_ignore_ascii_case("replace"))
                        .unwrap_or(false);
                    if m.contains_key(&(n as i32)) && !replace {
                        return Err(CasError::Sql {
                            number: 15043,
                            message: format!("Message {} already exists. Use @replace = 'replace' to overwrite.", n),
                        });
                    }
                    m.insert(n as i32, (sev, text));
                }
            }
            return Ok(ExecResult {
                return_status: Some(0),
                ..Default::default()
            });
        }
        "sp_updatestats" | "sp_recompile" | "sp_refreshview" => {
            return Ok(ExecResult {
                return_status: Some(0),
                ..Default::default()
            });
        }
        "xp_dirtree" => return exec_xp_dirtree(params),
        "xp_fileexist" => {
            let p = params.first().map(|(_, v, _)| v.to_string_repr()).unwrap_or_default();
            let path = std::path::Path::new(&p);
            let parent_ok = path.parent().map(|d| d.as_os_str().is_empty() || d.is_dir()).unwrap_or(false);
            return Ok(w3_result(
                vec![int_col("File Exists"), int_col("File is a Directory"), int_col("Parent Directory Exists")],
                vec![vec![
                    SqlValue::I32(path.is_file() as i32),
                    SqlValue::I32(path.is_dir() as i32),
                    SqlValue::I32(parent_ok as i32),
                ]],
            ));
        }
        "xp_fixeddrives" | "xp_availablemedia" => {
            let drives: Vec<String> = ('A'..='Z')
                .filter(|c| std::path::Path::new(&format!("{}:\\", c)).exists())
                .map(|c| c.to_string())
                .collect();
            // ponytail: espaço livre real exigiria API do SO; valor fixo.
            return Ok(if short_lower == "xp_fixeddrives" {
                w3_result(
                    vec![TypedColumn { name: "drive".into(), sql_type: SqlType::Char { len: 1 }, nullable: false }, int_col("MB free")],
                    drives.into_iter().map(|d| vec![SqlValue::String(d), SqlValue::I32(10240)]).collect(),
                )
            } else {
                w3_result(
                    vec![varchar_col("name", 255), int_col("low free"), int_col("high free"), int_col("media type")],
                    drives
                        .into_iter()
                        .map(|d| vec![SqlValue::String(format!("{}:\\", d)), SqlValue::I32(10240 * 1024), SqlValue::I32(0), SqlValue::I32(2)])
                        .collect(),
                )
            });
        }
        // ADM: sp_renamedb 'old','new' => mesmo caminho de ALTER DATABASE ... MODIFY NAME.
        "sp_renamedb" => {
            let p = |i: usize, n: &str| {
                params
                    .iter()
                    .find(|(k, _, _)| k.as_deref().map(|k| k.trim_start_matches('@').eq_ignore_ascii_case(n)).unwrap_or(false))
                    .or_else(|| params.get(i))
                    .map(|(_, v, _)| v.to_string_repr())
                    .unwrap_or_default()
            };
            let (old, new) = (p(0, "dbname"), p(1, "newname"));
            crate::sec::check_renamedb(engine, session, &old)?;
            let mut res = ExecResult::default();
            exec_alter_database_w3(engine, session, &old, &format!("MODIFY NAME = {}", new), &mut res)?;
            res.return_status = Some(0);
            return Ok(res);
        }
        "sp_rename" => {
            return exec_sp_rename(engine, session, params);
        }
        "sp_getapplock" => return exec_sp_getapplock(engine, session, params),
        "sp_releaseapplock" => return exec_sp_releaseapplock(engine, session, params),
        "sp_columns" | "sp_columns_100" => {
            let default_db = extract_proc_db_prefix(&cleaned, &session.current_db);
            return exec_sp_columns_100(engine, &default_db, params);
        }
        "sp_pkeys" => {
            let default_db = extract_proc_db_prefix(&cleaned, &session.current_db);
            return exec_sp_pkeys(engine, &default_db, params);
        }
        "sp_fkeys" => {
            let default_db = extract_proc_db_prefix(&cleaned, &session.current_db);
            return exec_sp_fkeys(engine, &default_db, params);
        }
        "sp_statistics" | "sp_statistics_100" => {
            let default_db = extract_proc_db_prefix(&cleaned, &session.current_db);
            return exec_sp_statistics_100(engine, session, &default_db, params);
        }
        "sp_stored_procedures" => {
            let default_db = extract_proc_db_prefix(&cleaned, &session.current_db);
            return exec_sp_stored_procedures(engine, &default_db, params);
        }
        "sp_datatype_info" | "sp_datatype_info_100" => {
            return exec_sp_datatype_info(params);
        }
        "sp_reset_connection" => {
            return Ok(ExecResult {
                return_status: Some(0),
                ..Default::default()
            });
        }
        "sp_server_info" => {
            let mut res = ExecResult::default();
            let rs = ResultSet {
                columns: vec![
                    TypedColumn {
                        name: "attribute_id".into(),
                        sql_type: SqlType::Int,
                        nullable: false,
                    },
                    TypedColumn {
                        name: "attribute_name".into(),
                        sql_type: SqlType::VarChar { max: Some(60) },
                        nullable: false,
                    },
                    TypedColumn {
                        name: "attribute_value".into(),
                        sql_type: SqlType::VarChar { max: Some(255) },
                        nullable: false,
                    },
                ],
                rows: vec![
                    vec![
                        SqlValue::I32(1),
                        SqlValue::String("DBMS_NAME".into()),
                        SqlValue::String("casSQL Server".into()),
                    ],
                    vec![
                        SqlValue::I32(2),
                        SqlValue::String("DBMS_VER".into()),
                        SqlValue::String(format!("casSQL {} ({})", session.server_version.year, session.server_version.resource)),
                    ],
                ],
            };
            res.push_result_set(rs);
            res.return_status = Some(0);
            return Ok(res);
        }
        "xp_instance_regread" | "xp_regread" => {
            // SMO/SSMS calls master.dbo.xp_instance_regread N'HKEY_LOCAL_MACHINE', N'...', N'...', @out OUTPUT
            let key_name = params
                .get(2)
                .map(|(_, v, _)| v.to_string_repr().to_ascii_lowercase())
                .unwrap_or_default();
            let out_val = match key_name.as_str() {
                "sqldataroot" | "defaultdata" | "defaultlog" => SqlValue::String(engine.data_dir.display().to_string()),
                // mesma pasta usada por BACKUP com caminho relativo (bak_resolve_path)
                "backupdirectory" => SqlValue::String(engine.data_dir.join("Backup").display().to_string()),
                "loginmode" => SqlValue::I32(2), // Mixed Mode (SQL + Windows)
                "auditlevel" => SqlValue::I32(0),
                "numerrorlogs" => SqlValue::I32(6),
                "perfmonmode" => SqlValue::I32(0),
                "tapeloadwaittime" => SqlValue::I32(-1),
                "isclustered" => SqlValue::I32(0),
                _ => SqlValue::Null,
            };
            let mut res = ExecResult::default();
            if let Some((pname, _, is_out)) = params.get(3) {
                if *is_out {
                    res.output_params.push((
                        pname.clone().unwrap_or_else(|| "@value".into()),
                        out_val.clone(),
                    ));
                }
            }
            if params.len() < 4 || !params[3].2 {
                res.push_result_set(ResultSet {
                    columns: vec![
                        TypedColumn { name: "Value".into(), sql_type: SqlType::NVarChar { max: Some(256) }, nullable: true },
                        TypedColumn { name: "Data".into(), sql_type: widen_inferred_type(out_val.sql_type()), nullable: true },
                    ],
                    rows: vec![vec![
                        params.get(2).map(|(_, v, _)| v.clone()).unwrap_or(SqlValue::Null),
                        out_val,
                    ]],
                });
            }
            res.return_status = Some(0);
            return Ok(res);
        }
        "xp_msver" => {
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get() as i32)
                .unwrap_or(4);
            let mut res = ExecResult::default();
            let all_rows = vec![
                vec![SqlValue::I32(1), SqlValue::String("ProductName".into()), SqlValue::Null, SqlValue::String("Microsoft SQL Server".into())],
                vec![SqlValue::I32(2), SqlValue::String("ProductVersion".into()), SqlValue::I32(((session.server_version.major as i32) << 16) | session.server_version.minor as i32), SqlValue::String(session.server_version.product.into())],
                vec![SqlValue::I32(3), SqlValue::String("Language".into()), SqlValue::I32(1033), SqlValue::String("English (United States)".into())],
                vec![SqlValue::I32(4), SqlValue::String("Platform".into()), SqlValue::Null, SqlValue::String(format!("NT {}", std::env::consts::ARCH))],
                vec![SqlValue::I32(15), SqlValue::String("WindowsVersion".into()), SqlValue::I32(17763), SqlValue::String("10.0 (17763)".into())],
                vec![SqlValue::I32(16), SqlValue::String("ProcessorCount".into()), SqlValue::I32(cpus), SqlValue::String(cpus.to_string())],
                vec![SqlValue::I32(19), SqlValue::String("PhysicalMemory".into()), SqlValue::I32(8192), SqlValue::String("8192 (8589934592)".into())],
            ];
            let filter_name = params.first().and_then(|(_, v, _)| {
                if v.is_null() { None } else { Some(v.to_string_repr().to_ascii_lowercase()) }
            });
            let rows = match filter_name {
                Some(ref f) => all_rows
                    .into_iter()
                    .filter(|r| r[1].to_string_repr().to_ascii_lowercase() == *f)
                    .collect(),
                None => all_rows,
            };
            res.push_result_set(ResultSet {
                columns: vec![
                    TypedColumn { name: "Index".into(), sql_type: SqlType::Int, nullable: true },
                    TypedColumn { name: "Name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                    TypedColumn { name: "Internal_Value".into(), sql_type: SqlType::Int, nullable: true },
                    TypedColumn { name: "Character_Value".into(), sql_type: SqlType::NVarChar { max: Some(512) }, nullable: true },
                ],
                rows,
            });
            res.return_status = Some(0);
            return Ok(res);
        }
        "sp_msgetversion" => {
            let mut res = ExecResult::default();
            res.push_result_set(ResultSet {
                columns: vec![
                    TypedColumn { name: "Character_Value".into(), sql_type: SqlType::NVarChar { max: Some(64) }, nullable: false },
                ],
                rows: vec![vec![SqlValue::String(session.server_version.product.into())]],
            });
            res.return_status = Some(0);
            return Ok(res);
        }
        "sp_tables" => {
            let cat = engine.catalog.lock().unwrap();
            let tables = cat.list_tables_in_db(&session.current_db, None);
            let mut res = ExecResult::default();
            let rows = tables
                .into_iter()
                .map(|t| {
                    vec![
                        SqlValue::String(session.current_db.clone()),
                        SqlValue::String(t.schema),
                        SqlValue::String(t.name),
                        SqlValue::String("TABLE".into()),
                        SqlValue::Null,
                    ]
                })
                .collect();
            res.push_result_set(ResultSet {
                columns: vec![
                    TypedColumn { name: "TABLE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                    TypedColumn { name: "TABLE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                    TypedColumn { name: "TABLE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
                    TypedColumn { name: "TABLE_TYPE".into(), sql_type: SqlType::VarChar { max: Some(32) }, nullable: true },
                    TypedColumn { name: "REMARKS".into(), sql_type: SqlType::VarChar { max: Some(254) }, nullable: true },
                ],
                rows,
            });
            res.return_status = Some(0);
            return Ok(res);
        }
        _ => {}
    }
    }

    // 2. Look up user stored procedure in catalog (with synonym resolution)
    let (db, schema, name) = {
        let obj = cassql_sql_parser::ObjectName::from_parts(parts);
        let cat = engine.catalog.lock().unwrap();
        resolve_object_with_synonym(&cat, &session.current_db, &obj)
    };

    // `#p` só existe na sessão que a criou
    let proc_meta = if name.starts_with('#') {
        session.temp_procs.get(&name.to_ascii_lowercase()).cloned()
    } else {
        let cat = engine.catalog.lock().unwrap();
        cat.get_procedure_in_db(&db, &schema, &name).cloned()
    }
    .ok_or_else(|| CasError::Sql {
        number: 2812,
        message: format!("Could not find stored procedure '{}'.", proc_name),
    })?;

    crate::sec::check_exec_proc(engine, session, &proc_meta)?; // SEC: permissao EXECUTE
    if udt_rpc {
        for (index, ((name, _, _), wire)) in params.iter().zip(types).enumerate() {
            let SqlType::ClrUdt(wire) = wire else { continue };
            let Some(param) = (match name {
                Some(name) => proc_meta.params.iter().find(|param| param.name.eq_ignore_ascii_case(name)),
                None => proc_meta.params.get(index),
            }) else { continue };
            let declared = crate::clr::find_named_udt(engine, &proc_meta.database, &param.type_name);
            if let Some(declared) = declared {
                check_rpc_udt(&session.current_db, wire, &declared)?;
            } else {
                crate::clr::check_named_assignment(engine, &proc_meta.database, wire, &param.type_name)?;
            }
        }
    }
    // Passar valor a parâmetro de tabela pede EXECUTE no tipo. Confere aqui, antes de entrar no módulo, onde vale a cadeia de quem chama.
    for (idx, pdef) in proc_meta.params.iter().enumerate() {
        let provided = params.iter().find(|(n, _, _)| n.as_ref().is_some_and(|nm| nm.eq_ignore_ascii_case(&pdef.name)))
            .or_else(|| params.get(idx).filter(|(n, _, _)| n.is_none()));
        let table = match provided {
            Some((_, SqlValue::Bytes(_), _)) => true,
            Some((_, SqlValue::String(s), _)) => s.starts_with("\u{1}tvp:"),
            _ => false,
        };
        if !table { continue; }
        let type_name = pdef.type_name.replace(['[', ']'], "");
        let parts: Vec<&str> = type_name.split('.').collect();
        let (sch, nm) = if parts.len() >= 2 { (Some(parts[parts.len() - 2]), parts[parts.len() - 1]) } else { (None, parts[0]) };
        let ut = engine.catalog.lock().unwrap().find_user_type(&proc_meta.database, sch, nm).filter(|ut| ut.is_table_type).cloned();
        if let Some(ut) = ut { crate::sec::check_table_type(engine, session, &ut)?; }
    }
    // procedure temporária (`#p`) vive no tempdb e não encadeia propriedade com as tabelas do banco: o corpo roda com a permissão de
    // quem chama, como no SQL Server. A permanente encadeia, mesmo chamada de dentro de `#p` ou de SQL dinâmico. Sem isto, um login
    // com EXECUTE no schema criava `#p` e lia tabela sem SELECT (NEO3A r17)
    if proc_meta.name.starts_with('#') {
        return crate::sec::in_dynamic(engine, session, true, |s| exec_user_procedure(engine, s, &proc_meta, params));
    }
    crate::sec::in_module(engine, session, &proc_meta.database, &proc_meta.definition_sql, |s| exec_user_procedure(engine, s, &proc_meta, params))
}

/// CAT2: decodes the TVP row blob produced by `cassql-tds` (`TVP_MAGIC`; cells as text) into typed rows.
/// ponytail: cells that fail to convert to the table type column type become NULL.
fn decode_tvp_blob(b: &[u8], cols: &[cassql_catalog::ColumnMeta]) -> TvpBlob {
    let magic = b"\x01CASTVP\x01";
    let mut rows = Vec::new();
    let mut udts = HashMap::new();
    if !b.starts_with(magic) || b.len() < magic.len() + 2 {
        return (0, udts, rows);
    }
    let mut p = magic.len();
    let ncols = u16::from_le_bytes([b[p], b[p + 1]]) as usize;
    p += 2;
    while p + 3 <= b.len() && b[p] == 2 {
        let index = usize::from(u16::from_le_bytes([b[p + 1], b[p + 2]]));
        p += 3;
        let mut part = || {
            let len = usize::from(u16::from_le_bytes(b.get(p..p + 2)?.try_into().ok()?));
            let text = String::from_utf8_lossy(b.get(p + 2..p + 2 + len)?).into_owned();
            p += 2 + len;
            Some(text)
        };
        let (Some(database), Some(schema), Some(name)) = (part(), part(), part()) else { return (ncols, udts, rows) };
        udts.insert(index, cassql_types::ClrUdtType { database, schema, name, assembly_qualified_name: String::new(), maximum: -1, byte_ordered: false });
    }
    while p < b.len() && b[p] == 1 {
        p += 1;
        let mut row = Vec::with_capacity(ncols);
        for i in 0..ncols {
            if p + 5 > b.len() {
                return (ncols, udts, rows);
            }
            let flag = b[p];
            let len = u32::from_le_bytes([b[p + 1], b[p + 2], b[p + 3], b[p + 4]]) as usize;
            p += 5;
            if p + len > b.len() {
                return (ncols, udts, rows);
            }
            let cell = &b[p..p + len];
            p += len;
            row.push(if flag == 0 {
                SqlValue::Null
            } else if udts.contains_key(&i) {
                SqlValue::Bytes(cell.to_vec())
            } else {
                let text = String::from_utf8_lossy(cell).into_owned();
                let ty = cols.get(i).map(|c| parse_sql_type_str(&c.type_name)).unwrap_or(SqlType::NVarChar { max: None });
                implicit_convert(&SqlValue::String(text), &ty).unwrap_or(SqlValue::Null)
            });
        }
        rows.push(row);
    }
    (ncols, udts, rows)
}

/// Colunas enviadas, tipos CLR por posição e linhas.
type TvpBlob = (usize, HashMap<usize, cassql_types::ClrUdtType>, Vec<Vec<SqlValue>>);

fn tvp_rows(engine: &Engine, session: &SessionState, meta: &cassql_catalog::TableMeta, tables: &TableVariables,
    value: &SqlValue) -> CasResult<Vec<Vec<SqlValue>>> {
    let has_udt = meta.columns.iter().any(|col| col.clr_type.is_some());
    if has_udt { crate::clr::udt_local_only()?; }
    if let SqlValue::Bytes(bytes) = value {
        if has_udt && !bytes.starts_with(b"\x01CASTVP\x01") { return Err(crate::clr::udt_value_unavailable()); }
        let (ncols, mut udts, mut rows) = decode_tvp_blob(bytes, &meta.columns);
        if !has_udt && udts.is_empty() { return Ok(rows); }
        let mismatch = || CasError::Sql { number: 206, message: "Tipos CLR incompatíveis no parâmetro de tabela.".into() };
        // ncols == 0: TVP NULL, sem metadados.
        if ncols != 0 && (ncols != meta.columns.len() || rows.iter().any(|row| row.len() != ncols)) { return Err(mismatch()); }
        for (index, col) in meta.columns.iter().enumerate() {
            let wire = udts.remove(&index);
            let Some(declared) = &col.clr_type else {
                if wire.is_some() { return Err(mismatch()); }
                continue;
            };
            match wire {
                Some(wire) => check_rpc_udt(&session.current_db, &wire, declared)?,
                None if ncols != 0 => return Err(mismatch()),
                None => {}
            }
            let mut values: Vec<SqlValue> = rows.iter_mut().map(|row| std::mem::replace(&mut row[index], SqlValue::Null)).collect();
            crate::clr::coerce_udt_rows(engine, session, declared, &mut values)?;
            for (row, value) in rows.iter_mut().zip(values) { row[index] = value; }
        }
        if !udts.is_empty() { return Err(mismatch()); }
        return Ok(rows);
    }
    let source = if let SqlValue::String(name) = value {
        name.strip_prefix("\u{1}tvp:").and_then(|name| tables.get(&name.to_ascii_lowercase()))
    } else { None };
    let Some((source, rows)) = source else { return Ok(Vec::new()) };
    if has_udt || source.columns.iter().any(|col| col.clr_type.is_some()) {
        if source.columns.len() != meta.columns.len() || source.columns.iter().zip(&meta.columns).any(|(source, dest)| source.clr_type != dest.clr_type) {
            return Err(CasError::Sql { number: 206, message: "Tipos CLR incompatíveis no parâmetro de tabela.".into() });
        }
        for ty in meta.columns.iter().filter_map(|col| col.clr_type.as_ref()) { crate::clr::authorize_type(engine, session, ty)?; }
    }
    Ok(rows.clone())
}

pub(crate) fn exec_user_procedure(
    engine: &Engine,
    session: &mut SessionState,
    proc_meta: &ProcedureMeta,
    call_params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    if session.proc_depth >= MAX_PROC_DEPTH {
        return Err(CasError::Sql {
            number: 217,
            message: format!(
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit {}).",
                MAX_PROC_DEPTH
            ),
        });
    }

    // Bind procedure parameters into a fresh local scope
    let empty_row = RowContext::empty();
    let empty_ctes = CteMap::new();
    let mut local_vars: HashMap<String, SqlValue> = HashMap::new();
    let mut output_param_names: Vec<String> = Vec::new();

    // ADM: argumentos a mais / nome desconhecido (8144 / 8145).
    if call_params.len() > proc_meta.params.len() {
        return Err(CasError::Sql {
            number: 8144,
            message: format!(
                "Procedure or function {} has too many arguments specified.",
                proc_meta.name
            ),
        });
    }
    for (n, _, _) in call_params {
        if let Some(nm) = n {
            if !proc_meta.params.iter().any(|p| p.name.eq_ignore_ascii_case(nm)) {
                return Err(CasError::Sql {
                    number: 8145,
                    message: format!(
                        "{} is not a parameter for procedure {}.",
                        nm, proc_meta.name
                    ),
                });
            }
        }
    }

    type TvpRestoreEntry = (String, Option<(cassql_catalog::TableMeta, Vec<Vec<SqlValue>>)>);
    let mut tvp_restore: Vec<TvpRestoreEntry> = Vec::new(); // CAT2
    let mut staged_tvp = Vec::new();
    for (idx, pdef) in proc_meta.params.iter().enumerate() {
        let pkey = pdef.name.to_ascii_lowercase();
        // CAT2: parameter declared with a user-defined type: alias => base type; table type => TVP (READONLY table variable)
        let mut type_name = pdef.type_name.clone();
        let user_ty = {
            let cat = engine.catalog.lock().unwrap();
            let type_name = pdef.type_name.replace(['[', ']'], "");
            let parts: Vec<&str> = type_name.split('.').collect();
            let (sch, nm) = if parts.len() >= 2 { (Some(parts[parts.len() - 2]), parts[parts.len() - 1]) } else { (None, parts[0]) };
            cat.find_user_type(&proc_meta.database, sch, nm).cloned()
        };
        let clr_type = user_ty.as_ref().and_then(cassql_catalog::UserTypeMeta::clr_type);
        if let Some(ut) = user_ty {
            if ut.is_table_type {
                let provided = call_params
                    .iter()
                    .find(|(n, _, _)| n.as_ref().map(|nm| nm.eq_ignore_ascii_case(&pdef.name)).unwrap_or(false))
                    .or_else(|| call_params.get(idx).filter(|(n, _, _)| n.is_none()));
                let meta = table_type_meta(&pdef.name, &ut);
                let value = provided.map_or(&SqlValue::Null, |(_, value, _)| value);
                let rows = tvp_rows(engine, session, &meta, &session.temp_tables, value)?;
                staged_tvp.push((pkey.clone(), (meta, rows)));
                local_vars.insert(pkey, SqlValue::Null);
                continue;
            }
            if clr_type.is_none() { type_name = ut.base_type.clone(); }
        }
        let ptype = parse_sql_type_str(&type_name);
        if pdef.is_output {
            output_param_names.push(pdef.name.clone());
        }

        // Find matching named argument or positional argument
        let provided = call_params
            .iter()
            .find(|(n, _, _)| {
                n.as_ref()
                    .map(|nm| nm.eq_ignore_ascii_case(&pdef.name))
                    .unwrap_or(false)
            })
            .or_else(|| {
                call_params
                    .get(idx)
                    .filter(|(n, _, _)| n.is_none())
            })
            // RT2: argumento DEFAULT (`EXEC p 1, DEFAULT` / `@b = DEFAULT`) usa o default declarado.
            .filter(|(_, v, _)| !matches!(v, SqlValue::String(s) if s == DEFAULT_ARG_MARK));

        let val = if let Some((_, v, _)) = provided {
            if v.is_null() {
                SqlValue::Null
            } else {
                match implicit_convert(v, &ptype) {
                    Ok(value) => value,
                    Err(CasError::Sql { number: 8114, message }) if !cassql_core::det::is_active() => {
                        return Err(CasError::ProcedureParameterConversion(message));
                    }
                    Err(_) => v.clone(),
                }
            }
        } else if let Some(ref def_sql) = pdef.default_sql {
            let parsed = parse_sql(&format!("SELECT {}", def_sql))?;
            if let Some(Statement::Query(q)) = parsed.into_iter().next() {
                if let cassql_sql_parser::SetExpr::Select(sel) = q.body {
                    if let Some(cassql_sql_parser::SelectItem::Expr { expr, .. }) =
                        sel.projection.into_iter().next()
                    {
                        let dv = eval_expr(engine, session, &expr, &empty_row, &empty_ctes, None)?;
                        if dv.is_null() {
                            SqlValue::Null
                        } else {
                            implicit_convert(&dv, &ptype).unwrap_or(dv)
                        }
                    } else {
                        SqlValue::Null
                    }
                } else {
                    SqlValue::Null
                }
            } else {
                SqlValue::Null
            }
        } else {
            return Err(CasError::Sql {
                number: 201,
                message: format!(
                    "Procedure or function '{}' expects parameter '{}', which was not supplied.",
                    proc_meta.name, pdef.name
                ),
            });
        };

        let val = if let Some(ty) = clr_type {
            let val = crate::clr::coerce_udt(engine, session, &ty, val)?;
            note_clr_type(&mut local_vars, &pdef.name, &ty)?;
            val
        } else {
            note_var_type(&mut local_vars, &pdef.name, &ptype);
            val
        };

        local_vars.insert(pkey, val);
    }

    if proc_meta.external.is_some() {
        let values = proc_meta.params.iter().map(|param| local_vars.remove(&param.name.to_ascii_lowercase()).unwrap_or(SqlValue::Null)).collect();
        session.proc_depth += 1;
        session.proc_stack.push((proc_meta.object_id, proc_meta.name.clone()));
        let set_scope = session.set_scope_save();
        let started_trancount = session.trancount;
        let result = crate::clr::procedure(engine, session, proc_meta, values);
        session.set_scope_end(engine, set_scope, result.is_err());
        session.proc_stack.pop();
        session.proc_depth -= 1;
        let mut out = result?;
        note_output_positions(&mut out, proc_meta, call_params);
        if session.trancount != started_trancount {
            session.partial_out = Some(out);
            return Err(CasError::Sql { number: 266, message: format!("Transaction count after EXECUTE indicates a mismatching number of BEGIN and COMMIT statements. Previous count = {started_trancount}, current count = {}.", session.trancount) });
        }
        return Ok(out);
    }
    let body_preprocessed = preprocess_sql_with_catalog(engine, session, &proc_meta.body_sql);
    // RT: linha dentro da procedure e relativa ao CREATE PROC (linhas do cabecalho + linha no corpo).
    let line_base = {
        let def = proc_meta.definition_sql.trim_end();
        let body = proc_meta.body_sql.trim();
        match def.rfind(body) {
            Some(p) if !body.is_empty() => def[..p].matches('\n').count(),
            _ => 0,
        }
    };
    let body_stmts = cassql_sql_parser::parse_sql_lined(&body_preprocessed, line_base)?;
    for (name, table) in staged_tvp {
        let previous = session.temp_tables.insert(name.clone(), table);
        tvp_restore.push((name, previous));
    }
    let saved_line = session.cur_line;

    // Swap variable scope & increment nesting depth
    let saved_vars = std::mem::replace(&mut session.variables, local_vars);
    session.proc_depth += 1;
    session
        .proc_stack
        .push((proc_meta.object_id, proc_meta.name.clone()));

    let mut out = ExecResult::default();
    let set_scope = session.set_scope_save(); // RT2
    session.temp_state.scopes.push(HashMap::new());
    let exec_res = exec_statements(engine, session, &body_stmts, Some(&proc_meta.body_sql), &mut out);
    session.set_scope_end(engine, set_scope, exec_res.is_err()); // RT2
    session.leave_temp_scope();

    if exec_res.is_err() && session.err_proc.is_none() {
        // RT: erro nasce nesta procedure: fixa nome e linha (relativa ao CREATE PROC).
        session.err_proc = Some(proc_meta.name.clone());
        session.err_line = Some(session.cur_line);
    }
    if exec_res.is_ok() {
        session.cur_line = saved_line;
    }
    session.proc_stack.pop();
    session.proc_depth -= 1;
    for (k, prev) in tvp_restore {
        match prev {
            Some(p) => {
                session.temp_tables.insert(k, p);
            }
            None => {
                session.temp_tables.remove(&k);
            }
        }
    }
    let proc_final_vars = std::mem::replace(&mut session.variables, saved_vars);

    if let Err(e) = exec_res {
        // RT: o que o procedimento ja produziu antes do erro segue para o chamador.
        crate::absorb_partial(session, &mut out);
        let prev = session.partial_out.take();
        let mut acc = prev.unwrap_or_default();
        merge_exec_result(&mut acc, out);
        session.partial_out = Some(acc);
        return Err(e);
    }
    let flow = exec_res?;
    if out.return_status.is_none() {
        out.return_status = match flow {
            FlowControl::Return(Some(v)) => Some(v.to_i64().unwrap_or(0) as i32),
            _ => Some(0),
        };
    }

    // Collect OUTPUT parameter values
    for pname in output_param_names {
        let pkey = pname.to_ascii_lowercase();
        let val = proc_final_vars
            .get(&pkey)
            .cloned()
            .unwrap_or(SqlValue::Null);
        if let Some(ty) = clr_var_type(&proc_final_vars, &pname) {
            out.output_types.insert(pkey, SqlType::ClrUdt(Box::new(ty)));
        }
        out.output_params.push((pname, val));
    }
    note_output_positions(&mut out, proc_meta, call_params);

    Ok(out)
}

fn note_output_positions(out: &mut ExecResult, meta: &ProcedureMeta, params: &[(Option<String>, SqlValue, bool)]) {
    out.output_positions = out.output_params.iter().map(|(name, _)| {
        let index = meta.params.iter().position(|param| param.name.eq_ignore_ascii_case(name))?;
        argument_position(params, index, name)
    }).collect();
}

// ============================================================================
// Built-in System Stored Procedures
// ============================================================================

/// Variaveis guardam so o valor; o tipo declarado fica no mesmo mapa (assim acompanha as trocas de escopo):
/// `type:@nome` so para `json`/`vector`, que o valor nao revela, e `decl:@nome` para toda variavel.
pub(crate) fn note_var_type(vars: &mut HashMap<String, SqlValue>, name: &str, ty: &SqlType) {
    vars.remove(&format!("udt:{}", name.to_ascii_lowercase()));
    vars.insert(format!("decl:{}", name.to_ascii_lowercase()), SqlValue::String(crate::eval::sql_type_to_string(ty)));
    let key = format!("type:{}", name.to_ascii_lowercase());
    if matches!(ty, SqlType::Json | SqlType::Vector { .. }) {
        vars.insert(key, SqlValue::String(crate::eval::sql_type_to_string(ty)));
    } else {
        vars.remove(&key);
    }
}

/// `param:@nome`: tipo numérico do parâmetro de função, só para a divisão. O `decl:` mudaria também o `SET` do parâmetro.
fn note_param_type(vars: &mut HashMap<String, SqlValue>, name: &str, ty: &SqlType) {
    if !cassql_core::det::is_active() && crate::eval::exact_sql_type(ty).is_some() {
        vars.insert(format!("param:{}", name.to_ascii_lowercase()), SqlValue::String(crate::eval::sql_type_to_string(ty)));
    }
}

/// Tipo da variável ou do parâmetro num lado de divisão.
pub(crate) fn operand_var_type(vars: &HashMap<String, SqlValue>, name: &str) -> Option<SqlType> {
    exact_var_type(vars, name).or_else(|| match vars.get(&format!("param:{}", name.to_ascii_lowercase())) {
        Some(SqlValue::String(t)) => Some(parse_sql_type_str(t)),
        _ => None,
    })
}

pub(crate) fn note_clr_type(vars: &mut HashMap<String, SqlValue>, name: &str, ty: &cassql_types::ClrUdtType) -> CasResult<()> {
    let name = name.to_ascii_lowercase();
    vars.remove(&format!("decl:{name}"));
    vars.remove(&format!("type:{name}"));
    vars.insert(format!("udt:{name}"), SqlValue::String(serde_json::to_string(ty)?));
    Ok(())
}

pub(crate) fn clr_var_type(vars: &HashMap<String, SqlValue>, name: &str) -> Option<cassql_types::ClrUdtType> {
    let SqlValue::String(ty) = vars.get(&format!("udt:{}", name.to_ascii_lowercase()))? else { return None };
    serde_json::from_str(ty).ok()
}

fn coerce_unicode_assignment(vars: &HashMap<String, SqlValue>, key: &str, value: SqlValue) -> CasResult<SqlValue> {
    if value.is_null() || cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() { return Ok(value); }
    let Some(SqlValue::String(ty)) = vars.get(&format!("decl:{key}")) else { return Ok(value) };
    if let Some(max) = ty.strip_prefix("nvarchar(").and_then(|n| n.strip_suffix(')')).and_then(|n| n.parse().ok()) {
        if matches!(&value, SqlValue::String(s) if s.len() <= max) { return Ok(value); }
        return implicit_convert(&value, &SqlType::NVarChar { max: Some(max) });
    }
    if let Some(len) = ty.strip_prefix("nchar(").and_then(|n| n.strip_suffix(')')).and_then(|n| n.parse().ok()) {
        return implicit_convert(&value, &SqlType::NChar { len });
    }
    let target = match exact_var_type(vars, key) {
        Some(SqlType::SqlVariant) | None => return Ok(value),
        Some(target) => target,
    };
    if matches!((&value, &target), (SqlValue::DateTime(_), SqlType::Int)) {
        return Err(CasError::Sql {
            number: 257,
            message: "Implicit conversion from data type datetime to int is not allowed. Use the CONVERT function to run this query.".into(),
        });
    }
    implicit_convert(&crate::eval::check_native_type(ty, value)?, &target)
}

pub(crate) fn coerce_var_assignment(engine: &Engine, session: &SessionState, key: &str, value: SqlValue) -> CasResult<SqlValue> {
    if value.is_null() || cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() { return Ok(value); }
    // O inteiro que já é do tipo declarado não muda na conversão.
    if let (SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_), Some(SqlValue::String(ty))) =
        (&value, session.variables.get(&format!("decl:{key}"))) {
        if matches!((&value, ty.as_str()), (SqlValue::I8(_), "tinyint") | (SqlValue::I16(_), "smallint") | (SqlValue::I32(_), "int") | (SqlValue::I64(_), "bigint")) {
            return Ok(value);
        }
    }
    if let Some(ty) = clr_var_type(&session.variables, key) {
        crate::clr::coerce_udt(engine, session, &ty, value)
    } else if let Some(ty @ (SqlType::Char { .. } | SqlType::VarChar { .. })) = exact_var_type(&session.variables, key) {
        crate::eval::convert_in_db(engine, session, &value, &ty, None)
    } else {
        coerce_unicode_assignment(&session.variables, key, value)
    }
}

pub(super) fn check_binary_var_assignment(session: &SessionState, key: &str, source: impl FnOnce() -> crate::eval::UnicodeText) -> CasResult<()> {
    if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() { return Ok(()); }
    if let Some(SqlValue::String(ty)) = session.variables.get(&format!("decl:{key}")) {
        if !["binary", "varbinary", "image"].iter().any(|binary| ty.starts_with(binary)) { return Ok(()); }
    }
    let target = match exact_var_type(&session.variables, key) {
        Some(SqlType::Binary { .. }) => "binary",
        Some(SqlType::VarBinary { .. }) => "varbinary",
        _ => return Ok(()),
    };
    if source() != crate::eval::UnicodeText::None {
        return Err(CasError::Sql { number: 257, message: format!(
            "Implicit conversion from data type nvarchar to {target} is not allowed. Use the CONVERT function to run this query.") });
    }
    Ok(())
}

pub(super) fn check_clr_variable_assignment(session: &SessionState, name: &str, source: &cassql_types::ClrUdtType) -> CasResult<()> {
    if let Some(target) = clr_var_type(&session.variables, name) {
        crate::eval::check_clr_assignment(source, &target.name, Some(&target), false)?;
    } else if let Some(SqlValue::String(target)) = session.variables.get(&format!("decl:{}", name.to_ascii_lowercase())) {
        crate::eval::check_clr_assignment(source, target, None, false)?;
    } else if let Some(target) = declared_var_type(&session.variables, name) {
        crate::eval::check_clr_assignment(source, &crate::eval::sql_type_to_string(&target), None, false)?;
    } else {
        return Err(CasError::Sql { number: 137, message: format!("Must declare the scalar variable \"{name}\".") });
    }
    Ok(())
}

pub(crate) fn declared_var_type(vars: &HashMap<String, SqlValue>, name: &str) -> Option<SqlType> {
    match vars.get(&format!("type:{}", name.to_ascii_lowercase())) {
        Some(SqlValue::String(t)) => Some(parse_sql_type_str(t)),
        _ => clr_var_type(vars, name).map(|ty| SqlType::ClrUdt(Box::new(ty))),
    }
}

/// Tipo exato do DECLARE, para quem não pode deduzi-lo do valor (variável ainda NULL).
pub(crate) fn exact_var_type(vars: &HashMap<String, SqlValue>, name: &str) -> Option<SqlType> {
    match vars.get(&format!("decl:{}", name.to_ascii_lowercase())) {
        Some(SqlValue::String(t)) => Some(parse_sql_type_str(t)),
        _ => declared_var_type(vars, name),
    }
}

fn parse_param_decl_list(decl: &str, engine: &Engine, db: &str) -> Vec<(String, SqlType, bool)> {
    let mut out = Vec::new();
    if decl.trim().is_empty() {
        return out;
    }
    // Split on top-level commas (respecting parentheses like DECIMAL(10, 2))
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, ch) in decl.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                parts.push(decl[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = decl[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }

    for part in parts {
        let tokens: Vec<&str> = part.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        let name = tokens[0].to_string();
        let is_output = tokens
            .iter()
            .any(|t| t.eq_ignore_ascii_case("OUTPUT") || t.eq_ignore_ascii_case("OUT"));
        let type_tokens: Vec<&str> = tokens[1..]
            .iter()
            .copied()
            .take_while(|t| {
                !t.eq_ignore_ascii_case("OUTPUT")
                    && !t.eq_ignore_ascii_case("OUT")
                    && !t.eq_ignore_ascii_case("READONLY")
                    && *t != "="
            })
            .collect();
        let ty = if type_tokens.is_empty() {
            SqlType::NVarChar { max: None }
        } else {
            let raw = type_tokens.join(" ");
            crate::clr::find_named_udt(engine, db, &raw).map_or_else(|| parse_sql_type_str(&raw), |ty| SqlType::ClrUdt(Box::new(ty)))
        };
        out.push((name, ty, is_output));
    }
    out
}

pub type ScalarRpcArg = (String, SqlType, SqlValue);

fn invalid_scalar_rpc() -> CasError {
    CasError::Sql { number: 40510, message: "Parâmetros escalares de entrada inválidos para sp_executesql no modo Raft.".into() }
}

fn scalar_rpc_type(text: &str) -> Option<SqlType> {
    let (name, size) = match text.split_once('(') {
        Some((name, size)) => (name.trim_end(), Some(size.strip_suffix(')')?.trim())),
        None => (text, None),
    };
    let name = name.to_ascii_lowercase();
    Some(match (name.as_str(), size) {
        ("bit", None) => SqlType::Bit,
        ("tinyint", None) => SqlType::TinyInt,
        ("smallint", None) => SqlType::SmallInt,
        ("int" | "integer", None) => SqlType::Int,
        ("bigint", None) => SqlType::BigInt,
        ("uniqueidentifier", None) => SqlType::UniqueIdentifier,
        ("real", None) => SqlType::Real,
        ("float", None | Some("53")) => SqlType::Float { n: 53 },
        ("varchar" | "nvarchar", Some(size)) => {
            let unicode = name == "nvarchar";
            let max = if size.eq_ignore_ascii_case("max") { None } else {
                Some(size.parse::<usize>().ok().filter(|n| (1..=if unicode { 4000 } else { 8000 }).contains(n))?)
            };
            if unicode { SqlType::NVarChar { max } } else { SqlType::VarChar { max } }
        }
        ("decimal" | "numeric" | "dec", size) => {
            let size = size.unwrap_or("18");
            let (p, s) = size.split_once(',').unwrap_or((size, "0"));
            let precision = p.trim().parse().ok().filter(|p| (1..=38).contains(p))?;
            let scale = s.trim().parse().ok().filter(|s| *s <= precision)?;
            if name == "numeric" { SqlType::Numeric { precision, scale } } else { SqlType::Decimal { precision, scale } }
        }
        ("datetime2" | "datetimeoffset", size) => {
            let scale = size.unwrap_or("7").parse().ok().filter(|s| *s <= 7)?;
            if name == "datetime2" { SqlType::DateTime2 { scale } } else { SqlType::DateTimeOffset { scale } }
        }
        _ => return None,
    })
}

fn scalar_rpc_value(declared: &SqlType, wire: &SqlType, value: &SqlValue) -> bool {
    use SqlType as T;
    use SqlValue as V;
    const DAY: i64 = cassql_types::datetime::TICKS_PER_DAY;
    const MIN: i64 = -719_162 * DAY;
    const END: i64 = (3_652_058 - 719_162 + 1) * DAY;
    let string_fits = |max: Option<usize>, len| max.is_none_or(|max| len <= max);
    let valid_ticks = |ticks, scale: u8| (MIN..END).contains(&ticks) && ticks % 10_i64.pow(u32::from(7 - scale)) == 0;
    match (declared, wire, value) {
        (T::VarChar { max: a }, T::VarChar { max: b }, V::String(value)) => {
            let len = value.chars().count();
            string_fits(*a, len) && string_fits(*b, len)
        }
        (T::NVarChar { max: a }, T::NVarChar { max: b }, V::String(value)) => {
            let len = value.encode_utf16().count();
            string_fits(*a, len) && string_fits(*b, len)
        }
        (T::VarChar { .. }, T::VarChar { .. }, V::Null) | (T::NVarChar { .. }, T::NVarChar { .. }, V::Null) => true,
        (T::Decimal { precision: a, scale: s } | T::Numeric { precision: a, scale: s },
         T::Decimal { precision: b, scale: t } | T::Numeric { precision: b, scale: t }, value) if s == t => {
            match value {
                V::Null => true,
                V::Decimal { value, scale } if scale == s => {
                    cassql_types::decimal::pow10_u128((*a).min(*b)).is_some_and(|limit| value.unsigned_abs() < limit)
                }
                _ => false,
            }
        }
        (a, b, _) if a != b => false,
        (T::Bit | T::TinyInt | T::SmallInt | T::Int | T::BigInt | T::UniqueIdentifier | T::Real
            | T::Float { n: 53 } | T::DateTime2 { .. } | T::DateTimeOffset { .. }, _, V::Null) => true,
        (T::Bit, _, V::Bool(_)) | (T::TinyInt, _, V::I8(_)) | (T::SmallInt, _, V::I16(_))
        | (T::Int, _, V::I32(_)) | (T::BigInt, _, V::I64(_)) | (T::UniqueIdentifier, _, V::Guid(_)) => true,
        (T::DateTime2 { scale }, _, V::DateTime(ticks)) => valid_ticks(*ticks, *scale),
        (T::DateTimeOffset { scale }, _, V::DateTimeOffset(utc, offset)) => {
            valid_ticks(*utc, *scale) && offset.unsigned_abs() <= 14 * 3600 && offset % 60 == 0
                && (MIN..END).contains(&(*utc + i64::from(*offset) * cassql_types::datetime::TICKS_PER_SECOND))
        }
        (T::Real, _, V::F32(value)) => value.is_finite(),
        (T::Float { n: 53 }, _, V::F64(value)) => value.is_finite(),
        _ => false,
    }
}

/// Analisa as declarações do RPC Raft sem vincular valores.
pub fn scalar_rpc_declarations(declarations: &str) -> CasResult<Vec<(String, SqlType)>> {
    let declarations = declarations.trim();
    if declarations.is_empty() {
        return Ok(Vec::new());
    }
    if declarations.ends_with(',') {
        return Err(invalid_scalar_rpc());
    }
    // Vírgulas dentro de DECIMAL/NUMERIC fazem parte da declaração do tipo.
    let mut depth = 0;
    let parts = declarations.split(|ch| match ch {
        '(' => { depth += 1; false }
        ')' => { depth -= 1; false }
        ',' => depth == 0,
        _ => false,
    });
    let mut decls = Vec::new();
    let mut names = std::collections::HashSet::new();
    for part in parts {
        let (name, ty) = part.trim().split_once(char::is_whitespace).ok_or_else(invalid_scalar_rpc)?;
        let ident = name.strip_prefix('@').ok_or_else(invalid_scalar_rpc)?;
        if !ident.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
            || !ident.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || name.len() >= 128
        {
            return Err(invalid_scalar_rpc());
        }
        let name = name.to_ascii_lowercase();
        let ty = scalar_rpc_type(ty.trim()).ok_or_else(invalid_scalar_rpc)?;
        if !names.insert(name.clone()) {
            return Err(invalid_scalar_rpc());
        }
        decls.push((name, ty));
    }
    Ok(decls)
}

/// Vinculação estrita de entradas escalares; não altera a semântica do RPC standalone.
pub fn bind_scalar_rpc(decls: &[(String, SqlType)], args: &[ScalarRpcArg], session: &mut SessionState) -> CasResult<()> {
    if args.len() != decls.len() {
        return Err(invalid_scalar_rpc());
    }
    let names: HashMap<_, _> = decls.iter().enumerate().map(|(index, (name, _))| (name.as_str(), index)).collect();
    let mut bound = vec![false; decls.len()];
    let mut named = false;
    let mut variables = HashMap::new();
    for (position, (name, wire, value)) in args.iter().enumerate() {
        let index = if name.is_empty() && !named {
            position
        } else {
            named = true;
            *names.get(name.to_ascii_lowercase().as_str()).ok_or_else(invalid_scalar_rpc)?
        };
        let (name, ty) = &decls[index];
        if bound[index] || !scalar_rpc_value(ty, wire, value) {
            return Err(invalid_scalar_rpc());
        }
        bound[index] = true;
        variables.insert(name.clone(), value.clone());
        variables.insert(format!("type:{name}"), SqlValue::String(crate::eval::sql_type_to_string(ty)));
    }
    session.variables.extend(variables);
    Ok(())
}

/// Executa a instrução já validada, sem registrar SQL ou valores em diagnósticos.
pub fn execute_scalar_rpc(engine: &Engine, session: &mut SessionState, stmt: &Statement) -> CasResult<ExecResult> {
    execute_raft_statement(engine, session, stmt, None)
}

pub fn execute_raft_statement(engine: &Engine, session: &mut SessionState, stmt: &Statement, sql: Option<&str>) -> CasResult<ExecResult> {
    cassql_types::datetime::set_session_dateformat(&session.date_format);
    let mut result = ExecResult::default();
    if let (Some(sql), Statement::Block(batch)) = (sql, stmt) {
        for stmt in batch {
            exec_single_statement(engine, session, stmt, Some(sql), &mut result)?;
        }
    } else {
        exec_statements(engine, session, std::slice::from_ref(stmt), sql, &mut result)?;
    }
    engine.wal.lock().unwrap().ensure_ready()?;
    Ok(result)
}

pub fn execute_raft_read(engine: &Engine, session: &mut SessionState, batch: &[Statement]) -> CasResult<ExecResult> {
    if let Some(name) = crate::find_dup_declare(batch, &mut Default::default()) {
        return Err(CasError::Sql { number: 134, message: format!("Variável '{name}' declarada mais de uma vez no lote.") });
    }
    session.partial_out = None;
    session.results = 0;
    cassql_types::datetime::set_session_dateformat(&session.date_format);
    let mut out = ExecResult::default();
    for (position, stmt) in batch.iter().enumerate() {
        let executed = (|| {
            crate::ensure_not_interrupted(engine, session)?;
            match stmt {
                Statement::Use { database } if session.current_txn.is_none() => {
                    let canonical = use_raft_database(engine, session, database)?;
                    engine.diag.update_session_database(i32::from(session.session_id), &canonical);
                    session.current_db = canonical.clone();
                    out.db_changed_to = Some(canonical);
                }
                Statement::Use { .. } => {
                    return Err(CasError::Sql { number: 40510, message: "Opção de sessão incompatível com transação Raft aberta.".into() });
                }
                Statement::SetOption(SetOption::OnOff { option, .. }) if session.current_txn.is_some() && option.eq_ignore_ascii_case("XACT_ABORT") => {
                    return Err(CasError::Sql { number: 40510, message: "SET XACT_ABORT é incompatível com transação Raft aberta.".into() });
                }
                Statement::SetOption(SetOption::TransactionIsolationLevel(_)) => {}
                _ => {
                    authorize_raft_database(engine, session, &session.current_db)?;
                    exec_single_statement(engine, session, stmt, None, &mut out)?;
                }
            }
            crate::ensure_not_interrupted(engine, session)
        })();
        if let Err(error) = executed {
            session.last_error = crate::classify_error(&error).0;
            if position + 1 < batch.len() && !matches!(error, CasError::Sql { number: 976, .. }) && crate::statement_error_continues(session, &error) {
                crate::record_stmt_error(session, &mut out, &error, false);
            } else {
                session.partial_out = Some(out);
                return Err(error);
            }
        } else {
            session.last_error = 0;
        }
    }
    Ok(out)
}

/// Restringe DML Raft a tabelas base, sem lógica implícita fora do subconjunto.
pub fn validate_raft_dml(engine: &Engine, stmt: &Statement) -> CasResult<()> {
    validate_raft_dml_in_database(engine, stmt, "master")
}

pub fn use_raft_database(engine: &Engine, session: &mut SessionState, database: &str) -> CasResult<String> {
    let stmt = Statement::Use { database: database.to_owned() };
    crate::sec::check_stmt(engine, session, &stmt)?;
    crate::check_database_open(engine, session, database, false)?;
    engine.catalog.lock().unwrap().get_database(database).map(|db| db.name.clone())
        .ok_or_else(|| CasError::Sql { number: 911, message: "Banco Raft não encontrado.".into() })
}

pub fn authorize_raft_database(engine: &Engine, session: &SessionState, database: &str) -> CasResult<()> {
    crate::check_database_open(engine, session, database, false)?;
    if !engine.catalog.lock().unwrap().database_exists(database) {
        return Err(CasError::Sql { number: 911, message: "Banco Raft não encontrado.".into() });
    }
    engine.auth.check_db_access(&crate::sec::caller(engine, session), database)
}

pub fn authorize_raft_database_ddl(engine: &Engine, session: &SessionState, stmt: &Statement) -> CasResult<()> {
    crate::sec::check_stmt(engine, session, stmt)
}

pub fn validate_raft_dml_in_database(engine: &Engine, stmt: &Statement, database: &str) -> CasResult<()> {
    let target = match stmt {
        Statement::Insert { table, .. } => table,
        Statement::Update { target, .. } | Statement::Delete { target, .. } => target,
        _ => return Ok(()),
    };
    let cat = engine.catalog.lock().unwrap();
    let name = target.name();
    let database = target.database().unwrap_or(database);
    let Some(meta) = cat.get_table_in_db(database, "dbo", name) else {
        return Err(CasError::Sql { number: 208, message: "Tabela base não encontrada no catálogo Raft.".into() });
    };
    if meta.queue.is_some() || meta.internal {
        return Err(CasError::Sql { number: 40510, message: "DML direto em armazenamento interno do Raft não é permitido.".into() });
    }
    if cassql_core::det::is_raft_sql_v3() && meta.ledger.is_none() {
        if meta.partition_map.is_some() || !cat.list_triggers_for_table(database, "dbo", name).is_empty()
            || meta.columns.iter().any(|column| column.computed_expr.is_some() || column.has_user_type()
                || !matches!(parse_sql_type_str(&column.type_name), SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Bit
                    | SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Money | SqlType::SmallMoney | SqlType::Float { .. } | SqlType::Real | SqlType::Char { .. } | SqlType::VarChar { .. }
                    | SqlType::NChar { .. } | SqlType::NVarChar { .. } | SqlType::Binary { .. } | SqlType::VarBinary { .. }
                    | SqlType::Date | SqlType::Time { .. } | SqlType::DateTime | SqlType::DateTime2 { .. } | SqlType::SmallDateTime
                    | SqlType::DateTimeOffset { .. } | SqlType::UniqueIdentifier)) {
            return Err(CasError::Sql { number: 40510, message: "Tabela fora do subconjunto DML Raft V3.".into() });
        }
        return Ok(());
    }
    let ledger = cassql_core::det::is_raft_sql_v2() && meta.ledger.is_some();
    let type_allowed = |column: &cassql_catalog::ColumnMeta| matches!(parse_sql_type_str(&column.type_name),
        SqlType::Int | SqlType::BigInt | SqlType::Bit | SqlType::UniqueIdentifier
            | SqlType::DateTime | SqlType::DateTime2 { .. } | SqlType::DateTimeOffset { .. })
        || ledger && matches!(parse_sql_type_str(&column.type_name), SqlType::NVarChar { .. } | SqlType::VarChar { .. } | SqlType::VarBinary { .. } | SqlType::Decimal { .. });
    if meta.columns.iter().any(|column| !type_allowed(column) || column.is_identity || column.computed_expr.is_some())
        || meta.constraints.iter().any(|constraint| match &constraint.kind {
            ConstraintKind::Default { .. } => false,
            ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } if ledger => false,
            ConstraintKind::PrimaryKey { columns, .. } => meta.partition_map.as_ref().is_none_or(|map| {
                !matches!(columns.as_slice(), [key] if key.eq_ignore_ascii_case(&map.key_column))
            }),
            _ => true,
        })
        || !cat.list_triggers_for_table(database, "dbo", name).is_empty()
        || cat.list_tables_in_db(database, None).iter().any(|table| table.constraints.iter().any(|constraint| {
            matches!(&constraint.kind, ConstraintKind::ForeignKey { ref_table, ref_schema, .. }
                if ref_schema.eq_ignore_ascii_case("dbo") && ref_table.eq_ignore_ascii_case(name))
        }))
    {
        return Err(CasError::Sql { number: 40510, message: "Tabela fora do subconjunto DML Raft.".into() });
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn rpc_raft_rejeita_vinculacao_invalida() {
    let a = ("@a".into(), SqlType::Int, SqlValue::I32(1));
    let b = ("@b".into(), SqlType::Int, SqlValue::Null);
    let bind = |decl, args: &[ScalarRpcArg]| {
        let decls = scalar_rpc_declarations(decl)?;
        bind_scalar_rpc(&decls, args, &mut SessionState::default())
    };
    let rejects = |decl, args: &[ScalarRpcArg]| {
        assert!(matches!(bind(decl, args), Err(CasError::Sql { number: 40510, .. })));
    };
    rejects("@a int, @b int", std::slice::from_ref(&a));
    rejects("@a int", &[a.clone(), b.clone()]);
    rejects("@a int, @b int", &[a.clone(), a.clone()]);
    rejects("@a int, @A int", &[a.clone(), b.clone()]);
    rejects("@a int, @c int", &[a.clone(), b]);
    rejects("@a int OUTPUT", std::slice::from_ref(&a));
    rejects("@a dbo.t READONLY", std::slice::from_ref(&a));
    rejects("@@SPID int", std::slice::from_ref(&a));
    rejects("@a bigint", std::slice::from_ref(&a));
    rejects("@a float", &[("@a".into(), SqlType::Float { n: 53 }, SqlValue::F64(f64::NAN))]);
    assert!(bind("@a int", &[a]).is_ok());
}

type TableVariables = HashMap<String, (cassql_catalog::TableMeta, Vec<Vec<SqlValue>>)>;

fn with_dynamic_variables<T>(
    session: &mut SessionState, run: impl FnOnce(&mut SessionState, &TableVariables) -> CasResult<T>,
) -> CasResult<T> {
    let mut caller_vars = std::mem::take(&mut session.variables);
    let is_cursor = |key: &str| matches!(key, "@@fetch_status" | "@@cursor_rows");
    session.variables.extend(caller_vars.iter().filter(|(k, _)| k.starts_with("set:") || is_cursor(k))
        .map(|(k, v)| (k.clone(), v.clone())));
    let caller_tables = session.temp_tables.extract_if(|name, _| name.starts_with('@')).collect();
    let result = run(session, &caller_tables);
    caller_vars.retain(|k, _| !is_cursor(k));
    caller_vars.extend(session.variables.extract_if(|k, _| is_cursor(k)));
    session.variables = caller_vars;
    session.temp_tables.retain(|name, _| !name.starts_with('@'));
    session.temp_tables.extend(caller_tables);
    result
}

pub(super) fn exec_sp_executesql(
    engine: &Engine,
    session: &mut SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    exec_sp_executesql_typed(engine, session, params, &[])
}

fn check_rpc_udt(db: &str, wire: &cassql_types::ClrUdtType, declared: &cassql_types::ClrUdtType) -> CasResult<()> {
    let db = if wire.database.is_empty() { db } else { &wire.database };
    let schema = if wire.schema.is_empty() { "dbo" } else { &wire.schema };
    if !declared.database.eq_ignore_ascii_case(db) || !declared.schema.eq_ignore_ascii_case(schema)
        || !declared.name.eq_ignore_ascii_case(&wire.name) {
        return Err(CasError::Sql { number: 206, message: "O tipo CLR do parâmetro RPC não corresponde ao tipo declarado.".into() });
    }
    Ok(())
}

/// As declarações de `sp_executesql`: o argumento `@params`, em qualquer posição, ou o segundo.
fn dynamic_declarations(params: &[(Option<String>, SqlValue, bool)]) -> String {
    params.iter().find(|(name, _, _)| name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("@params"))).or_else(|| params.get(1))
        .map(|(_, value, _)| value.to_string_repr()).unwrap_or_default()
}

/// Posição, na chamada, do parâmetro declarado em `index`: o argumento com o nome dele ou o que veio sem nome no lugar dele.
fn argument_position(params: &[(Option<String>, SqlValue, bool)], index: usize, name: &str) -> Option<usize> {
    params.iter().position(|(given, _, _)| given.as_deref().is_some_and(|given| given.eq_ignore_ascii_case(name)))
        .or_else(|| params.get(index).filter(|(given, _, _)| given.is_none()).map(|_| index))
}

/// O texto que `sp_executesql` executa: o argumento com o nome dele, em qualquer posição, ou o primeiro.
pub fn dynamic_statement(params: &[(Option<String>, SqlValue, bool)]) -> Option<&SqlValue> {
    params.iter().find(|(name, _, _)| name.as_deref().is_some_and(is_statement_argument)).or_else(|| params.first()).map(|(_, value, _)| value)
}

pub(crate) fn is_statement_argument(name: &str) -> bool {
    let name = name.trim_start_matches('@');
    name.eq_ignore_ascii_case("statement") || name.eq_ignore_ascii_case("stmt")
}

fn exec_sp_executesql_typed(engine: &Engine, session: &mut SessionState, params: &[(Option<String>, SqlValue, bool)], types: &[SqlType]) -> CasResult<ExecResult> {
    if params.is_empty() {
        return Err(CasError::Sql {
            number: 201,
            message: "Procedure sp_executesql expects parameter '@statement'.".into(),
        });
    }
    let stmt_sql = dynamic_statement(params).map(SqlValue::to_string_repr).unwrap_or_default();

    let params_decl = dynamic_declarations(params);

    with_dynamic_variables(session, |session, caller_tables| {
        execute_dynamic_parameters(engine, session, caller_tables, params, types, &params_decl, &stmt_sql)
    })
}

fn execute_dynamic_parameters(
    engine: &Engine, session: &mut SessionState, caller_tables: &TableVariables,
    params: &[(Option<String>, SqlValue, bool)], types: &[SqlType], params_decl: &str, stmt_sql: &str,
) -> CasResult<ExecResult> {
    let decls = parse_param_decl_list(params_decl, engine, &session.current_db);
    let mut tvp_bound = Vec::new();

    // Bind supplied parameter values (starting at index 2 for positional, or by name)
    let value_params = if params.len() > 2 { &params[2..] } else { &[] };
    for (index, wire) in types.iter().enumerate() {
        let SqlType::ClrUdt(wire) = wire else { continue };
        let Some((name, _, _)) = params.get(index).filter(|_| index >= 2) else { return Err(crate::clr::udt_value_unavailable()) };
        let expected = name.as_ref().map_or_else(|| decls.get(index - 2), |name| decls.iter().find(|(parameter, _, _)| parameter.eq_ignore_ascii_case(name)));
        let Some((_, SqlType::ClrUdt(declared), _)) = expected else { return Err(crate::clr::udt_value_unavailable()) };
        check_rpc_udt(&session.current_db, wire, declared)?;
    }
    // TVP de texto ou RPC vira variável de tabela visível somente no lote dinâmico.
    for (idx, (pname, _, _)) in decls.iter().enumerate() {
        let found = value_params
            .iter()
            .find(|(n, _, _)| n.as_deref().map(|s| s.eq_ignore_ascii_case(pname)).unwrap_or(false))
            .or_else(|| value_params.get(idx));
        let raw_ty = params_decl
            .split(',')
            .map(|p| p.trim())
            .find(|p| p.split_whitespace().next().map(|n| n.eq_ignore_ascii_case(pname)).unwrap_or(false))
            .and_then(|p| p.split_whitespace().nth(1))
            .unwrap_or("")
            .replace(['[', ']'], "");
        if SqlType::from_name(raw_ty.split('(').next().unwrap_or("")).is_some() { continue; }
        let parts: Vec<&str> = raw_ty.split('.').collect();
        let (sch, nm) = if parts.len() >= 2 { (Some(parts[parts.len() - 2]), parts[parts.len() - 1]) } else { (None, parts[0]) };
        let ut = engine.catalog.lock().unwrap().find_user_type(&session.current_db, sch, nm).cloned();
        // Declarar o parâmetro já pede EXECUTE no tipo, com ou sem valor.
        if let Some(ut) = ut.as_ref().filter(|u| u.is_table_type) {
            crate::sec::in_dynamic(engine, session, false, |s| crate::sec::check_table_type(engine, s, ut))?;
        }
        let Some((_, value, _)) = found else { continue };
        let supplied_table = match value {
            SqlValue::String(name) => name.strip_prefix("\u{1}tvp:").and_then(|n| caller_tables.get(&n.to_ascii_lowercase())),
            _ => None,
        };
        if supplied_table.is_none() && !matches!(value, SqlValue::Bytes(_)) { continue; }
        if let Some(ut) = ut.filter(|u| u.is_table_type) {
            let meta = table_type_meta(pname, &ut);
            let rows = tvp_rows(engine, session, &meta, caller_tables, value)?;
            let k = pname.to_ascii_lowercase();
            session.temp_tables.insert(k.clone(), (meta, rows));
            tvp_bound.push(k);
        }
    }
    for (idx, (pname, ptype, _is_out)) in decls.iter().enumerate() {
        if tvp_bound.iter().any(|k| k.eq_ignore_ascii_case(pname)) {
            continue;
        }
        let found = value_params
            .iter()
            .find(|(n, _, _)| {
                n.as_deref()
                    .map(|s| s.eq_ignore_ascii_case(pname))
                    .unwrap_or(false)
            })
            .or_else(|| value_params.get(idx));
        if let SqlType::ClrUdt(ty) = ptype {
            let raw = value_params.iter().find(|(name, _, _)| name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(pname)))
                .or_else(|| value_params.get(idx).filter(|(name, _, _)| name.is_none()))
                .map_or(SqlValue::Null, |(_, value, _)| value.clone());
            let value = crate::clr::coerce_udt(engine, session, ty, raw)?;
            note_clr_type(&mut session.variables, pname, ty)?;
            session.variables.insert(pname.to_ascii_lowercase(), value);
            continue;
        }
        let val = match found {
            Some((_, v, _)) if !v.is_null() => match implicit_convert(v, ptype) {
                Ok(value) => value,
                Err(_) if cassql_core::det::is_active() => v.clone(),
                Err(_) => {
                    let source = crate::eval::sql_type_to_string(&v.sql_type());
                    let target = crate::eval::sql_type_to_string(ptype);
                    let source = source.split('(').next().unwrap_or(&source);
                    let target = target.split('(').next().unwrap_or(&target);
                    return Err(CasError::ProcedureParameterConversion(format!(
                        "Error converting data type {source} to {target}."
                    )));
                }
            },
            _ => SqlValue::Null,
        };
        session.variables.insert(pname.to_ascii_lowercase(), val);
        note_var_type(&mut session.variables, pname, ptype);
    }

    // Also bind any explicitly named extra params not listed in @params
    for (n_opt, v, _) in value_params {
        if let Some(n) = n_opt {
            if n.starts_with('@') {
                session
                    .variables
                    .entry(n.to_ascii_lowercase())
                    .or_insert_with(|| v.clone());
            }
        }
    }

    let set_scope = session.set_scope_save(); // RT2
    let exec_res = crate::sec::in_dynamic(engine, session, false, |s| engine.execute_in_session(s, stmt_sql));
    session.set_scope_end(engine, set_scope, exec_res.is_err()); // RT2
    let mut out = exec_res?;
    // Um erro tratado no texto pode ter deixado aqui as saídas da procedure que falhou.
    out.output_params.clear();
    out.output_types.clear();
    out.output_positions.clear();
    for (index, (pname, ty, is_out)) in decls.iter().enumerate() {
        if *is_out {
            out.output_positions.push(argument_position(value_params, index, pname).map(|position| position + 2));
            let v = session.variables
                .get(&pname.to_ascii_lowercase())
                .cloned()
                .unwrap_or(SqlValue::Null);
            out.output_params.push((pname.clone(), v));
            if matches!(ty, SqlType::ClrUdt(_)) { out.output_types.insert(pname.to_ascii_lowercase(), ty.clone()); }
        }
    }
    if out.return_status.is_none() {
        out.return_status = Some(0);
    }
    Ok(out)
}

fn exec_sp_prepare(
    session: &mut SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    // sp_prepare @handle OUTPUT, @params, @stmt [, @options]
    if params.len() < 3 {
        return Err(CasError::Sql {
            number: 201,
            message: "sp_prepare expects (@handle OUTPUT, @params, @stmt).".into(),
        });
    }
    let params_decl = params[1].1.to_string_repr();
    let sql = params[2].1.to_string_repr();
    let handle = session.next_prepared_handle;
    session.next_prepared_handle += 1;
    session.prepared_stmts.insert(
        handle,
        PreparedStmt {
            handle,
            params_decl,
            sql,
        },
    );

    let handle_name = params[0]
        .0
        .clone()
        .unwrap_or_else(|| "@handle".to_string());
    let mut out = ExecResult::default();
    out.output_positions.push(Some(0));
    out.output_params
        .push((handle_name, SqlValue::I32(handle)));
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_execute(
    engine: &Engine,
    session: &mut SessionState,
    params: &[(Option<String>, SqlValue, bool)],
    types: &[SqlType],
) -> CasResult<ExecResult> {
    // sp_execute @handle [, @param1, @param2, ...]
    if params.is_empty() {
        return Err(CasError::Sql {
            number: 201,
            message: "sp_execute expects a prepared statement handle.".into(),
        });
    }
    let handle = params[0].1.to_i64()? as i32;
    let prep = session
        .prepared_stmts
        .get(&handle)
        .cloned()
        .ok_or_else(|| CasError::Sql {
            number: 8179,
            message: format!("Could not find prepared statement with handle {}.", handle),
        })?;

    let mut forward = vec![
        (Some("@statement".into()), SqlValue::String(prep.sql), false),
        (
            Some("@params".into()),
            SqlValue::String(prep.params_decl),
            false,
        ),
    ];
    forward.extend_from_slice(&params[1..]);
    let forward_types = [SqlType::SqlVariant, SqlType::SqlVariant].into_iter().chain(types.iter().skip(1).cloned()).collect::<Vec<_>>();
    let mut out = exec_sp_executesql_typed(engine, session, &forward, &forward_types)?;
    // `sp_execute` tem um argumento antes dos parâmetros; `sp_executesql`, dois.
    out.output_positions.iter_mut().flatten().for_each(|position| *position -= 1);
    Ok(out)
}

fn exec_sp_prepexec(
    engine: &Engine,
    session: &mut SessionState,
    params: &[(Option<String>, SqlValue, bool)],
    types: &[SqlType],
) -> CasResult<ExecResult> {
    // sp_prepexec @handle OUTPUT, @params, @stmt [, @param1, ...]
    if params.len() < 3 {
        return Err(CasError::Sql {
            number: 201,
            message: "sp_prepexec expects (@handle OUTPUT, @params, @stmt, ...).".into(),
        });
    }
    if types.iter().take(3).any(|ty| matches!(ty, SqlType::ClrUdt(_))) { return Err(crate::clr::udt_value_unavailable()); }
    let handle = session.next_prepared_handle;
    let prep_out = exec_sp_prepare(session, &params[..3])?;
    let handle_val = prep_out
        .output_params
        .first()
        .map(|(_, v)| v.clone())
        .unwrap_or(SqlValue::I32(1));
    let mut exec_args = vec![(None, handle_val, false)];
    if params.len() > 3 {
        exec_args.extend_from_slice(&params[3..]);
    }
    let exec_types = std::iter::once(SqlType::Int).chain(types.iter().skip(3).cloned()).collect::<Vec<_>>();
    let mut out = match exec_sp_execute(engine, session, &exec_args, &exec_types) {
        Ok(out) => out,
        Err(error) => { session.prepared_stmts.remove(&handle); return Err(error); }
    };
    // Aqui são três argumentos antes dos parâmetros, e o primeiro é o identificador.
    out.output_positions.iter_mut().flatten().for_each(|position| *position += 2);
    out.output_positions.splice(0..0, prep_out.output_positions);
    let mut combined_outputs = prep_out.output_params;
    combined_outputs.extend(out.output_params);
    out.output_params = combined_outputs;
    Ok(out)
}

fn exec_sp_unprepare(
    session: &mut SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    if let Some((_, v, _)) = params.first() {
        let handle = v.to_i64()? as i32;
        session.prepared_stmts.remove(&handle);
    }
    Ok(ExecResult {
        return_status: Some(0),
        ..Default::default()
    })
}

fn exec_sp_configure(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let opt_name = params.iter().find(|(name, _, _)| name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("@configname")))
        .or_else(|| params.first().filter(|(name, _, _)| name.is_none()))
        .filter(|(_, v, _)| !v.is_null())
        .map(|(_, v, _)| v.to_string_repr());
    let opt_val = match params.iter().find(|(name, _, _)| name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("@configvalue")))
        .or_else(|| params.get(1).filter(|(name, _, _)| name.is_none())) {
        Some((_, v, _)) if !v.is_null() => Some(v.to_i64()?),
        _ => None,
    };
    if opt_name.as_deref().is_some_and(|name| engine.admin.lock().unwrap().get_option(name)
        .is_some_and(|option| matches!(option.name.as_str(), "clr enabled" | "clr strict security"))) { crate::clr::local_only()?; }
    if cassql_core::det::is_raft_sql_v2() { crate::sec::require_sysadmin(engine, session, "Configuração CLR no Raft")?; }
    if opt_val.is_some() { crate::ensure_session_can_write(engine, session)?; }
    let mut admin = engine.admin.lock().unwrap();
    let tbl = admin.sp_configure(opt_name.as_deref(), opt_val)?;
    let mut out = ExecResult::default();
    out.push_result_set(string_table_to_result_set(tbl.columns, tbl.rows));
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_help(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let obj = params
        .first()
        .filter(|(_, v, _)| !v.is_null())
        .map(|(_, v, _)| v.to_string_repr());
    let cat = engine.catalog.lock().unwrap();
    // ADM: sp_help de view/procedure/função/trigger (tabelas seguem em cassql-admin).
    if let Some(raw) = obj.as_deref() {
        let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, raw);
        let hit: Option<(String, String, i64)> = cat
            .get_view_in_db(&db, &schema, &name)
            .map(|v| (v.name.clone(), "view".to_string(), v.created_at_ms))
            .or_else(|| {
                cat.get_procedure_in_db(&db, &schema, &name)
                    .map(|p| (p.name.clone(), "stored procedure".to_string(), p.created_at_ms))
            })
            .or_else(|| {
                cat.get_function_in_db(&db, &schema, &name)
                    .map(|f| (f.name.clone(), "scalar function".to_string(), f.created_at_ms))
            })
            .or_else(|| {
                cat.get_trigger_in_db(&db, &schema, &name)
                    .map(|t| (t.name.clone(), "trigger".to_string(), t.created_at_ms))
            });
        if let Some((n, ty, created)) = hit {
            let secs = created / 1000;
            let micros = chrono::DateTime::from_timestamp(secs, 0)
                .map(|d| d.timestamp_micros())
                .unwrap_or(0);
            return Ok(w3_result(
                vec![
                    varchar_col("Name", 128),
                    varchar_col("Owner", 128),
                    varchar_col("Type", 31),
                    TypedColumn { name: "Created_datetime".into(), sql_type: SqlType::DateTime, nullable: true },
                ],
                vec![vec![
                    SqlValue::String(n),
                    SqlValue::String(schema),
                    SqlValue::String(ty),
                    SqlValue::datetime_micros(micros),
                ]],
            ));
        }
    }
    let tables = cassql_admin::sp_help(&cat, obj.as_deref())?;
    let mut out = ExecResult::default();
    for t in tables {
        out.push_result_set(string_table_to_result_set(t.columns, t.rows));
    }
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_helpdb(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let db_filter = params
        .first()
        .filter(|(_, v, _)| !v.is_null())
        .map(|(_, v, _)| v.to_string_repr());
    let cat = engine.catalog.lock().unwrap();
    let dbs = cat.list_databases();
    let columns = vec![
        TypedColumn {
            name: "name".into(),
            sql_type: SqlType::NVarChar { max: Some(128) },
            nullable: false,
        },
        TypedColumn {
            name: "db_size".into(),
            sql_type: SqlType::NVarChar { max: Some(32) },
            nullable: false,
        },
        TypedColumn {
            name: "owner".into(),
            sql_type: SqlType::NVarChar { max: Some(128) },
            nullable: false,
        },
        TypedColumn {
            name: "dbid".into(),
            sql_type: SqlType::SmallInt,
            nullable: false,
        },
        TypedColumn {
            name: "created".into(),
            sql_type: SqlType::NVarChar { max: Some(11) },
            nullable: false,
        },
        TypedColumn {
            name: "status".into(),
            sql_type: SqlType::NVarChar { max: Some(600) },
            nullable: true,
        },
        TypedColumn {
            name: "compatibility_level".into(),
            sql_type: SqlType::TinyInt,
            nullable: true,
        },
    ];
    let mut rows = Vec::new();
    if let Some(ref f) = db_filter {
        if !dbs.iter().any(|d| d.name.eq_ignore_ascii_case(f)) {
            return Err(CasError::Sql {
                number: 15010,
                message: format!("The database '{}' does not exist. Supply a valid database name. To see available databases, use sys.databases.", f),
            });
        }
    }
    let admin = engine.admin.lock().unwrap();
    for d in dbs {
        if let Some(ref f) = db_filter {
            if !d.name.eq_ignore_ascii_case(f) {
                continue;
            }
        }
        let acc = admin.db_access(&d.name);
        let created = chrono::DateTime::from_timestamp_millis(d.created_at_ms)
            .map(|t| t.format("%b %e %Y").to_string())
            .unwrap_or_default();
        rows.push(vec![
            SqlValue::String(d.name.clone()),
            SqlValue::String("8.00 MB".into()),
            SqlValue::String(engine.auth.database_owner(&d.name)),
            SqlValue::I16(d.database_id as i16),
            SqlValue::String(created),
            SqlValue::String(format!(
                "Status={}, Updateability={}, UserAccess={}, Recovery={}, Version={}, Collation={}, SQLSortOrder=0, IsAutoShrink=0",
                d.state.desc(),
                if acc.read_only || d.is_read_only { "READ_ONLY" } else { "READ_WRITE" },
                acc.user_access,
                d.recovery_model.desc(),
                cassql_core::version::DATABASE_INTERNAL_VERSION,
                acc.collation.clone().unwrap_or_else(|| d.collation_name.clone()),
            )),
            SqlValue::I16(d.compatibility_level.min(session.server_version.max_compatibility_level) as i16),
        ]);
    }
    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_helpindex(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let Some((_, v, _)) = params.first() else {
        return Err(CasError::Invalid("sp_helpindex requires a table name".into()));
    };
    let raw = v.to_string_repr();
    let (db, schema, tbl_name) = crate::eval::resolve_three_part_str(&session.current_db, &raw);
    let cat = engine.catalog.lock().unwrap();
    let tbl = cat
        .get_table_in_db(&db, &schema, &tbl_name)
        .ok_or_else(|| CasError::NotFound(format!("The object '{}' does not exist.", raw)))?;
    let entries: Vec<IndexHelpEntry> = tbl
        .indexes
        .iter()
        .map(|idx| {
            let mut desc = Vec::new();
            desc.push(if idx.is_clustered {
                "clustered"
            } else {
                "nonclustered"
            });
            if idx.is_unique {
                desc.push("unique");
            }
            if idx.is_primary_key {
                desc.push("primary key");
            }
            let keys = idx
                .columns
                .iter()
                .map(|c| {
                    if c.is_descending {
                        format!("{}(-)", c.name)
                    } else {
                        c.name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            IndexHelpEntry {
                index_name: idx.name.clone(),
                index_description: format!("{} located on PRIMARY", desc.join(", ")),
                index_keys: keys,
            }
        })
        .collect();
    let admin_tbl = cassql_admin::sp_helpindex_from_entries(&entries);
    let mut out = ExecResult::default();
    out.push_result_set(string_table_to_result_set(admin_tbl.columns, admin_tbl.rows));
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_helptext(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let Some((_, v, _)) = params.first() else {
        return Err(CasError::Invalid("sp_helptext requires an object name".into()));
    };
    let raw = v.to_string_repr();
    let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, &raw);
    let def_opt = {
        let cat = engine.catalog.lock().unwrap();
        cat.get_view_in_db(&db, &schema, &name)
            .map(|v| {
                if v.definition_sql.trim_start().to_ascii_lowercase().starts_with("create") {
                    v.definition_sql.clone()
                } else {
                    v.full_text()
                }
            })
            .or_else(|| {
                cat.get_procedure_in_db(&db, &schema, &name)
                    .map(|p| p.definition_sql.clone())
            })
            .or_else(|| {
                cat.get_function_in_db(&db, &schema, &name)
                    .map(|f| f.definition_sql.clone())
            })
            .or_else(|| {
                cat.get_trigger_in_db(&db, &schema, &name)
                    .map(|t| t.definition_sql.clone())
            })
    };
    if def_opt.is_some() && !crate::sec::metadata_visible(engine, session, &db, &schema, &name) {
        return Err(CasError::Sql {
            number: 15009,
            message: format!("The object '{}' does not exist in database '{}' or is invalid for this operation.", raw, db),
        });
    }
    let admin_tbl = match def_opt {
        Some(text) => format_helptext(&text),
        None => {
            let admin = engine.admin.lock().unwrap();
            admin.sp_helptext(&raw, None)?
        }
    };
    let mut out = ExecResult::default();
    out.push_result_set(string_table_to_result_set(admin_tbl.columns, admin_tbl.rows));
    out.return_status = Some(0);
    Ok(out)
}

/// Colunas e erros medidos no SQL Server 2019 e 2025.
fn exec_sp_helptrigger(engine: &Engine, session: &SessionState, params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    use cassql_catalog::{TriggerEvent, TriggerTiming};
    let failure = |number, message: String| CasError::Sql { number, message };
    let Some(raw) = find_sproc_param(params, &["@tabname"], 0) else {
        return Err(failure(201, "Procedure or function 'sp_helptrigger' expects parameter '@tabname', which was not supplied.".into()));
    };
    let raw = raw.to_string_repr();
    let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, &raw);
    if !db.eq_ignore_ascii_case(&session.current_db) {
        return Err(failure(15250, "The database name component of the object qualifier must be the name of the current database.".into()));
    }
    let (exists, triggers) = {
        let cat = engine.catalog.lock().unwrap();
        (cat.get_table_in_db(&db, &schema, &name).is_some() || cat.get_view_in_db(&db, &schema, &name).is_some(), cat.list_triggers_in_db(&db, None))
    };
    // Objeto que a sessão não vê responde como inexistente.
    if !exists || !crate::sec::metadata_visible(engine, session, &db, &schema, &name) {
        return Err(failure(15009, format!("The object '{raw}' does not exist in database '{db}' or is invalid for this operation.")));
    }
    let event = match sproc_opt_str(params, &["@triggertype"], 1).map(|kind| kind.trim_end().to_ascii_uppercase()).as_deref() {
        None => None,
        Some("INSERT") => Some(TriggerEvent::Insert),
        Some("UPDATE") => Some(TriggerEvent::Update),
        Some("DELETE") => Some(TriggerEvent::Delete),
        Some(_) => return Err(failure(15305, "The @TriggerType parameter value must be 'insert', 'update', or 'delete'.".into())),
    };
    let rows = triggers.into_iter()
        .filter(|t| t.table_schema.eq_ignore_ascii_case(&schema) && t.table_name.eq_ignore_ascii_case(&name) && event.is_none_or(|event| t.events.contains(&event)))
        .map(|t| {
            let has = |event| SqlValue::I32(t.events.contains(&event) as i32);
            let instead = t.timing == TriggerTiming::InsteadOf;
            vec![SqlValue::String(t.name.clone()), SqlValue::String("dbo".into()), has(TriggerEvent::Update), has(TriggerEvent::Delete), has(TriggerEvent::Insert),
                SqlValue::I32(!instead as i32), SqlValue::I32(instead as i32), SqlValue::String(t.schema.clone())]
        }).collect();
    let sysname = |name: &str, nullable| TypedColumn { name: name.into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable };
    Ok(w3_result(vec![sysname("trigger_name", false), sysname("trigger_owner", true), int_col("isupdate"), int_col("isdelete"), int_col("isinsert"),
        int_col("isafter"), int_col("isinsteadof"), sysname("trigger_schema", true)], rows))
}

fn designer_text(name: &str, max: usize) -> TypedColumn {
    TypedColumn { name: name.into(), sql_type: SqlType::NVarChar { max: Some(max) }, nullable: true }
}

fn designer_refs(engine: &Engine, session: &SessionState, params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    let db = &session.current_db;
    let target = sproc_opt_str(params, &["@tablename"], 0).map(|s| crate::eval::resolve_three_part_str(db, &s));
    let mut cols = vec![designer_text("PK_Table",128), designer_text("FK_Table",128), designer_text("Constraint",128), int_col("status")];
    for label in ["cKeyCol", "cRefCol"] {
        cols.extend((1..=16).map(|i| designer_text(&format!("{label}{i}"), 132)));
    }
    cols.extend([designer_text("PK_Table_Owner",128), designer_text("FK_Table_Owner",128), int_col("DeleteCascade"), int_col("UpdateCascade")]);
    let mut rows = Vec::new();
    let cat = engine.catalog.lock().unwrap();
    for t in cat.list_tables_in_db(db, None) {
        if !crate::sec::metadata_visible(engine, session, db, &t.schema, &t.name) { continue; }
        for c in &t.constraints {
            let ConstraintKind::ForeignKey { columns, ref_schema, ref_table, ref_columns, on_delete, on_update } = &c.kind else { continue };
            if target.as_ref().is_some_and(|(database, schema, name)| !db.eq_ignore_ascii_case(database) ||
                !(schema.eq_ignore_ascii_case(ref_schema) && name.eq_ignore_ascii_case(ref_table) || schema.eq_ignore_ascii_case(&t.schema) && name.eq_ignore_ascii_case(&t.name)))
                || !crate::sec::metadata_visible(engine, session, db, ref_schema, ref_table) { continue; }
            let status = 2067 | if c.is_disabled { 16384 } else { 0 };
            let mut row = vec![SqlValue::String(ref_table.clone()), SqlValue::String(t.name.clone()), SqlValue::String(c.name.clone()), SqlValue::I32(status)];
            for names in [columns, ref_columns] {
                row.extend((0..16).map(|i| names.get(i).cloned().map_or(SqlValue::Null, SqlValue::String)));
            }
            row.extend([SqlValue::String(ref_schema.clone()), SqlValue::String(t.schema.clone()), SqlValue::I32((*on_delete == ReferentialAction::Cascade) as i32), SqlValue::I32((*on_update == ReferentialAction::Cascade) as i32)]);
            rows.push(row);
        }
    }
    Ok(w3_result(cols, rows))
}

fn designer_table(engine: &Engine, session: &SessionState, proc_name: &str, params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    let Some(raw) = find_sproc_param(params, &["@tablename", "@objname"], 0) else {
        return Err(CasError::Sql { number: 201, message: format!("Procedure or function '{proc_name}' expects parameter '@tablename', which was not supplied.") });
    };
    let raw = raw.to_string_repr();
    let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, &raw);
    let missing = || CasError::Sql { number: 15001, message: format!("Object '{raw}' does not exist or is not a valid object for this operation.") };
    if !db.eq_ignore_ascii_case(&session.current_db) || !crate::sec::metadata_visible(engine, session, &db, &schema, &name) {
        return Err(missing());
    }
    let cat = engine.catalog.lock().unwrap();
    let table = cat.get_table_in_db(&db, &schema, &name).ok_or_else(missing)?;
    if proc_name == "sp_msobjectprivs" {
        use cassql_auth::{PermClass, Permission, PermissionState};
        let principals = engine.auth.database_principals_full(&db);
        let principal = |id| principals.iter().find(|p| p.principal_id == id).map_or(SqlValue::Null, |p| SqlValue::String(p.name.clone()));
        let object = format!("{schema}.{name}");
        let mut rows = Vec::new();
        let caller = crate::sec::caller_to_check(engine, session);
        let all = caller.as_ref().is_none_or(|c| engine.auth.is_dbo(c,&db) || engine.auth.authorize_database(c,&db,Permission::ViewDefinition).is_ok());
        let own = caller.as_ref().and_then(|c| engine.auth.current_db_user(c,&db)).and_then(|u| engine.auth.db_principal_id(&db,&u));
        for p in engine.auth.database_permission_rows(&db) {
            if p.class != PermClass::Object || !p.object.as_ref().is_some_and(|n| n.eq_ignore_ascii_case(&object)) || !all && Some(p.grantee_id) != own { continue; }
            let action = match p.permission { Permission::Select => 193, Permission::Insert => 195, Permission::Delete => 196, Permission::Update => 197, Permission::References => 26, _ => continue };
            let state = match p.state { PermissionState::GrantWithGrantOption => 204, PermissionState::Grant => 205, PermissionState::Deny => 206, PermissionState::Revoke => continue };
            let grantor = if p.grantor_is_owner { crate::sec::permission_owner_id(&cat, &db, p.class, &object) } else { p.grantor_id };
            let column = match p.column {
                Some(n) => match table.columns.iter().find(|c| c.name.eq_ignore_ascii_case(&n)) { Some(c) => SqlValue::String(c.name.clone()), None => continue },
                None => SqlValue::Null,
            };
            rows.push(vec![SqlValue::I32(action), column, SqlValue::I32(p.grantee_id), principal(p.grantee_id), SqlValue::I32(state),
                SqlValue::String(table.name.clone()), SqlValue::String(table.schema.clone()), SqlValue::I32(table.object_id), principal(grantor)]);
        }
        rows.sort_by_key(|r| [2,4,0].map(|i| r[i].to_i64().unwrap_or(0)));
        return Ok(w3_result(vec![int_col(""), designer_text("column",128), int_col("uid"), designer_text("username",128), int_col("protecttype"),
            designer_text("name",128), designer_text("owner",128), int_col("id"), designer_text("grantor",128)], rows));
    }
    if proc_name == "sp_msdependencies" {
        // ponytail: referências diretas no FROM de views; dependências transitivas exigem um grafo de módulos.
        let mut rows = Vec::new();
        for view in cat.list_views_in_db(&db, None) {
            if !crate::sec::metadata_visible(engine,session,&db,&view.schema,&view.name) { continue; }
            let Ok(statements) = parse_sql(&view.definition_sql) else { continue };
            let Some(Statement::Query(q)) = statements.first() else { continue };
            let cassql_sql_parser::SetExpr::Select(sel) = &q.body else { continue };
            let mut from = Vec::new();
            crate::from_items(&sel.from, &mut from);
            if from.iter().any(|t| match t {
                cassql_sql_parser::TableFactor::Table { name: source, .. } => {
                    let (d,s,n) = resolve_object_with_synonym(&cat, &db, source);
                    d.eq_ignore_ascii_case(&db) && s.eq_ignore_ascii_case(&schema) && n.eq_ignore_ascii_case(&name)
                }
                _ => false,
            }) {
                rows.push(vec![SqlValue::I32(4), SqlValue::String(view.name), SqlValue::String(view.schema), SqlValue::I16(1)]);
            }
        }
        return Ok(w3_result(vec![int_col("oType"), designer_text("oObjName",128), designer_text("oOwner",128), TypedColumn { sql_type: SqlType::SmallInt, ..int_col("oSequence") }], rows));
    }
    if proc_name == "sp_mshelpindex" {
        let filter = sproc_opt_str(params, &["@indexname"], 1);
        let mut cols = vec![designer_text("name",128), int_col("status"), TypedColumn { sql_type: SqlType::SmallInt, ..int_col("indid") },
            TypedColumn { sql_type: SqlType::TinyInt, ..int_col("OrigFillFactor") }];
        cols.extend((1..=16).map(|i| designer_text(&format!("IndCol{i}"),128)));
        cols.extend([designer_text("SegName",128), int_col("FullTextKey"), int_col("Descending"), int_col("Computed"), int_col("IsTable")]);
        let mut rows = Vec::new();
        for i in table.indexes.iter().filter(|i| i.index_id < 255 && filter.as_ref().is_none_or(|f| f.eq_ignore_ascii_case(&i.name))) {
            let status = ((i.is_unique as i32) << 1) | ((i.is_clustered as i32) << 4) | ((i.is_primary_key as i32) << 11) | ((i.is_unique_constraint as i32) << 12);
            let mut row = vec![SqlValue::String(i.name.clone()), SqlValue::I32(status), SqlValue::I16(i.index_id as i16), SqlValue::I8(0)];
            let (mut desc, mut computed) = (0, 0);
            for pos in 0..16 {
                row.push(i.columns.get(pos).map_or(SqlValue::Null, |k| {
                    if k.is_descending { desc |= 1 << pos; }
                    if table.columns.iter().any(|c| c.computed_expr.is_some() && c.name.eq_ignore_ascii_case(&k.name)) { computed = 1; }
                    SqlValue::String(k.name.clone())
                }));
            }
            row.extend([SqlValue::String("PRIMARY".into()), SqlValue::I32(0), SqlValue::I32(desc), SqlValue::I32(computed), SqlValue::I32(1)]);
            rows.push(row);
        }
        rows.sort_by_key(|r| r[2].to_i64().unwrap_or(0));
        return Ok(w3_result(cols, rows));
    }
    let flags = find_sproc_param(params, &["@flags"], 1).filter(|v| !v.is_null()).map(SqlValue::to_i64).transpose()?.unwrap_or(0);
    if proc_name == "sp_mshelpcolumns" {
        let numeric = find_sproc_param(params, &["@flags2"], 3).filter(|v| !v.is_null()).map(SqlValue::to_i64).transpose()?.unwrap_or(0) & 1 != 0;
        let bit = |name| TypedColumn { sql_type: SqlType::Bit, ..int_col(name) };
        let text = |name| designer_text(name,128);
        let cols = vec![text("col_name"),int_col("col_id"),text("col_typename"),int_col("col_len"),int_col("col_prec"),int_col("col_scale"),text("col_basetypename"),
            designer_text("col_defname",257),designer_text("col_rulname",257),bit("col_null"),bit("col_identity"),int_col("col_flags"),designer_text("col_seed",40),
            designer_text("col_increment",40),text("col_dridefname"),designer_text("text",4000),int_col("col_iscomputed"),designer_text("text",4000),bit("col_NotForRepl"),
            bit("col_fulltext"),bit("col_AnsiPad"),text("col_DOwner"),text("col_DName"),text("col_ROwner"),text("col_RName"),text("collation"),text("ColType"),int_col(""),int_col("")];
        let mut rows = Vec::new();
        for (index,c) in table.columns.iter().enumerate() {
            let base = c.type_name.split('(').next().unwrap_or_default().trim().to_ascii_lowercase();
            let alias = c.user_type.as_ref().filter(|_| flags & 0x400 == 0);
            let ty = alias.map_or(base.as_str(), |n| n.strip_prefix("sys.").unwrap_or(n));
            let length = if matches!(base.as_str(),"nchar" | "nvarchar") { c.max_length / 2 } else { c.max_length };
            let number = matches!(base.as_str(),"numeric" | "decimal") || numeric && matches!(base.as_str(),"tinyint" | "smallint" | "int" | "real" | "money" | "float" | "smallmoney" | "bigint");
            let prec = |p| if number { SqlValue::I32(p as i32) } else { SqlValue::Null };
            let mut bits = match ty { "char" | "varchar" | "binary" | "varbinary" | "nchar" | "nvarchar" => 1, "numeric" | "decimal" => 2, _ => 0 };
            if flags & 0x200 == 0 && table.indexes.iter().any(|i| i.is_primary_key && i.columns.iter().any(|k| k.name.eq_ignore_ascii_case(&c.name))) { bits |= 4; }
            let default = table.constraints.iter().find_map(|k| match &k.kind {
                ConstraintKind::Default { column, expr_sql } if flags & 0x200 == 0 && column.eq_ignore_ascii_case(&c.name) => Some((&k.name,expr_sql)),
                _ => None,
            });
            let ident = |v: i64| if c.is_identity { SqlValue::String(v.to_string()) } else { SqlValue::Null };
            let pad = if matches!(base.as_str(),"char" | "varchar" | "binary" | "varbinary") { SqlValue::Bool(true) } else { SqlValue::Null };
            let indexable = c.max_length != -1 && !matches!(base.as_str(),"image" | "text" | "ntext" | "xml") && c.computed_expr.is_none();
            rows.push(vec![SqlValue::String(c.name.clone()),SqlValue::I32(index as i32 + 1),SqlValue::String(ty.into()),SqlValue::I32(length as i32),prec(c.precision),prec(c.scale),
                SqlValue::String(base),SqlValue::Null,SqlValue::Null,SqlValue::Bool(c.nullable),SqlValue::Bool(c.is_identity && flags & 0x40000000 == 0),SqlValue::I32(bits),
                ident(c.identity_seed),ident(c.identity_increment),default.map_or(SqlValue::Null, |(n,_)| SqlValue::String(n.clone())),default.map_or(SqlValue::Null, |(_,s)| SqlValue::String(s.clone())),
                SqlValue::I32(c.computed_expr.is_some() as i32),c.computed_expr.clone().map_or(SqlValue::Null,SqlValue::String),SqlValue::Bool(false),SqlValue::Bool(false),pad,
                SqlValue::Null,SqlValue::Null,SqlValue::Null,SqlValue::Null,if c.collation.is_empty() {SqlValue::Null} else {SqlValue::String(c.collation.clone())},SqlValue::Null,SqlValue::I32(indexable as i32),SqlValue::I32(0)]);
        }
        if sproc_opt_str(params, &["@orderby"], 2).is_some_and(|s| !s.eq_ignore_ascii_case("id")) { rows.sort_by_key(|r| r[0].to_string_repr().to_ascii_lowercase()); }
        return Ok(w3_result(cols, rows));
    }
    let mut checks: Vec<_> = table.constraints.iter().filter_map(|c| match &c.kind {
        cassql_catalog::ConstraintKind::Check { expr_sql } => Some((c, expr_sql)),
        _ => None,
    }).collect();
    checks.sort_by_key(|(c, _)| c.name.to_ascii_lowercase());
    let mut rows = Vec::new();
    for (c, sql) in checks {
        let mut add = |text| rows.push(vec![SqlValue::String(c.name.clone()), text, SqlValue::I32(if c.is_disabled { 16384 } else { 0 }), SqlValue::I32(c.is_disabled as i32)]);
        if flags & 1 == 0 && sql.encode_utf16().count() > 4000 {
            add(SqlValue::Null);
        } else {
            let mut text = String::new();
            let mut len = 0;
            for ch in sql.chars() {
                if len + ch.len_utf16() > 4000 {
                    add(SqlValue::String(std::mem::take(&mut text)));
                    len = 0;
                }
                text.push(ch);
                len += ch.len_utf16();
            }
            add(SqlValue::String(text));
        }
    }
    Ok(w3_result(vec![designer_text("", 128), designer_text("", 4000), int_col(""), int_col("")], rows))
}

/// Não há catálogo full-text: lista vazia, ou 7641 para o nome pedido.
fn exec_sp_help_fulltext_catalogs(session: &SessionState, params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    if let Some(name) = find_sproc_param(params, &["@fulltext_catalog_name"], 0).filter(|name| !name.is_null()) {
        return Err(CasError::Sql { number: 7641, message: format!(
            "Full-Text catalog '{}' does not exist in database '{}' or user does not have permission to perform this action.", name.to_string_repr(), session.current_db) });
    }
    let text = |name: &str, max, nullable| TypedColumn { name: name.into(), sql_type: SqlType::NVarChar { max: Some(max) }, nullable };
    Ok(w3_result(vec![TypedColumn { nullable: false, ..int_col("ftcatid") }, text("NAME", 128, false), text("PATH", 260, true), int_col("STATUS"), int_col("NUMBER_FULLTEXT_TABLES")], vec![]))
}

fn exec_sp_spaceused(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let obj = params
        .first()
        .filter(|(_, v, _)| !v.is_null())
        .map(|(_, v, _)| v.to_string_repr());
    let cat = engine.catalog.lock().unwrap();
    let admin = engine.admin.lock().unwrap();
    let report = admin.space_used_in(
        &cat,
        obj.as_deref(),
        Some(&engine.data_dir),
        Some(&session.current_db),
        |key| crate::countable_rows(engine, session, &cat, key),
    )?;
    let mut out = ExecResult::default();
    if obj.is_none() {
        // Sem argumento: resumo do banco (database_name/database_size/unallocated space) + reserved/data/index_size/unused.
        let mb = |kb: u64| format!("{:.2} MB", kb as f64 / 1024.0);
        out.push_result_set(ResultSet {
            columns: vec![
                TypedColumn { name: "database_name".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
                TypedColumn { name: "database_size".into(), sql_type: SqlType::VarChar { max: Some(18) }, nullable: false },
                TypedColumn { name: "unallocated space".into(), sql_type: SqlType::VarChar { max: Some(18) }, nullable: false },
            ],
            rows: vec![vec![
                SqlValue::String(report.database_name.clone()),
                SqlValue::String(mb(report.database_size_kb)),
                SqlValue::String(mb(report.unallocated_kb)),
            ]],
        });
        let kb = |v: u64| SqlValue::String(format!("{} KB", v));
        let vc = |n: &str| TypedColumn { name: n.into(), sql_type: SqlType::VarChar { max: Some(18) }, nullable: true };
        out.push_result_set(ResultSet {
            columns: vec![vc("reserved"), vc("data"), vc("index_size"), vc("unused")],
            rows: vec![vec![
                kb(report.reserved_kb),
                kb(report.data_kb),
                kb(report.index_kb),
                kb(report.unused_kb),
            ]],
        });
    } else {
        let tbl = report.to_table();
        out.push_result_set(string_table_to_result_set(tbl.columns, tbl.rows));
    }
    out.return_status = Some(0);
    Ok(out)
}

fn w3_result(columns: Vec<TypedColumn>, rows: Vec<Vec<SqlValue>>) -> ExecResult {
    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    out
}

/// Logs de erros do servidor (tipo 1) e do Agent (tipo 2). Colunas, filtros e erros medidos no SQL Server 2025.
fn exec_error_log(engine: &Engine, session: &SessionState, name: &str, params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    use cassql_core::error_log::{Level, AGENT, SERVER};
    if cassql_core::det::is_active() {
        return Err(CasError::Sql { number: 40510, message: format!("{name} não é suportado em comando replicado do Raft.") });
    }
    match name {
        "sp_cycle_errorlog" => crate::sec::check_cycle_error_log(engine, session)?,
        "sp_cycle_agent_errorlog" => crate::sec::check_agent(engine, session, "EXECUTE", name)?,
        _ => crate::sec::check_read_error_log(engine, session, name)?,
    }
    let limit = match name { "sp_enumerrorlogs" => 1, "sp_readerrorlog" => 4, "xp_readerrorlog" => usize::MAX, _ => 0 };
    if params.len() > limit {
        return Err(CasError::Sql { number: 8144, message: format!("Procedure or function {name} has too many arguments specified.") });
    }
    let failure = |message: String| CasError::Sql { number: 22004, message };
    let invalid = |what: &str| failure(format!("Error executing extended stored procedure: {what}"));
    if name.starts_with("sp_cycle") {
        let (log, level, first) = if name == "sp_cycle_errorlog" {
            (&SERVER, Level::Info, "The error log has been reinitialized. See the previous log for older entries.")
        } else { (&AGENT, Level::Warning, "Errorlog has been reinitialized. See previous log for older entries.") };
        log.cycle(level, first)?;
        let mut out = ExecResult { return_status: Some(0), ..Default::default() };
        if name == "sp_cycle_errorlog" {
            out.info_messages.push("DBCC execution completed. If DBCC printed error messages, contact your system administrator.".into());
        }
        return Ok(out);
    }

    // Procedure estendida recebe por posição, qualquer que seja o nome dado.
    let extended = name.starts_with("xp_");
    if let Some(unknown) = params.iter().filter(|_| !extended).filter_map(|(n, ..)| n.as_deref())
        .find(|n| !(1..=limit).any(|i| n.trim_start_matches('@').eq_ignore_ascii_case(&format!("p{i}")))) {
        return Err(CasError::Sql { number: 8145, message: format!("{unknown} is not a parameter for procedure {name}.") });
    }
    let arg = |pos: usize| {
        let named = params.iter().find(|(n, ..)| !extended && n.as_deref().is_some_and(|n| n.trim_start_matches('@').eq_ignore_ascii_case(&format!("p{}", pos + 1))));
        named.or_else(|| params.get(pos).filter(|(n, ..)| extended || n.is_none())).map(|(_, value, _)| value)
    };
    let int = |pos: usize, default: i64| match arg(pos) {
        None => Ok(default),
        Some(SqlValue::Null) if !extended => Ok(default),
        Some(value @ (SqlValue::I8(_) | SqlValue::I16(_) | SqlValue::I32(_) | SqlValue::I64(_))) => value.to_i64(),
        Some(_) => Err(invalid("Invalid Parameter Type")),
    };
    let nvarchar = |name: &str, max| TypedColumn { name: name.into(), sql_type: SqlType::NVarChar { max: Some(max) }, nullable: true };
    if name == "sp_enumerrorlogs" {
        let log = match int(0, 1)? { 1 => &SERVER, 2 => &AGENT, _ => return Err(invalid("Invalid Parameter Type")) };
        let rows = log.files().into_iter().map(|(number, date, size)| vec![SqlValue::I32(number as i32),
            SqlValue::String(date.format("%m/%d/%Y  %H:%M").to_string()), SqlValue::I32(size.min(i32::MAX as u64) as i32)]).collect();
        return Ok(w3_result(vec![int_col("Archive #"), nvarchar("Date", 259), int_col("Log File Size (Byte)")], rows));
    }

    let number = int(0, 0)?.max(0);
    let (log, agent) = match int(1, 1)? { 1 => (&SERVER, false), 2 => (&AGENT, true), _ => return Err(invalid("Invalid Parameter")) };
    let text = |pos: usize| arg(pos).filter(|value| !value.is_null()).map(|value| value.to_string_repr().to_lowercase()).unwrap_or_default();
    let filters = [text(2), text(3)];
    let date = |pos: usize| match arg(pos) {
        None | Some(SqlValue::Null) => Ok(None),
        Some(value) => cassql_types::implicit_convert(value, &SqlType::DateTime).map(|value| match value { SqlValue::DateTime(ticks) => Some(ticks), _ => None }),
    };
    let (from, to) = (date(4)?, date(5)?);
    let newest_first = match text(6).as_str() { "" | "asc" => false, "desc" => true, _ => return Err(failure("Invalid parameter value.".into())) };
    let mut rows = Vec::new();
    log.read(u32::try_from(number).unwrap_or(u32::MAX), |entry| {
        let date = SqlValue::datetime_micros(entry.date.and_utc().timestamp_micros());
        // Na precisão do `datetime` devolvido, para o período incluir a hora que a tela mostra.
        let date = cassql_types::implicit_convert(&date, &SqlType::DateTime).unwrap_or(date);
        let outside = matches!(date, SqlValue::DateTime(ticks) if from.is_some_and(|from| ticks < from) || to.is_some_and(|to| ticks > to));
        let message = match entry.level { Level::Error if !agent => format!("ERROR: {}", entry.text), Level::Warning if !agent => format!("WARN: {}", entry.text), _ => entry.text };
        let lower = message.to_lowercase();
        if outside || !filters.iter().all(|filter| lower.contains(filter.as_str())) { return; }
        let origin = if agent { SqlValue::I32(entry.level as i32) } else { SqlValue::String(entry.source) };
        rows.push(vec![date, origin, SqlValue::String(message.chars().scan(0, |units, c| { *units += c.len_utf16(); (*units <= 3999).then_some(c) }).collect())]);
    }).map_err(|error| if error.kind() == std::io::ErrorKind::NotFound {
        failure("xp_readerrorlog() returned error 2, 'The system cannot find the file specified.'".into())
    } else { error.into() })?;
    if newest_first { rows.reverse(); }
    let origin = if agent { int_col("ErrorLevel") } else { nvarchar("ProcessInfo", 12) };
    Ok(w3_result(vec![TypedColumn { name: "LogDate".into(), sql_type: SqlType::DateTime, nullable: true }, origin, nvarchar("Text", 3999)], rows))
}

fn exec_xp_dirtree(params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    let root = params.first().map(|(_, v, _)| v.to_string_repr()).unwrap_or_default();
    let max_depth = params.get(1).and_then(|(_, v, _)| v.to_i64().ok()).unwrap_or(0);
    let with_files = params.get(2).and_then(|(_, v, _)| v.to_i64().ok()).unwrap_or(0) != 0;
    let mut rows = Vec::new();
    fn walk(dir: &std::path::Path, depth: i64, max: i64, files: bool, rows: &mut Vec<Vec<SqlValue>>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let is_dir = e.path().is_dir();
            if !is_dir && !files {
                continue;
            }
            rows.push(vec![
                SqlValue::String(e.file_name().to_string_lossy().into_owned()),
                SqlValue::I32(depth as i32),
                SqlValue::I32(!is_dir as i32),
            ]);
            if is_dir && (max == 0 || depth < max) && rows.len() < 10_000 {
                walk(&e.path(), depth + 1, max, files, rows);
            }
        }
    }
    walk(std::path::Path::new(&root), 1, max_depth, with_files, &mut rows);
    Ok(w3_result(
        vec![
            TypedColumn { name: "subdirectory".into(), sql_type: SqlType::NVarChar { max: Some(255) }, nullable: true },
            int_col("depth"),
            int_col("file"),
        ],
        rows,
    ))
}

fn resolve_table_param(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
    names: &[&str],
) -> CasResult<cassql_catalog::TableMeta> {
    let raw = sproc_opt_str(params, names, 0).unwrap_or_default();
    let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, &raw);
    let cat = engine.catalog.lock().unwrap();
    cat.get_table_in_db(&db, &schema, &name).cloned().ok_or_else(|| CasError::Sql {
        number: 15009,
        message: format!("The object '{}' does not exist in database '{}' or is invalid for this operation.", raw, db),
    })
}

fn exec_sp_helpconstraint(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let t = resolve_table_param(engine, session, params, &["@objname"])?;
    let rows = t
        .constraints
        .iter()
        .map(|c| {
            let (ty, keys, del, upd) = match &c.kind {
                ConstraintKind::PrimaryKey { columns, is_clustered } => (
                    format!("PRIMARY KEY {}", if *is_clustered { "(clustered)" } else { "(non-clustered)" }),
                    columns.join(", "),
                    "(n/a)".to_string(),
                    "(n/a)".to_string(),
                ),
                ConstraintKind::Unique { columns, .. } => (
                    "UNIQUE (non-clustered)".into(),
                    columns.join(", "),
                    "(n/a)".into(),
                    "(n/a)".into(),
                ),
                ConstraintKind::ForeignKey { columns, ref_schema, ref_table, on_delete, on_update, .. } => (
                    "FOREIGN KEY".into(),
                    format!("{} -> {}.{}", columns.join(", "), ref_schema, ref_table),
                    on_delete.desc().replace('_', " ").to_string(),
                    on_update.desc().replace('_', " ").to_string(),
                ),
                ConstraintKind::Check { expr_sql } => ("CHECK on table".into(), expr_sql.clone(), "(n/a)".into(), "(n/a)".into()),
                ConstraintKind::Default { column, expr_sql } => (
                    format!("DEFAULT on column {}", column),
                    expr_sql.clone(),
                    "(n/a)".into(),
                    "(n/a)".into(),
                ),
            };
            vec![
                SqlValue::String(ty),
                SqlValue::String(c.name.clone()),
                SqlValue::String(del),
                SqlValue::String(upd),
                SqlValue::String(if c.is_disabled { "Disabled" } else { "Enabled" }.into()),
                SqlValue::String("Is_For_Replication".into()),
                SqlValue::String(keys),
            ]
        })
        .collect();
    Ok(w3_result(
        vec![
            varchar_col("constraint_type", 146),
            varchar_col("constraint_name", 128),
            varchar_col("delete_action", 20),
            varchar_col("update_action", 20),
            varchar_col("status_enabled", 10),
            varchar_col("status_for_replication", 20),
            varchar_col("constraint_keys", 2078),
        ],
        rows,
    ))
}

fn exec_sp_special_columns(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let t = resolve_table_param(engine, session, params, &["@table_name"])?;
    let rows = t
        .columns
        .iter()
        .filter(|c| c.is_pk)
        .map(|c| {
            let (dt, tname, prec, len, scale, ..) = odbc_type_descriptor(&c.type_name, c.max_length, c.precision, c.scale);
            vec![
                SqlValue::I16(1),
                SqlValue::String(c.name.clone()),
                SqlValue::I16(dt),
                SqlValue::String(tname),
                SqlValue::I32(prec),
                SqlValue::I32(len),
                scale.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                SqlValue::I16(1),
            ]
        })
        .collect();
    Ok(w3_result(
        vec![
            TypedColumn { name: "SCOPE".into(), sql_type: SqlType::SmallInt, nullable: true },
            varchar_col("COLUMN_NAME", 128),
            TypedColumn { name: "DATA_TYPE".into(), sql_type: SqlType::SmallInt, nullable: false },
            varchar_col("TYPE_NAME", 128),
            int_col("PRECISION"),
            int_col("LENGTH"),
            TypedColumn { name: "SCALE".into(), sql_type: SqlType::SmallInt, nullable: true },
            TypedColumn { name: "PSEUDO_COLUMN".into(), sql_type: SqlType::SmallInt, nullable: true },
        ],
        rows,
    ))
}

fn exec_sp_table_privileges(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let pat = sproc_opt_str(params, &["@table_name"], 0);
    let owner = sproc_opt_str(params, &["@table_owner"], 1);
    let cat = engine.catalog.lock().unwrap();
    let mut rows = Vec::new();
    for t in cat.list_tables_in_db(&session.current_db, None) {
        if !matches_sql_pattern(&t.name, pat.as_deref()) || !matches_sql_pattern(&t.schema, owner.as_deref()) {
            continue;
        }
        // ponytail: reporta só o dono (dbo); GRANTs explícitos não são consultados.
        for p in ["DELETE", "INSERT", "REFERENCES", "SELECT", "UPDATE"] {
            rows.push(vec![
                SqlValue::String(session.current_db.clone()),
                SqlValue::String(t.schema.clone()),
                SqlValue::String(t.name.clone()),
                SqlValue::String("dbo".into()),
                SqlValue::String("dbo".into()),
                SqlValue::String(p.into()),
                SqlValue::String("YES".into()),
            ]);
        }
    }
    Ok(w3_result(
        vec![
            varchar_col("TABLE_QUALIFIER", 128),
            varchar_col("TABLE_OWNER", 128),
            varchar_col("TABLE_NAME", 128),
            varchar_col("GRANTOR", 128),
            varchar_col("GRANTEE", 128),
            varchar_col("PRIVILEGE", 32),
            varchar_col("IS_GRANTABLE", 3),
        ],
        rows,
    ))
}

fn exec_sp_databases(engine: &Engine) -> CasResult<ExecResult> {
    let cat = engine.catalog.lock().unwrap();
    let rows = cat
        .list_databases()
        .into_iter()
        .map(|d| {
            vec![
                SqlValue::String(d.name),
                SqlValue::I32(8192),
                SqlValue::Null,
            ]
        })
        .collect();
    let mut out = ExecResult::default();
    out.push_result_set(ResultSet {
        columns: vec![
            TypedColumn { name: "DATABASE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
            TypedColumn { name: "DATABASE_SIZE".into(), sql_type: SqlType::Int, nullable: true },
            TypedColumn { name: "REMARKS".into(), sql_type: SqlType::VarChar { max: Some(254) }, nullable: true },
        ],
        rows,
    });
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_who(engine: &Engine, session: &SessionState, who2: bool) -> CasResult<ExecResult> {
    let mut sessions = engine.diag.list_sessions();
    if !crate::sec::sees_all_sessions(engine, session) {
        sessions.retain(|s| s.session_id as u16 == session.session_id);
    }
    let nv = |n: &str, m: u32| TypedColumn {
        name: n.into(),
        sql_type: SqlType::NVarChar { max: Some(m as _) },
        nullable: true,
    };
    let columns = if who2 {
        vec![
            nv("SPID", 5),
            nv("Status", 30),
            nv("Login", 128),
            nv("HostName", 128),
            nv("BlkBy", 5),
            nv("DBName", 128),
            nv("Command", 16),
            int_col("CPUTime"),
            int_col("DiskIO"),
            nv("LastBatch", 20),
            nv("ProgramName", 128),
            TypedColumn { name: "SPID".into(), sql_type: SqlType::SmallInt, nullable: true },
            int_col("REQUESTID"),
        ]
    } else {
        vec![
            TypedColumn { name: "spid".into(), sql_type: SqlType::SmallInt, nullable: false },
            TypedColumn { name: "ecid".into(), sql_type: SqlType::SmallInt, nullable: false },
            nv("status", 30),
            nv("loginame", 128),
            nv("hostname", 128),
            nv("blk", 5),
            nv("dbname", 128),
            nv("cmd", 16),
            int_col("request_id"),
        ]
    };
    let rows = sessions
        .into_iter()
        .map(|s| {
            let cmd = if s.session_id as u16 == session.session_id { "SELECT" } else { "AWAITING COMMAND" };
            if who2 {
                vec![
                    SqlValue::String(format!("{:>5}", s.session_id)),
                    SqlValue::String(s.status),
                    SqlValue::String(s.login_name),
                    SqlValue::String(s.host_name),
                    SqlValue::String("  .".into()),
                    SqlValue::String(s.database_name),
                    SqlValue::String(cmd.into()),
                    SqlValue::I32(s.cpu_time_ms as i32),
                    SqlValue::I32((s.reads + s.writes) as i32),
                    SqlValue::String(s.last_request_start.format("%m/%d %H:%M:%S").to_string()),
                    SqlValue::String(s.program_name),
                    SqlValue::I16(s.session_id as i16),
                    SqlValue::I32(0),
                ]
            } else {
                vec![
                    SqlValue::I16(s.session_id as i16),
                    SqlValue::I16(0),
                    SqlValue::String(s.status),
                    SqlValue::String(s.login_name),
                    SqlValue::String(s.host_name),
                    SqlValue::String("  0".into()),
                    SqlValue::String(s.database_name),
                    SqlValue::String(cmd.into()),
                    SqlValue::I32(0),
                ]
            }
        })
        .collect();
    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

// O nome declarado pode vir qualificado. O restante da definição (inclusive comentários) fica intacto.
fn rename_in_definition(def: &str, old: &str, new: &str) -> String {
    use cassql_sql_lexer::Token;
    let Ok(tokens) = crate::tokenize_spanned(def) else { return def.into() };
    if !tokens.first().is_some_and(|t| matches!(t.token, Token::Create | Token::Alter)) {
        return def.into();
    }
    let mut header = tokens.iter().skip_while(|t| !matches!(t.token, Token::View | Token::Procedure | Token::Proc | Token::Function | Token::Trigger));
    header.next();
    let Some(mut name) = header.next() else { return def.into() };
    while let Some(dot) = header.next().filter(|t| t.token == Token::Dot) {
        name = header.next().unwrap_or(dot);
        if name.token == Token::Dot {
            name = header.next().unwrap_or(name);
        }
    }
    let declared = match &name.token {
        Token::Ident(s) | Token::QuotedIdent(s) => Some(s.as_str()),
        token => token.keyword_str(),
    };
    if !declared.is_some_and(|name| name.eq_ignore_ascii_case(old)) {
        return def.into();
    }
    let start = def.char_indices().nth(name.span.offset).map_or(def.len(), |(i, _)| i);
    let end = def[start..].char_indices().nth(name.span.len).map_or(def.len(), |(i, _)| start + i);
    format!("{}[{}]{}", &def[..start], new.replace(']', "]]"), &def[end..])
}

/// Antes de mudar qualquer coisa, inclusive as permissões. `names`: a tabela da coluna ou do índice, ou o objeto e o nome novo dele.
fn check_new_name(cat: &cassql_catalog::CatalogManager, names: &[(String, String, String)], kind: &str, (old, new): (&str, &str)) -> CasResult<()> {
    if new.is_empty() || names.get(1).is_some_and(|(_, _, name)| name.is_empty()) {
        return Err(CasError::Sql { number: 15004, message: "Name cannot be NULL.".into() });
    }
    let (db, schema, name) = &names[0];
    let table = cat.get_table_in_db(db, schema, name);
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    // Sem isto, a limpeza depois do erro tiraria as permissões de quem já tem o nome novo.
    let found = match kind {
        "COLUMN" => table.is_some_and(|t| t.columns.iter().any(|c| same(&c.name, old))),
        "INDEX" => table.is_some_and(|t| t.indexes.iter().any(|i| same(&i.name, old))),
        _ => names.len() == 1 || cat.object_name_taken(db, schema, name),
    };
    if !found {
        let (number, message) = if names.len() == 1 {
            (15248, format!("Either the parameter @objname is ambiguous or the claimed @objtype ({kind}) is wrong."))
        } else {
            (15225, format!("No item by the name of '{name}' could be found in the current database '{db}', given that @itemtype was input as '(null)'."))
        };
        return Err(CasError::Sql { number, message });
    }
    let used = match (kind, table) {
        ("COLUMN", Some(t)) => !same(old, new) && t.columns.iter().any(|c| same(&c.name, new)),
        // O índice de uma restrição tem o nome dela, que é o de um objeto do schema.
        ("INDEX", Some(t)) => !same(old, new) && (t.indexes.iter().any(|i| same(&i.name, new))
            || (t.indexes.iter().any(|i| same(&i.name, old) && (i.is_primary_key || i.is_unique_constraint)) && cat.object_name_taken(db, schema, new))),
        _ => names.get(1).is_some_and(|(_, s, n)| !(same(s, schema) && same(n, name)) && (cat.object_name_taken(db, s, n)
            // PRIMARY KEY e UNIQUE levam o nome do índice delas, que não se repete na tabela.
            || cat.constraint_table(db, schema, name).is_some_and(|t| t.indexes.iter().any(|i| same(&i.name, n))
                && t.indexes.iter().any(|i| same(&i.name, name) && (i.is_primary_key || i.is_unique_constraint))))),
    };
    if used {
        let what = if matches!(kind, "COLUMN" | "INDEX") { kind } else { "object" };
        return Err(CasError::Sql {
            number: 15335,
            message: format!("Error: The new name '{new}' is already in use as a {what} name and would cause a duplicate that is not permitted."),
        });
    }
    Ok(())
}

/// O índice tem o nome também no armazenamento.
fn sync_renamed(cat: &mut cassql_catalog::CatalogManager, db: &str, schema: &str, table: &str) -> CasResult<()> {
    cat.get_table_in_db(db, schema, table).cloned().map_or(Ok(()), |t| crate::sync_indexes(cat, &t))
}

fn sp_rename_other(
    cat: &mut cassql_catalog::CatalogManager,
    cur_db: &str,
    old_name: &str,
    new_name: &str,
    obj_type: Option<&str>,
) -> CasResult<Option<String>> {
    let kind = obj_type.unwrap_or("OBJECT").trim().to_ascii_uppercase();
    let new_name = new_name.trim().trim_matches(|c| c == '[' || c == ']').to_string();
    let caution = "Caution: Changing any part of an object name could break scripts and stored procedures.".to_string();
    let missing = |what: &str| CasError::Sql {
        number: 15248,
        message: format!(
            "Either the parameter @objname is ambiguous or the claimed @objtype ({}) is wrong.",
            what
        ),
    };
    if kind == "INDEX" {
        // 'tabela.indice' ou 'schema.tabela.indice'
        let clean = old_name.replace(['[', ']'], "");
        let parts: Vec<&str> = clean.split('.').collect();
        let (schema, table, idx) = match parts.as_slice() {
            [t, i] => ("dbo", *t, *i),
            [s, t, i] => (*s, *t, *i),
            _ => return Err(missing("INDEX")),
        };
        let mut meta = cat
            .get_index(cur_db, schema, table, idx)
            .cloned()
            .ok_or_else(|| missing("INDEX"))?;
        if meta.is_primary_key || meta.is_unique_constraint {
            // índice de constraint: renomeia a constraint junto
            let cons = cat
                .get_table_in_db(cur_db, schema, table)
                .is_some_and(|t| t.constraints.iter().any(|c| c.name.eq_ignore_ascii_case(idx)));
            if cons {
                cat.rename_constraint_in_db(cur_db, schema, table, idx, &new_name)?;
                sync_renamed(cat, cur_db, schema, table)?;
                return Ok(Some(caution));
            }
        }
        cat.drop_index_in_db(cur_db, schema, table, idx)?;
        meta.name = new_name;
        cat.create_index_in_db(cur_db, meta)?;
        sync_renamed(cat, cur_db, schema, table)?;
        return Ok(Some(caution));
    }
    if kind != "OBJECT" {
        return Ok(None);
    }
    let (db, schema, name) = crate::eval::resolve_three_part_str(cur_db, old_name);
    if let Some(t) = cat.get_table_in_db(&db, &schema, &name) {
        let _ = t;
        return Ok(None); // tabela: caminho existente
    }
    if cat.rename_module_in_db(&db, &schema, &name, &new_name, |def| rename_in_definition(def, &name, &new_name))? {
        return Ok(Some(caution));
    }
    // constraint: procura em todas as tabelas do schema
    let found = cat
        .list_tables_in_db(&db, Some(&schema))
        .into_iter()
        .find(|t| t.constraints.iter().any(|c| c.name.eq_ignore_ascii_case(&name)))
        .map(|t| t.name.clone());
    if let Some(table) = found {
        cat.rename_constraint_in_db(&db, &schema, &table, &name, &new_name)?;
        sync_renamed(cat, &db, &schema, &table)?;
        return Ok(Some(caution));
    }
    Ok(None)
}

/// Nome atual, nome novo e tipo de `sp_rename`, por nome ou posição.
pub(crate) fn rename_args(params: &[(Option<String>, SqlValue, bool)]) -> CasResult<(String, String, Option<String>)> {
    if params.len() > 3 {
        return Err(CasError::Sql { number: 8144, message: "Procedure or function sp_rename has too many arguments specified.".into() });
    }
    let find = |name: &str, pos: usize| params.iter()
        .find(|(n, _, _)| n.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name)))
        .or_else(|| params.get(pos).filter(|(n, _, _)| n.is_none()))
        .map(|(_, v, _)| v.clone());
    // CAT: o SMO envia '[dbo].[pai]' (Table.Rename); tira os colchetes antes de resolver.
    let need = |name: &str, pos: usize| {
        find(name, pos).map(|v| v.to_string_repr().replace(['[', ']'], "")).ok_or_else(|| CasError::Sql {
            number: 201, message: format!("Procedure or function 'sp_rename' expects parameter '{name}', which was not supplied."),
        })
    };
    let kind = find("@objtype", 2).filter(|v| !v.is_null()).map(|v| v.to_string_repr());
    if find("@newname", 1).is_some_and(|v| v.is_null()) {
        return Err(CasError::Sql { number: 15223, message: "Error: The input parameter 'NewName' is not allowed to be null.".into() });
    }
    Ok((need("@objname", 0)?, need("@newname", 1)?, kind))
}

fn exec_sp_rename(
    engine: &Engine,
    session: &mut SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let (old_name, new_name, obj_type) = rename_args(params)?;

    let kind = obj_type.as_deref().unwrap_or("OBJECT").trim().to_ascii_uppercase();
    let whole = kind == "OBJECT" || kind == "TABLE";
    // COLUMN e INDEX: a tabela é o que vem antes do último ponto. Partes vazias saem, como em `rename_object`.
    let target = if whole {
        old_name.clone()
    } else {
        let parts: Vec<&str> = old_name.split('.').map(str::trim).filter(|s| !s.is_empty()).collect();
        parts[..parts.len().saturating_sub(1)].join(".")
    };
    let (db, schema, name) = crate::eval::resolve_three_part_str(&session.current_db, &target);
    let mut names = vec![(db.clone(), schema.clone(), name.clone())];
    let mut moved_to = None;
    if whole {
        let new = new_name.trim();
        // Só na tabela o ponto separa o schema novo; nos demais objetos faz parte do nome.
        let is_table = kind == "TABLE" || engine.catalog.lock().unwrap().table_exists_in_db(&db, &schema, &name);
        let (new_schema, new) = new.rsplit_once('.').filter(|(s, _)| is_table && !s.trim().is_empty()).unwrap_or((&schema, new));
        moved_to = Some(new_schema.trim()).filter(|s| !s.eq_ignore_ascii_case(&schema));
        names.push((db.clone(), new_schema.trim().to_string(), new.trim().to_string()));
    }
    crate::sec::check_rename(engine, session, (&db, &schema, &name), moved_to)?;
    crate::ensure_session_can_write(engine, session)?;
    crate::check_writable(engine, session, &db)?;
    if whole {
        crate::ledger::check_function_in_use(&engine.catalog.lock().unwrap(), &db, &schema, &name, 15336)?;
    }
    let frozen_index = kind == "INDEX"
        && engine.catalog.lock().unwrap().get_table_in_db(&db, &schema, &name).is_some_and(crate::ledger::frozen);
    if !frozen_index && crate::ledger::object_is_ledger(&engine.catalog.lock().unwrap(), &db, &schema, &name) {
        crate::ledger::rename(engine, session, (&db, &schema, &name), new_name.trim(), &kind,
            old_name.rsplit('.').next().unwrap_or_default().trim().trim_matches(['[', ']']))?;
        let mut out = ExecResult { message: format!("Objeto Ledger '{old_name}' renomeado para '{new_name}'."), ..Default::default() };
        out.push_info(out.message.clone());
        return Ok(out);
    }
    let mut lock_names = names.clone();
    if kind == "INDEX" {
        let old = old_name.rsplit('.').next().unwrap_or_default().trim();
        lock_names.extend([old, new_name.trim()].map(|n| (db.clone(), schema.clone(), n.to_string())));
    }
    // A restrição faz parte da imagem da tabela dela.
    let _locks = crate::lock_objects(engine, session, &lock_names, |cat| {
        cat.storage_key_for(&db, &schema, &name).or_else(|| cat.constraint_table(&db, &schema, &name).map(|t| t.storage_key)).into_iter().collect()
    })?;
    if let Some(table) = engine.catalog.lock().unwrap().get_table_in_db(&db, &schema, &name) {
        if !frozen_index { table.ensure_user_writable()?; }
    }
    if crate::sec::permissions_outdated(engine, session) {
        crate::sec::check_rename(engine, session, (&db, &schema, &name), moved_to)?;
    }
    let capture = |cat: &cassql_catalog::CatalogManager| {
        if whole {
            let mut snaps = crate::rename_capture(cat, &db, &schema, &name, &schema, new_name.trim());
            if !cat.table_exists_in_db(&db, &schema, &name) {
                snaps.extend(cat.constraint_table(&db, &schema, &name).map(|t| cat.ddl_capture(&db, &t.schema, &t.name)));
            }
            return snaps;
        }
        vec![cat.ddl_capture(&db, &schema, &name)]
    };
    let column = (kind == "COLUMN").then(|| (old_name.rsplit('.').next().unwrap_or_default().trim(), new_name.trim()));
    // Acquire catalog lock ONCE for pre-capture + atomic catalog rename (no drop-and-reacquire race).
    let mut cat = engine.catalog.lock().unwrap();
    check_new_name(&cat, &names, &kind, (old_name.rsplit('.').next().unwrap_or_default().trim(), new_name.trim()))?;
    if kind == "OBJECT" {
        crate::lock_view_triggers(engine, session.current_txn.or(_locks.own), &cat, &db, &schema, &name)?;
    }
    crate::carry_permissions(engine, &cat, session.current_txn, &names, column)?;
    let renamed = crate::with_catalog_undo(engine, session.current_txn, &mut cat, capture, |cat| {
        rename_object(cat, session, &old_name, &new_name, obj_type.as_deref())
    });
    let (msg, is_table) = match renamed {
        Ok(done) => done,
        Err(error) => {
            // O nome novo não fica com as permissões levadas antes.
            drop(cat);
            let cleaned = match column.filter(|(old, new)| !old.eq_ignore_ascii_case(new)) {
                Some((_, new)) => engine.auth.change_column_permissions(&db, &format!("{schema}.{name}"), new, None),
                None => crate::forget_permissions(engine, session.current_txn, &names[1..]),
            };
            if let Err(error) = cleaned {
                tracing::error!(%error, "O sp_rename falhou, e o nome novo pode ter ficado com uma cópia das permissões do antigo");
            }
            return Err(error);
        }
    };
    if let Some((old, _)) = column.filter(|(old, new)| !old.eq_ignore_ascii_case(new)) {
        engine.auth.change_column_permissions(&db, &format!("{schema}.{name}"), old, None)?;
    }
    let mut out = ExecResult {
        return_status: Some(0),
        ..Default::default()
    };
    if is_table {
        out.push_result_set(string_table_to_result_set(
            vec!["Message".into()],
            vec![vec![msg]],
        ));
    } else {
        out.message = msg.clone();
        out.info_messages.push(msg);
    }
    Ok(out)
}

/// Troca o nome e devolve a mensagem, e se o objeto é tabela ou coluna.
fn rename_object(
    cat: &mut cassql_catalog::CatalogManager,
    session: &SessionState,
    old_name: &str,
    new_name: &str,
    obj_type: Option<&str>,
) -> CasResult<(String, bool)> {
    // ADM: INDEX / view / procedure / function / trigger / constraint
    if let Some(msg) = sp_rename_other(cat, &session.current_db, old_name, new_name, obj_type)? {
        return Ok((msg, false));
    }

    // Atomic TABLE / OBJECT / COLUMN rename in session.current_db under the same catalog lock
    let kind = obj_type
        .unwrap_or("OBJECT")
        .trim()
        .to_ascii_uppercase();
    let msg = match kind.as_str() {
        "OBJECT" | "TABLE" => {
            let (db, old_sch, old_tbl) =
                crate::eval::resolve_three_part_str(&session.current_db, old_name);
            let new_trimmed = new_name.trim();
            let (target_sch, target_tbl) = match new_trimmed.rsplit_once('.') {
                Some((s, t)) if !s.trim().is_empty() => (s.trim().to_string(), t.trim().to_string()),
                _ => (old_sch.clone(), new_trimmed.to_string()),
            };
            let (os, on, ns, nn) =
                cat.rename_table_in_db(&db, &old_sch, &old_tbl, &target_sch, &target_tbl)?;
            format!(
                "Caution: Changing any part of an object name could break scripts and stored procedures. Renamed '{}.{}' to '{}.{}'.",
                os, on, ns, nn
            )
        }
        "COLUMN" => {
            let parts: Vec<&str> = old_name
                .split('.')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let (db, schema, tbl, old_col) = match parts.as_slice() {
                [tbl, col] => (
                    session.current_db.clone(),
                    "dbo".to_string(),
                    (*tbl).to_string(),
                    (*col).to_string(),
                ),
                [sch, tbl, col] => (
                    session.current_db.clone(),
                    (*sch).to_string(),
                    (*tbl).to_string(),
                    (*col).to_string(),
                ),
                [db, sch, tbl, col] => (
                    (*db).to_string(),
                    (*sch).to_string(),
                    (*tbl).to_string(),
                    (*col).to_string(),
                ),
                _ => {
                    return Err(CasError::Invalid(format!(
                        "sp_rename COLUMN expects 'table.column' or 'schema.table.column', got '{}'",
                        old_name
                    )));
                }
            };
            if let Some(index) = cat.get_table_in_db(&db, &schema, &tbl).and_then(|table| {
                table.indexes.iter().filter_map(|index| index.filter_expr.as_ref().map(|filter| (index, filter)))
                    .find(|(_, filter)| crate::tokenize_spanned(filter).is_ok_and(|tokens| tokens.iter().any(|token|
                        matches!(&token.token, crate::Token::Ident(name) | crate::Token::QuotedIdent(name) if name.eq_ignore_ascii_case(&old_col)))))
            }) {
                return Err(CasError::Sql { number: 15336, message: format!(
                    "Cannot rename column '{old_col}' because filtered index '{}' depends on it.", index.0.name) });
            }
            let (sch, tn, oc, nc) =
                cat.rename_column_in_db(&db, &schema, &tbl, &old_col, new_name)?;
            format!(
                "Caution: Changing any part of an object name could break scripts and stored procedures. Renamed column '{}.{}.{}' to '{}'.",
                sch, tn, oc, nc
            )
        }
        _ => {
            return Err(CasError::Invalid(format!(
                "unsupported sp_rename object_type '{}'",
                kind
            )));
        }
    };

    Ok((msg, true))
}

fn exec_sp_getapplock(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let resource = find_param_by_name_or_pos(params, "@resource", 0)
        .map(|v| v.to_string_repr())
        .ok_or_else(|| CasError::Invalid("sp_getapplock requires @Resource".into()))?;
    let mode_str = find_param_by_name_or_pos(params, "@lockmode", 1)
        .map(|v| v.to_string_repr())
        .unwrap_or_else(|| "Exclusive".into());
    let timeout_ms = find_param_by_name_or_pos(params, "@locktimeout", 3)
        .and_then(|v| v.to_i64().ok())
        .unwrap_or(session.lock_timeout);

    let mode = match mode_str.to_ascii_lowercase().as_str() {
        "shared" => LockMode::Shared,
        "update" => LockMode::Update,
        "intentshared" => LockMode::IntentShared,
        "intentexclusive" => LockMode::IntentExclusive,
        _ => LockMode::Exclusive,
    };

    let owner = applock_owner(session, params, 2);
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    lm.register_txn(owner, session.deadlock_priority);
    lm.register_session(owner, session.session_id);
    // Uma espera só: quem sai da fila e volta perde a vez e forma ciclo falso com quem estava atrás.
    let wait = cassql_core::det::lock_timeout_ms(u64::try_from(timeout_ms).unwrap_or(u64::MAX));
    let rc = match lm.acquire_checked(owner, LockResource::AppLock(resource), mode, wait, &crate::lock_wait_check(engine, session)) {
        Ok(grant) => i32::from(grant.waited),
        Err(CasError::Sql { number: 1222, .. }) => -1,
        Err(CasError::Sql { number: 1205, .. }) => -3,
        Err(e) => return Err(e),
    };
    Ok(ExecResult {
        return_status: Some(rc),
        ..Default::default()
    })
}

fn exec_sp_releaseapplock(
    engine: &Engine,
    session: &SessionState,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let resource = find_param_by_name_or_pos(params, "@resource", 0)
        .map(|v| v.to_string_repr())
        .ok_or_else(|| CasError::Invalid("sp_releaseapplock requires @Resource".into()))?;
    let owner = applock_owner(session, params, 1);
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let released = lm.release(owner, &LockResource::AppLock(resource));
    Ok(ExecResult {
        return_status: Some(if released { 0 } else { -999 }),
        ..Default::default()
    })
}

fn applock_owner(session: &SessionState, params: &[(Option<String>, SqlValue, bool)], position: usize) -> TxnId {
    let session_owner = session_applock_owner(session.session_id);
    if find_param_by_name_or_pos(params, "@lockowner", position)
        .is_some_and(|value| value.to_string_repr().eq_ignore_ascii_case("Session"))
    {
        session_owner
    } else {
        session.current_txn.unwrap_or(session_owner)
    }
}

/// Dono da trava pedida fora de transação. O bit alto fica fora da faixa dos ids de transação, então o COMMIT não a solta.
pub fn session_applock_owner(session_id: u16) -> TxnId {
    TxnId(0x8000_0000_0000_0000 | (session_id as u64))
}

/// CAT: `sp_addextendedproperty / sp_updateextendedproperty / sp_dropextendedproperty` (designer "Description" de coluna).
/// Gancho mínimo em cassql-exec; a lógica de catálogo vive em `CatalogManager::*_extended_property`.
fn exec_cat_extended_property(
    engine: &Engine,
    session: &SessionState,
    which: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    // parâmetros posicionais do SQL Server: name, value, l0type, l0name, l1type, l1name, l2type, l2name
    let get = |n: &str, pos: usize| -> Option<String> {
        let v = find_param_by_name_or_pos(params, &format!("@{}", n), pos)?;
        if v.is_null() { None } else { Some(v.to_string_repr()) }
    };
    let drop_kind = which == "sp_dropextendedproperty";
    // sp_dropextendedproperty não tem @value: os níveis começam na posição 1.
    let shift = if drop_kind { 0 } else { 1 };
    let name = get("name", 0).ok_or_else(|| CasError::Invalid("@name is required".into()))?;
    let value = if drop_kind { String::new() } else { get("value", 1).unwrap_or_default() };
    let l = |n: &str, p: usize| get(n, p + shift);
    let (t0, n0, t1, n1, t2, n2) = (
        l("level0type", 1),
        l("level0name", 2),
        l("level1type", 3),
        l("level1name", 4),
        l("level2type", 5),
        l("level2name", 6),
    );
    // db_owner e db_ddladmin em qualquer objeto; os demais, só em objeto com ALTER ou CONTROL (Learn, Permissions). Antes qualquer
    // login gravava propriedade em qualquer objeto (NEO4A r18)
    crate::sec::check_extended_property(engine, session, (t0.as_deref(), n0.as_deref()), (t1.as_deref(), n1.as_deref()))?;
    crate::ensure_session_can_write(engine, session)?;
    crate::check_writable(engine, session, &session.current_db)?;
    // A mesma trava do DDL do objeto: sem ela, o ROLLBACK dele apagaria o que se confirmasse aqui.
    let db = session.current_db.clone();
    let named = |n: &Option<String>| n.clone().filter(|n| !n.is_empty());
    let object = named(&t1).and(named(&n1)).map(|name| (named(&n0).unwrap_or_else(|| "dbo".into()), name));
    let mut names = vec![match &object {
        Some((schema, name)) => (db.clone(), schema.clone(), name.clone()),
        None => (db.clone(), String::new(), String::new()),
    }];
    if let Some((schema, _)) = &object {
        if t2.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("CONSTRAINT")) {
            names.extend(named(&n2).map(|name| (db.clone(), schema.clone(), name)));
        }
    }
    let _locks = crate::lock_objects(engine, session, &names, |cat| {
        let Some((schema, name)) = &object else { return Vec::new() };
        // O gatilho sai com a tabela dele, e a restrição volta com a dela.
        let trigger = cat.get_trigger_in_db(&db, schema, name).map(|t| (t.table_schema.clone(), t.table_name.clone()));
        let owner = cat.list_tables_in_db(&db, Some(schema)).into_iter()
            .find(|t| t.constraints.iter().any(|c| c.name.eq_ignore_ascii_case(name))).map(|t| t.storage_key);
        cat.storage_key_for(&db, schema, name).into_iter()
            .chain(trigger.and_then(|(schema, table)| cat.storage_key_for(&db, &schema, &table)))
            .chain(owner)
            .collect()
    })?;
    crate::sec::check_extended_property(engine, session, (t0.as_deref(), n0.as_deref()), (t1.as_deref(), n1.as_deref()))?;
    let mut cat = engine.catalog.lock().unwrap();
    let (class, major_id, minor_id) = cat.resolve_extended_property_target(
        &session.current_db,
        [(t0.as_deref(), n0.as_deref()), (t1.as_deref(), n1.as_deref()), (t2.as_deref(), n2.as_deref())],
    )?;
    let p = cassql_catalog::ExtendedPropertyMeta {
        database: session.current_db.clone(),
        class,
        major_id,
        minor_id,
        name,
        value,
    };
    crate::with_catalog_undo(engine, session.current_txn, &mut cat, |cat| vec![cat.ddl_capture_property(&p)], |cat| match which {
        "sp_addextendedproperty" => cat.add_extended_property(p.clone()),
        "sp_updateextendedproperty" => cat.update_extended_property(p.clone()),
        _ => cat.drop_extended_property(&p),
    })?;
    Ok(ExecResult {
        return_status: Some(0),
        ..Default::default()
    })
}

fn find_param_by_name_or_pos<'a>(
    params: &'a [(Option<String>, SqlValue, bool)],
    name: &str,
    pos: usize,
) -> Option<&'a SqlValue> {
    params
        .iter()
        .find(|(n, _, _)| {
            n.as_deref()
                .map(|s| s.eq_ignore_ascii_case(name))
                .unwrap_or(false)
        })
        .or_else(|| params.get(pos))
        .map(|(_, v, _)| v)
}

// ============================================================================
// User-Defined Functions (Scalar & Table-Valued UDFs)
// ============================================================================

/// Tabela vazia de um tipo de tabela; o `object_id` diz de que tipo a variável é.
fn table_type_meta(name: &str, ut: &cassql_catalog::UserTypeMeta) -> cassql_catalog::TableMeta {
    let mut meta = crate::build_temp_table_meta(name, &[], &[], "tempdb");
    meta.object_id = ut.object_id;
    meta.columns = ut.columns.clone();
    meta.constraints = ut.constraints.clone();
    meta
}

fn check_function_table_declaration(session: &SessionState, name: &str) -> CasResult<()> {
    if session.readonly_function_tables.contains(&name.to_ascii_lowercase()) {
        return Err(CasError::Sql { number: 134, message: format!("A variável '{}' já foi declarada.", name) });
    }
    Ok(())
}

/// Parâmetros de tipo de tabela de função: a tabela da variável passada muda de nome durante a chamada
/// (sem cópia, o parâmetro é READONLY); `DEFAULT` entra vazio. `arg` devolve o argumento escrito na posição.
pub(crate) fn with_table_args<'a, T>(
    engine: &Engine, session: &mut SessionState, udf: &FunctionMeta, arg: impl Fn(usize) -> Option<&'a Expr>,
    values: &[SqlValue], run: impl FnOnce(&mut SessionState) -> CasResult<T>,
) -> CasResult<T> {
    let duplicate = |name: &str| CasError::Sql { number: 134, message: format!("A variável '{}' já foi declarada.", name) };
    let mut binds = Vec::new();
    for (idx, pdef) in udf.params.iter().enumerate() {
        let type_name = pdef.type_name.replace(['[', ']'], "");
        if SqlType::from_name(type_name.split('(').next().unwrap_or("")).is_some() { continue; }
        let parts: Vec<&str> = type_name.split('.').collect();
        let (sch, nm) = if parts.len() >= 2 { (Some(parts[parts.len() - 2]), parts[parts.len() - 1]) } else { (None, parts[0]) };
        let Some(ut) = engine.catalog.lock().unwrap().find_user_type(&udf.database, sch, nm).filter(|ut| ut.is_table_type).cloned() else { continue };
        let source = match arg(idx) {
            Some(Expr::Default) => None,
            Some(expr) => {
                let variable = match expr { Expr::Variable(v) => Some(v.to_ascii_lowercase()), _ => None };
                let table = variable.as_ref().and_then(|v| session.temp_tables.get(v));
                if !table.is_some_and(|(meta, _)| meta.object_id == ut.object_id) {
                    let given = if table.is_some() { "table" } else if values.get(idx).is_some_and(SqlValue::is_null) { "NULL" } else { "scalar" };
                    return Err(CasError::Sql { number: 206, message: format!("Operand type clash: {given} is incompatible with {}", ut.name) });
                }
                // A função de tabela em linha não pede EXECUTE no tipo.
                if udf.kind != cassql_catalog::FunctionKind::InlineTable { crate::sec::check_table_type(engine, session, &ut)?; }
                variable
            }
            None => return Err(CasError::Sql { number: 313, message: format!("An insufficient number of arguments were supplied for the procedure or function {}.", udf.name) }),
        };
        let param = pdef.name.to_ascii_lowercase();
        if binds.iter().any(|(name, _, _)| name == &param) { return Err(duplicate(&pdef.name)); }
        binds.push((param, source, ut));
    }
    let _cache = crate::eval::SubqIsolated::enter();
    // Variáveis de tabela têm o mesmo escopo local das variáveis escalares da função.
    let mut caller_tables: TableVariables = session.temp_tables.extract_if(|name, _| name.starts_with('@')).collect();
    let mut tables: Vec<(cassql_catalog::TableMeta, Vec<Vec<SqlValue>>)> = Vec::with_capacity(binds.len());
    let mut moved = Vec::new();
    for (param, source, ut) in &binds {
        let table = match source {
            None => (table_type_meta(param, ut), Vec::new()),
            Some(v) => match caller_tables.remove(v) {
                Some(table) => {
                    moved.push((v.clone(), tables.len()));
                    table
                }
                // a mesma variável em dois parâmetros: só aqui há cópia
                None => tables[moved.iter().find(|(name, _)| name == v).map_or(0, |(_, i)| *i)].clone(),
            },
        };
        tables.push(table);
    }
    for ((param, _, _), table) in binds.iter().zip(tables) {
        session.temp_tables.insert(param.clone(), table);
    }
    let readonly = binds.iter().map(|(param, _, _)| param.clone()).collect();
    let caller_readonly = std::mem::replace(&mut session.readonly_function_tables, readonly);
    let result = run(session);
    session.readonly_function_tables = caller_readonly;
    for (source, i) in moved {
        if let Some(table) = session.temp_tables.remove(&binds[i].0) { caller_tables.insert(source, table); }
    }
    session.temp_tables.retain(|name, _| !name.starts_with('@'));
    session.temp_tables.extend(caller_tables);
    result
}
pub fn exec_scalar_udf(
    engine: &Engine,
    session: &mut SessionState,
    udf: &FunctionMeta,
    args: &[SqlValue],
) -> CasResult<SqlValue> {
    if udf.external.is_some() && args.len() != udf.params.len() {
        return Err(CasError::Sql { number: 313, message: "Número de argumentos incorreto para a função CLR.".into() });
    }
    if session.proc_depth >= MAX_PROC_DEPTH {
        return Err(CasError::Sql {
            number: 217,
            message: "Maximum function nesting level exceeded.".into(),
        });
    }
    let mut local_vars = HashMap::new();
    for (idx, pdef) in udf.params.iter().enumerate() {
        let ptype = parse_sql_type_str(&pdef.type_name);
        let raw = args.get(idx).cloned().unwrap_or(SqlValue::Null);
        if let Some(ty) = crate::clr::find_named_udt(engine, &udf.database, &pdef.type_name) {
            let raw = if matches!(&raw, SqlValue::String(s) if s == DEFAULT_ARG_MARK) {
                match pdef.default_sql.as_deref() {
                    Some(d) => eval_param_default(engine, session, d, &ptype)?,
                    None => SqlValue::Null,
                }
            } else { raw };
            if udf.external.is_some() {
                local_vars.insert(pdef.name.to_ascii_lowercase(), raw);
                continue;
            }
            let value = crate::clr::coerce_udt(engine, session, &ty, raw)?;
            note_clr_type(&mut local_vars, &pdef.name, &ty)?;
            local_vars.insert(pdef.name.to_ascii_lowercase(), value);
            continue;
        }
        let coerced = if matches!(&raw, SqlValue::String(s) if s == DEFAULT_ARG_MARK) {
            // RT2: DEFAULT explicito.
            match pdef.default_sql.as_deref() {
                Some(d) => eval_param_default(engine, session, d, &ptype)?,
                None => SqlValue::Null,
            }
        } else if raw.is_null() {
            SqlValue::Null
        } else if udf.external.is_some() {
            raw
        } else {
            implicit_convert(&raw, &ptype).unwrap_or(raw)
        };
        if matches!(ptype, SqlType::NChar { .. } | SqlType::NVarChar { .. })
            || (cassql_catalog::has_clr_types() && udf.external.is_none())
        {
            note_var_type(&mut local_vars, &pdef.name, &ptype);
        }
        note_param_type(&mut local_vars, &pdef.name, &ptype);
        local_vars.insert(pdef.name.to_ascii_lowercase(), coerced);
    }

    if udf.external.is_some() {
        let values = udf.params.iter().map(|p| local_vars.remove(&p.name.to_ascii_lowercase()).unwrap_or(SqlValue::Null)).collect();
        return crate::clr::scalar(engine, session, udf, values);
    }

    let body_stmts = parse_sql(&preprocess_sql_with_catalog(engine, session, &udf.body_sql))?;
    let saved_vars = std::mem::replace(&mut session.variables, local_vars);
    session.proc_depth += 1;
    session.strict_depth += 1;
    let mut out = ExecResult::default();
    let set_scope = session.set_scope_save(); // RT2
    let results = session.results;
    session.function_depth += 1;
    let outer_scope = session.enter_function_temp_scope();
    let flow_res = exec_statements(engine, session, &body_stmts, Some(&udf.body_sql), &mut out);
    session.leave_function_temp_scope(outer_scope);
    session.function_depth -= 1;
    session.results = results; // a saída da função é descartada
    session.set_scope_end(engine, set_scope, flow_res.is_err()); // RT2
    session.strict_depth -= 1;
    session.proc_depth -= 1;
    session.variables = saved_vars;

    let ret_val = match flow_res? {
        FlowControl::Return(Some(v)) => v,
        FlowControl::ReturnClr(v, source) => {
            crate::clr::check_named_assignment(engine, &udf.database, &source, &udf.return_type)?;
            v
        }
        _ => SqlValue::Null,
    };
    if let Some(ty) = crate::clr::find_named_udt(engine, &udf.database, &udf.return_type) {
        crate::clr::coerce_udt(engine, session, &ty, ret_val)
    } else if ret_val.is_null() {
        Ok(SqlValue::Null)
    } else {
        let ret_ty = parse_sql_type_str(&udf.return_type);
        implicit_convert(&ret_val, &ret_ty).or(Ok(ret_val))
    }
}

pub fn exec_table_udf(
    engine: &Engine,
    session: &mut SessionState,
    udf: &FunctionMeta,
    args: &[SqlValue],
) -> CasResult<ResultSet> {
    if session.proc_depth >= MAX_PROC_DEPTH {
        return Err(CasError::Sql {
            number: 217,
            message: "Maximum function nesting level exceeded.".into(),
        });
    }
    if udf.external.is_some() { return crate::clr::table(engine, session, udf, args); }
    let mut local_vars = HashMap::new();
    for (idx, pdef) in udf.params.iter().enumerate() {
        let ptype = parse_sql_type_str(&pdef.type_name);
        let raw = args.get(idx).cloned().unwrap_or(SqlValue::Null);
        if let Some(ty) = crate::clr::find_named_udt(engine, &udf.database, &pdef.type_name) {
            let value = crate::clr::coerce_udt(engine, session, &ty, raw)?;
            note_clr_type(&mut local_vars, &pdef.name, &ty)?;
            local_vars.insert(pdef.name.to_ascii_lowercase(), value);
            continue;
        }
        let coerced = if raw.is_null() {
            SqlValue::Null
        } else {
            implicit_convert(&raw, &ptype).unwrap_or(raw)
        };
        if matches!(ptype, SqlType::NChar { .. } | SqlType::NVarChar { .. }) {
            note_var_type(&mut local_vars, &pdef.name, &ptype);
        }
        note_param_type(&mut local_vars, &pdef.name, &ptype);
        local_vars.insert(pdef.name.to_ascii_lowercase(), coerced);
    }

    let body_stmts = parse_sql(&preprocess_sql_with_catalog(engine, session, &udf.body_sql))?;
    let saved_vars = std::mem::replace(&mut session.variables, local_vars);
    session.proc_depth += 1;
    session.strict_depth += 1;

    session.function_depth += 1;
    let outer_scope = session.enter_function_temp_scope();
    let result = (|| match udf.kind {
        FunctionKind::InlineTable => {
            // Expect `RETURN (SELECT ...)` or `SELECT ...`
            let mut stmts = body_stmts.into_iter();
            let query = match stmts.next() {
                Some(Statement::Return(Some(Expr::Subquery(q)))) => Some(q),
                Some(Statement::Query(q)) => Some(std::sync::Arc::<cassql_sql_parser::Query>::from(q)),
                // `RETURN SELECT ...` / `RETURN WITH ... SELECT ...` sem parênteses (sintaxe oficial `RETURN [ ( ] select_stmt
                // [ ) ]`): o texto do corpo é reanalisado aqui como lote genérico, onde `RETURN` sem valor e o SELECT
                // seguinte são duas instruções (essa regra vale em procedure e trigger e não pode mudar no parser).
                Some(Statement::Return(None)) => match stmts.next() {
                    Some(Statement::Query(q)) => Some(q.into()),
                    _ => None,
                },
                _ => None,
            };
            match query {
                Some(q) => crate::sec::check_select_query(engine, session, &q)
                    .and_then(|()| crate::query::execute_query_with_outer(engine, session, &q, &CteMap::new(), None)),
                None => Ok(ResultSet::default()),
            }
        }
        FunctionKind::MultiStatementTable => {
            // Re-parse full definition to extract @table_var schema if available
            let mut tbl_var_key: Option<String> = None;
            if let Ok(def_stmts) = parse_sql(&udf.definition_sql) {
                if let Some(Statement::CreateFunction {
                    returns:
                        cassql_sql_parser::FunctionReturn::TableVar {
                            name,
                            columns,
                            constraints,
                        },
                    ..
                }) = def_stmts.into_iter().next()
                {
                    let mut meta = crate::build_temp_table_meta(&name, &columns, &constraints, "tempdb");
                    crate::ledger::infer_computed(&engine.catalog.lock().unwrap(), &session.current_db, &[], &columns, &mut meta.columns);
                    let k = name.to_ascii_lowercase();
                    check_function_table_declaration(session, &k)?;
                    session.temp_tables.insert(k.clone(), (meta, Vec::new()));
                    tbl_var_key = Some(k);
                }
            }
            let mut out = ExecResult::default();
            let set_scope = session.set_scope_save(); // RT2
            let results = session.results;
            let exec_r = exec_statements(engine, session, &body_stmts, Some(&udf.body_sql), &mut out);
            session.results = results; // idem
            session.set_scope_end(engine, set_scope, exec_r.is_err()); // RT2
            let rs = if let Some(ref k) = tbl_var_key {
                if let Some((meta, rows)) = session.temp_tables.remove(k) {
                    let cols = meta
                        .columns
                        .iter()
                        .map(|c| TypedColumn {
                            name: c.name.clone(),
                            sql_type: parse_sql_type_str(&c.type_name),
                            nullable: c.nullable,
                        })
                        .collect();
                    ResultSet { columns: cols, rows }
                } else {
                    ResultSet::default()
                }
            } else {
                out.result_sets.into_iter().next().unwrap_or_default()
            };
            exec_r.map(|_| rs)
        }
        FunctionKind::Scalar => Err(CasError::Sql {
            number: 208,
            message: format!("'{}' is a scalar function, not a table-valued function.", udf.name),
        }),
    })();

    session.leave_function_temp_scope(outer_scope);
    session.function_depth -= 1;
    session.strict_depth -= 1;
    session.proc_depth -= 1;
    session.variables = saved_vars;
    result
}

// ============================================================================
// JDBC / ODBC Metadata System Stored Procedures
// (sp_columns_100, sp_pkeys, sp_fkeys, sp_statistics_100,
//  sp_stored_procedures, sp_datatype_info_100)
// ============================================================================

fn extract_proc_db_prefix(cleaned_proc: &str, session_db: &str) -> String {
    let parts: Vec<&str> = cleaned_proc.split('.').collect();
    if parts.len() >= 3 && !parts[0].trim().is_empty() {
        parts[0].trim().to_string()
    } else {
        session_db.to_string()
    }
}

fn find_sproc_param<'a>(
    params: &'a [(Option<String>, SqlValue, bool)],
    names: &[&str],
    pos: usize,
) -> Option<&'a SqlValue> {
    if let Some((_, v, _)) = params.iter().find(|(n, _, _)| {
        n.as_deref()
            .map(|s| names.iter().any(|cand| s.eq_ignore_ascii_case(cand)))
            .unwrap_or(false)
    }) {
        return Some(v);
    }
    params
        .get(pos)
        .filter(|(n, _, _)| n.is_none())
        .map(|(_, v, _)| v)
}

fn sproc_opt_str(
    params: &[(Option<String>, SqlValue, bool)],
    names: &[&str],
    pos: usize,
) -> Option<String> {
    find_sproc_param(params, names, pos).and_then(|v| {
        if v.is_null() {
            None
        } else {
            let s = v.to_string_repr();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
    })
}

fn matches_sql_pattern(value: &str, pattern: Option<&str>) -> bool {
    match pattern {
        None => true,
        Some(pat) => {
            if pat == "%" {
                return true;
            }
            Collation::default().like(value, pat, Some('\\'))
        }
    }
}

type OdbcTypeDescriptor = (
    i16,
    String,
    i32,
    i32,
    Option<i16>,
    Option<i16>,
    i16,
    Option<i16>,
    Option<i32>,
);

/// Maps a SQL Server type declaration into `(odbc_data_type, base_type_name, precision, byte_len, scale, radix, sql_data_type, sql_datetime_sub, char_octet_len)`.
fn odbc_type_descriptor(
    type_name: &str,
    max_length: i16,
    precision: u8,
    scale: u8,
) -> OdbcTypeDescriptor {
    let lower = type_name.trim().to_ascii_lowercase();
    let base = lower.split('(').next().unwrap_or(&lower).trim().to_string();
    match base.as_str() {
        "bit" => (-7, "bit".into(), 1, 1, None, None, -7, None, None),
        "tinyint" => (-6, "tinyint".into(), 3, 1, Some(0), Some(10), -6, None, None),
        "smallint" => (5, "smallint".into(), 5, 2, Some(0), Some(10), 5, None, None),
        "int" | "integer" => (4, "int".into(), 10, 4, Some(0), Some(10), 4, None, None),
        "bigint" => (-5, "bigint".into(), 19, 8, Some(0), Some(10), -5, None, None),
        "decimal" | "dec" => {
            let p = if precision == 0 { 18 } else { precision as i32 };
            (3, "decimal".into(), p, p + 2, Some(scale as i16), Some(10), 3, None, None)
        }
        "numeric" => {
            let p = if precision == 0 { 18 } else { precision as i32 };
            (2, "numeric".into(), p, p + 2, Some(scale as i16), Some(10), 2, None, None)
        }
        "money" => (3, "money".into(), 19, 21, Some(4), Some(10), 3, None, None),
        "smallmoney" => (3, "smallmoney".into(), 10, 12, Some(4), Some(10), 3, None, None),
        "float" => (6, "float".into(), 15, 8, None, Some(10), 6, None, None),
        "real" => (7, "real".into(), 7, 4, None, Some(10), 7, None, None),
        "char" => {
            let len = if max_length <= 0 { 1 } else { max_length as i32 };
            (1, "char".into(), len, len, None, None, 1, None, Some(len))
        }
        "varchar" => {
            let (prec, len) = if max_length < 0 {
                (0, 0)
            } else if max_length == 0 {
                (8000, 8000)
            } else {
                (max_length as i32, max_length as i32)
            };
            (12, "varchar".into(), prec, len, None, None, 12, None, Some(len))
        }
        "text" => (-1, "text".into(), 2_147_483_647, 2_147_483_647, None, None, -1, None, Some(2_147_483_647)),
        "nchar" => {
            let chars = if max_length <= 0 { 1 } else { (max_length as i32) / 2 };
            let bytes = chars * 2;
            (-8, "nchar".into(), chars, bytes, None, None, -8, None, Some(bytes))
        }
        "nvarchar" | "sysname" => {
            let (chars, bytes) = if max_length < 0 {
                (0, 0)
            } else if max_length == 0 {
                (4000, 8000)
            } else {
                ((max_length as i32) / 2, max_length as i32)
            };
            (-9, base, chars, bytes, None, None, -9, None, Some(bytes))
        }
        "ntext" => (-10, "ntext".into(), 1_073_741_823, 2_147_483_646, None, None, -10, None, Some(2_147_483_646)),
        "binary" => {
            let len = if max_length <= 0 { 1 } else { max_length as i32 };
            (-2, "binary".into(), len, len, None, None, -2, None, Some(len))
        }
        "varbinary" | "timestamp" | "rowversion" => {
            let len = if max_length < 0 { 0 } else if max_length == 0 { 8000 } else { max_length as i32 };
            (-3, base, len, len, None, None, -3, None, Some(len))
        }
        "image" => (-4, "image".into(), 2_147_483_647, 2_147_483_647, None, None, -4, None, Some(2_147_483_647)),
        "date" => (-9, "date".into(), 10, 20, None, None, 9, Some(1), None),
        "time" => (-9, "time".into(), 16, 32, Some(scale as i16), None, 9, Some(2), None),
        "datetime" => (93, "datetime".into(), 23, 16, Some(3), None, 9, Some(3), None),
        "smalldatetime" => (93, "smalldatetime".into(), 16, 16, Some(0), None, 9, Some(3), None),
        "datetime2" => (93, "datetime2".into(), 27, 54, Some(scale as i16), None, 9, Some(3), None),
        "datetimeoffset" => (-155, "datetimeoffset".into(), 34, 68, Some(scale as i16), None, -155, None, None),
        "uniqueidentifier" => (-11, "uniqueidentifier".into(), 36, 16, None, None, -11, None, None),
        "xml" => (-16, "xml".into(), 0, 0, None, None, -16, None, Some(0)),
        _ => (-9, base, 4000, 8000, None, None, -9, None, Some(8000)),
    }
}

fn exec_sp_columns_100(
    engine: &Engine,
    default_db: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let table_pat = sproc_opt_str(params, &["@table_name"], 0);
    let owner_pat = sproc_opt_str(params, &["@table_owner"], 1);
    let qualifier = sproc_opt_str(params, &["@table_qualifier"], 2)
        .unwrap_or_else(|| default_db.to_string());
    let col_pat = sproc_opt_str(params, &["@column_name"], 3);

    let columns = vec![
        TypedColumn { name: "TABLE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TABLE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TABLE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "COLUMN_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "DATA_TYPE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "TYPE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "PRECISION".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "LENGTH".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "SCALE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "RADIX".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "NULLABLE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "REMARKS".into(), sql_type: SqlType::VarChar { max: Some(254) }, nullable: true },
        TypedColumn { name: "COLUMN_DEF".into(), sql_type: SqlType::NVarChar { max: Some(4000) }, nullable: true },
        TypedColumn { name: "SQL_DATA_TYPE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "SQL_DATETIME_SUB".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "CHAR_OCTET_LENGTH".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "ORDINAL_POSITION".into(), sql_type: SqlType::Int, nullable: false },
        TypedColumn { name: "IS_NULLABLE".into(), sql_type: SqlType::VarChar { max: Some(254) }, nullable: true },
        TypedColumn { name: "SS_IS_SPARSE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "SS_IS_COLUMN_SET".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "SS_IS_COMPUTED".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "SS_IS_IDENTITY".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "SS_UDT_CATALOG_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "SS_UDT_SCHEMA_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "SS_UDT_ASSEMBLY_TYPE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(4000) }, nullable: true },
        TypedColumn { name: "SS_XML_SCHEMACOLLECTION_CATALOG_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "SS_XML_SCHEMACOLLECTION_SCHEMA_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "SS_XML_SCHEMACOLLECTION_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "SS_DATA_TYPE".into(), sql_type: SqlType::TinyInt, nullable: true },
    ];

    let cat = engine.catalog.lock().unwrap();
    let db_name = cat
        .get_database(&qualifier)
        .map(|d| d.name.clone())
        .unwrap_or(qualifier);
    let mut rows = Vec::new();

    for tbl in cat.list_tables_in_db(&db_name, None) {
        if !matches_sql_pattern(&tbl.schema, owner_pat.as_deref())
            || !matches_sql_pattern(&tbl.name, table_pat.as_deref())
        {
            continue;
        }
        for (ord, col) in tbl.columns.iter().enumerate() {
            if !matches_sql_pattern(&col.name, col_pat.as_deref()) {
                continue;
            }
            let (dt, mut tname, prec, len, scale, radix, sql_dt, dt_sub, octet_len) =
                odbc_type_descriptor(&col.type_name, col.max_length, col.precision, col.scale);
            if col.is_identity {
                tname = format!("{} identity", tname);
            }
            let sys_tid = system_type_id_for_name(&col.type_name);
            rows.push(vec![
                SqlValue::String(db_name.clone()),
                SqlValue::String(tbl.schema.clone()),
                SqlValue::String(tbl.name.clone()),
                SqlValue::String(col.name.clone()),
                SqlValue::I16(dt),
                SqlValue::String(tname),
                SqlValue::I32(prec),
                SqlValue::I32(len),
                scale.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                radix.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                SqlValue::I16(if col.nullable { 1 } else { 0 }),
                SqlValue::Null,
                col.default_expr
                    .as_ref()
                    .map(|d| SqlValue::String(d.clone()))
                    .unwrap_or(SqlValue::Null),
                SqlValue::I16(sql_dt),
                dt_sub.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                octet_len.map(SqlValue::I32).unwrap_or(SqlValue::Null),
                SqlValue::I32((ord + 1) as i32),
                SqlValue::String(if col.nullable { "YES" } else { "NO" }.into()),
                SqlValue::I16(0),
                SqlValue::I16(0),
                SqlValue::I16(if col.computed_expr.is_some() { 1 } else { 0 }),
                SqlValue::I16(if col.is_identity { 1 } else { 0 }),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::I8(sys_tid as i8),
            ]);
        }
    }

    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_pkeys(
    engine: &Engine,
    default_db: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let table_name = sproc_opt_str(params, &["@table_name"], 0);
    let table_owner = sproc_opt_str(params, &["@table_owner"], 1);
    let qualifier = sproc_opt_str(params, &["@table_qualifier"], 2)
        .unwrap_or_else(|| default_db.to_string());

    let columns = vec![
        TypedColumn { name: "TABLE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TABLE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TABLE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "COLUMN_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "KEY_SEQ".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "PK_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
    ];

    let cat = engine.catalog.lock().unwrap();
    let db_name = cat
        .get_database(&qualifier)
        .map(|d| d.name.clone())
        .unwrap_or(qualifier);
    let mut rows = Vec::new();

    for tbl in cat.list_tables_in_db(&db_name, None) {
        if let Some(ref tn) = table_name {
            if !tbl.name.eq_ignore_ascii_case(tn) {
                continue;
            }
        }
        if let Some(ref own) = table_owner {
            if !tbl.schema.eq_ignore_ascii_case(own) {
                continue;
            }
        }
        let mut found_pk = false;
        for c in &tbl.constraints {
            if let ConstraintKind::PrimaryKey { columns: pk_cols, .. } = &c.kind {
                found_pk = true;
                for (seq, col_name) in pk_cols.iter().enumerate() {
                    rows.push(vec![
                        SqlValue::String(db_name.clone()),
                        SqlValue::String(tbl.schema.clone()),
                        SqlValue::String(tbl.name.clone()),
                        SqlValue::String(col_name.clone()),
                        SqlValue::I16((seq + 1) as i16),
                        SqlValue::String(c.name.clone()),
                    ]);
                }
            }
        }
        if !found_pk {
            let mut seq = 1i16;
            for col in &tbl.columns {
                if col.is_pk {
                    rows.push(vec![
                        SqlValue::String(db_name.clone()),
                        SqlValue::String(tbl.schema.clone()),
                        SqlValue::String(tbl.name.clone()),
                        SqlValue::String(col.name.clone()),
                        SqlValue::I16(seq),
                        SqlValue::String(format!("PK_{}", tbl.name)),
                    ]);
                    seq += 1;
                }
            }
        }
    }

    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

fn ref_action_to_odbc_rule(action: ReferentialAction) -> i16 {
    match action {
        ReferentialAction::Cascade => 0,
        ReferentialAction::NoAction => 1,
        ReferentialAction::SetNull => 2,
        ReferentialAction::SetDefault => 4,
    }
}

fn exec_sp_fkeys(
    engine: &Engine,
    default_db: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let pk_table = sproc_opt_str(params, &["@pktable_name"], 0);
    let pk_owner = sproc_opt_str(params, &["@pktable_owner"], 1);
    let pk_qual = sproc_opt_str(params, &["@pktable_qualifier"], 2);
    let fk_table = sproc_opt_str(params, &["@fktable_name"], 3);
    let fk_owner = sproc_opt_str(params, &["@fktable_owner"], 4);
    let fk_qual = sproc_opt_str(params, &["@fktable_qualifier"], 5);

    let target_db = fk_qual
        .or(pk_qual)
        .unwrap_or_else(|| default_db.to_string());

    let columns = vec![
        TypedColumn { name: "PKTABLE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "PKTABLE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "PKTABLE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "PKCOLUMN_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "FKTABLE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "FKTABLE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "FKTABLE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "FKCOLUMN_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "KEY_SEQ".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "UPDATE_RULE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "DELETE_RULE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "FK_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "PK_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "DEFERRABILITY".into(), sql_type: SqlType::SmallInt, nullable: true },
    ];

    let cat = engine.catalog.lock().unwrap();
    let db_name = cat
        .get_database(&target_db)
        .map(|d| d.name.clone())
        .unwrap_or(target_db);
    let mut rows = Vec::new();

    for tbl in cat.list_tables_in_db(&db_name, None) {
        if let Some(ref fkt) = fk_table {
            if !tbl.name.eq_ignore_ascii_case(fkt) {
                continue;
            }
        }
        if let Some(ref fko) = fk_owner {
            if !tbl.schema.eq_ignore_ascii_case(fko) {
                continue;
            }
        }
        for c in &tbl.constraints {
            if let ConstraintKind::ForeignKey {
                columns: fk_cols,
                ref_schema,
                ref_table,
                ref_columns,
                on_delete,
                on_update,
            } = &c.kind
            {
                if let Some(ref pkt) = pk_table {
                    if !ref_table.eq_ignore_ascii_case(pkt) {
                        continue;
                    }
                }
                if let Some(ref pko) = pk_owner {
                    if !ref_schema.eq_ignore_ascii_case(pko) {
                        continue;
                    }
                }
                let pk_meta = cat.get_table_in_db(&db_name, ref_schema, ref_table);
                let pk_name = pk_meta
                    .and_then(|pm| {
                        pm.constraints.iter().find_map(|pc| {
                            if matches!(pc.kind, ConstraintKind::PrimaryKey { .. }) {
                                Some(pc.name.clone())
                            } else {
                                None
                            }
                        })
                    })
                    .unwrap_or_else(|| format!("PK_{}", ref_table));
                let resolved_ref_cols: Vec<String> = if ref_columns.is_empty() {
                    pk_meta
                        .map(|pm| {
                            pm.columns
                                .iter()
                                .filter(|col| col.is_pk)
                                .map(|col| col.name.clone())
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    ref_columns.clone()
                };

                for (seq, fk_col) in fk_cols.iter().enumerate() {
                    let pk_col = resolved_ref_cols
                        .get(seq)
                        .cloned()
                        .unwrap_or_else(|| fk_col.clone());
                    rows.push(vec![
                        SqlValue::String(db_name.clone()),
                        SqlValue::String(ref_schema.clone()),
                        SqlValue::String(ref_table.clone()),
                        SqlValue::String(pk_col),
                        SqlValue::String(db_name.clone()),
                        SqlValue::String(tbl.schema.clone()),
                        SqlValue::String(tbl.name.clone()),
                        SqlValue::String(fk_col.clone()),
                        SqlValue::I16((seq + 1) as i16),
                        SqlValue::I16(ref_action_to_odbc_rule(*on_update)),
                        SqlValue::I16(ref_action_to_odbc_rule(*on_delete)),
                        SqlValue::String(c.name.clone()),
                        SqlValue::String(pk_name.clone()),
                        SqlValue::I16(7),
                    ]);
                }
            }
        }
    }

    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_statistics_100(
    engine: &Engine,
    session: &SessionState,
    default_db: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let table_name = sproc_opt_str(params, &["@table_name"], 0);
    let table_owner = sproc_opt_str(params, &["@table_owner"], 1);
    let qualifier = sproc_opt_str(params, &["@table_qualifier"], 2)
        .unwrap_or_else(|| default_db.to_string());
    let index_pat = sproc_opt_str(params, &["@index_name"], 3);
    let is_unique_only = sproc_opt_str(params, &["@is_unique"], 4)
        .map(|s| s.eq_ignore_ascii_case("Y"))
        .unwrap_or(false);

    let columns = vec![
        TypedColumn { name: "TABLE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TABLE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TABLE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "NON_UNIQUE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "INDEX_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "INDEX_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "TYPE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "SEQ_IN_INDEX".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "COLUMN_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "COLLATION".into(), sql_type: SqlType::Char { len: 1 }, nullable: true },
        TypedColumn { name: "CARDINALITY".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "PAGES".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "FILTER_CONDITION".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
    ];

    let cat = engine.catalog.lock().unwrap();
    let db_name = cat
        .get_database(&qualifier)
        .map(|d| d.name.clone())
        .unwrap_or(qualifier);
    let mut rows = Vec::new();

    for tbl in cat.list_tables_in_db(&db_name, None) {
        if let Some(ref tn) = table_name {
            if !tbl.name.eq_ignore_ascii_case(tn) {
                continue;
            }
        }
        if let Some(ref own) = table_owner {
            if !tbl.schema.eq_ignore_ascii_case(own) {
                continue;
            }
        }
        let row_cnt = crate::countable_rows(engine, session, &cat, &tbl.storage_key).map_or(0, |rows| rows.len() as i32);
        let page_cnt = cat
            .storage_ref()
            .table_pages(&tbl.storage_key)
            .map(|p| p.len() as i32)
            .unwrap_or(1);

        for idx in &tbl.indexes {
            if is_unique_only && !idx.is_unique {
                continue;
            }
            if !matches_sql_pattern(&idx.name, index_pat.as_deref()) {
                continue;
            }
            for (seq, col) in idx.columns.iter().enumerate() {
                rows.push(vec![
                    SqlValue::String(db_name.clone()),
                    SqlValue::String(tbl.schema.clone()),
                    SqlValue::String(tbl.name.clone()),
                    SqlValue::I16(if idx.is_unique { 0 } else { 1 }),
                    SqlValue::String(tbl.name.clone()),
                    SqlValue::String(idx.name.clone()),
                    SqlValue::I16(if idx.is_clustered { 1 } else { 3 }),
                    SqlValue::I16((seq + 1) as i16),
                    SqlValue::String(col.name.clone()),
                    SqlValue::String(if col.is_descending { "D" } else { "A" }.into()),
                    SqlValue::I32(row_cnt),
                    SqlValue::I32(page_cnt),
                    idx.filter_expr
                        .as_ref()
                        .map(|f| SqlValue::String(f.clone()))
                        .unwrap_or(SqlValue::Null),
                ]);
            }
        }
    }

    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

fn exec_sp_stored_procedures(
    engine: &Engine,
    default_db: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    let sp_name = sproc_opt_str(params, &["@sp_name"], 0);
    let sp_owner = sproc_opt_str(params, &["@sp_owner"], 1);
    let qualifier = sproc_opt_str(params, &["@sp_qualifier"], 2)
        .unwrap_or_else(|| default_db.to_string());

    let columns = vec![
        TypedColumn { name: "PROCEDURE_QUALIFIER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "PROCEDURE_OWNER".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "PROCEDURE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(134) }, nullable: false },
        TypedColumn { name: "NUM_INPUT_PARAMS".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "NUM_OUTPUT_PARAMS".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "NUM_RESULT_SETS".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "REMARKS".into(), sql_type: SqlType::VarChar { max: Some(254) }, nullable: true },
        TypedColumn { name: "PROCEDURE_TYPE".into(), sql_type: SqlType::SmallInt, nullable: true },
    ];

    let cat = engine.catalog.lock().unwrap();
    let db_name = cat
        .get_database(&qualifier)
        .map(|d| d.name.clone())
        .unwrap_or(qualifier);
    let mut rows = Vec::new();

    for p in cat.list_procedures_in_db(&db_name, None) {
        if !matches_sql_pattern(&p.schema, sp_owner.as_deref())
            || !matches_sql_pattern(&p.name, sp_name.as_deref())
        {
            continue;
        }
        let n_out = p.params.iter().filter(|pm| pm.is_output).count() as i32;
        let n_in = (p.params.len() as i32) - n_out;
        rows.push(vec![
            SqlValue::String(db_name.clone()),
            SqlValue::String(p.schema),
            SqlValue::String(format!("{};1", p.name)),
            SqlValue::I32(n_in),
            SqlValue::I32(n_out),
            SqlValue::I32(-1),
            SqlValue::Null,
            SqlValue::I16(2),
        ]);
    }
    for f in cat.list_functions_in_db(&db_name, None) {
        if !matches_sql_pattern(&f.schema, sp_owner.as_deref())
            || !matches_sql_pattern(&f.name, sp_name.as_deref())
        {
            continue;
        }
        rows.push(vec![
            SqlValue::String(db_name.clone()),
            SqlValue::String(f.schema),
            SqlValue::String(format!("{};0", f.name)),
            SqlValue::I32(f.params.len() as i32),
            SqlValue::I32(0),
            SqlValue::I32(0),
            SqlValue::Null,
            SqlValue::I16(2),
        ]);
    }

    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod w3_tests {
    use crate::Engine;

    fn eng(tag: &str) -> Engine {
        let dir = std::env::temp_dir().join(format!("cassql_w3_{}_{}", tag, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Engine::open(dir).unwrap()
    }

    #[test]
    fn dbcc_useroptions_returns_set_options() {
        let mut e = eng("uo");
        let r = e.execute("DBCC USEROPTIONS").unwrap();
        assert_eq!(r.columns, vec!["Set Option", "Value"]);
        let has = |k: &str, v: &str| r.rows.iter().any(|row| row[0] == k && row[1] == v);
        assert!(has("ansi_padding", "SET") && has("ansi_nulls", "SET") && has("quoted_identifier", "SET"));
        assert!(has("textsize", "2147483647") && has("language", "us_english") && has("isolation level", "read committed"));
    }

    #[test]
    fn dbcc_checkdb_unknown_db_911_and_named_db() {
        let mut e = eng("chk");
        e.execute("CREATE DATABASE w3db").unwrap();
        assert_eq!(e.execute("DBCC CHECKDB (w3db)").unwrap().rows[0][0], "w3db");
        let err = e.execute("DBCC CHECKDB (nodb)").unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Sql { number: 911, .. }));
    }

    #[test]
    fn kill_unknown_spid_6106_and_waitfor_and_cursor() {
        let mut e = eng("cur");
        let err = e.execute("KILL 9999").unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Sql { number: 6106, .. }));
        e.execute("WAITFOR DELAY '00:00:00'").unwrap();
        e.execute("CREATE TABLE dbo.c1(id INT)").unwrap();
        e.execute("INSERT INTO dbo.c1 VALUES (1),(2),(3)").unwrap();
        let r = e
            .execute(
                "DECLARE @id INT, @s INT = 0; DECLARE c CURSOR FOR SELECT id FROM dbo.c1 ORDER BY id; \
                 OPEN c; FETCH NEXT FROM c INTO @id; \
                 WHILE @@FETCH_STATUS = 0 BEGIN SET @s = @s + @id; FETCH NEXT FROM c INTO @id; END; \
                 CLOSE c; DEALLOCATE c; SELECT @s AS total",
            )
            .unwrap();
        assert_eq!(r.rows[0][0], "6");
    }

    #[test]
    fn alter_database_read_only_blocks_dml_and_missing_db_911() {
        let mut e = eng("ro");
        let err = e.execute("ALTER DATABASE nope SET READ_ONLY").unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Sql { number: 911, .. }));
        e.execute("CREATE DATABASE rodb").unwrap();
        e.execute("USE rodb").unwrap();
        e.execute("CREATE TABLE dbo.t(id INT)").unwrap();
        e.execute("ALTER DATABASE rodb SET READ_ONLY").unwrap();
        let err = e.execute("INSERT INTO dbo.t VALUES (1)").unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Sql { number: 3906, .. }));
        e.execute("ALTER DATABASE rodb SET READ_WRITE").unwrap();
        e.execute("INSERT INTO dbo.t VALUES (1)").unwrap();
    }

    /// Vale o banco gravado, e não o atual: nome de três partes, sinônimo, view, alias, OUTPUT INTO, gatilho e procedures de sistema.
    #[test]
    fn gravacao_em_outro_banco_respeita_read_only_e_offline() {
        let number = |r: cassql_core::CasResult<crate::ExecResult>| match r {
            Err(error) => crate::classify_error(&error).0,
            Ok(out) => out.events.iter().find_map(|event| match event { crate::ExecEvent::Error(error) => Some(error.number), _ => None }).unwrap_or(0),
        };
        let mut e = eng("ro3");
        for sql in ["CREATE DATABASE fixo", "USE fixo", "CREATE TABLE dbo.t(id INT PRIMARY KEY)", "INSERT dbo.t VALUES (1)", "CREATE TABLE dbo.n(id INT IDENTITY, v INT)",
            "INSERT dbo.n(v) VALUES (1)", "CREATE SEQUENCE dbo.sq START WITH 1", "CREATE SCHEMA s2", "CREATE TRIGGER dbo.tt ON dbo.t AFTER UPDATE AS SELECT 1", "CREATE USER u0 WITHOUT LOGIN",
            "CREATE ROLE r0", "EXEC sp_addextendedproperty 'p', 'v', 'SCHEMA', 'dbo', 'TABLE', 't'", "CREATE SYNONYM dbo.fora FOR master.dbo.livre", "USE master", "CREATE TABLE dbo.livre(id INT)", "CREATE TABLE dbo.t(id INT)", "CREATE SYNONYM dbo.sin FOR fixo.dbo.t",
            "CREATE TABLE dbo.defs(id INT DEFAULT (NEXT VALUE FOR fixo.dbo.sq), v INT)", "CREATE VIEW dbo.vis AS SELECT id FROM fixo.dbo.t", "CREATE TABLE dbo.gat(id INT)", "CREATE TRIGGER dbo.tg ON dbo.gat AFTER INSERT AS INSERT fixo.dbo.t VALUES (7)",
            "USE fixo", "CREATE VIEW dbo.vfora AS SELECT id FROM master.dbo.livre", "CREATE VIEW dbo.vdentro AS SELECT id FROM dbo.t", "CREATE VIEW dbo.vgat AS SELECT id FROM dbo.t",
            "CREATE TRIGGER dbo.tv ON dbo.vgat INSTEAD OF INSERT AS INSERT master.dbo.livre VALUES (77)",
            "CREATE VIEW dbo.vdois AS SELECT id FROM master.dbo.livre", "CREATE TRIGGER dbo.td ON dbo.vdois INSTEAD OF INSERT AS BEGIN INSERT master.dbo.livre VALUES (66); INSERT dbo.t VALUES (66) END", "USE master"] {
            assert_eq!(number(e.execute(sql)), 0, "{sql}");
        }
        for (option, expected) in [("READ_ONLY", 3906), ("OFFLINE", 942)] {
            e.execute(&format!("ALTER DATABASE fixo SET {option}")).unwrap();
            for sql in ["INSERT fixo.dbo.t VALUES (2)", "UPDATE fixo.dbo.t SET id = 3", "UPDATE x SET id = 3 FROM fixo.dbo.t x", "UPDATE t SET id = 3 FROM fixo.dbo.t t", "DELETE t FROM fixo.dbo.t", "DELETE fixo.dbo.t", "TRUNCATE TABLE fixo.dbo.t",
                "MERGE fixo.dbo.t AS d USING (VALUES (1)) o(id) ON d.id = o.id WHEN MATCHED THEN DELETE;", "INSERT dbo.sin VALUES (2)", "INSERT dbo.livre OUTPUT inserted.id INTO fixo.dbo.t VALUES (2)",
                "SELECT 1 AS id INTO fixo.dbo.nova", "CREATE TABLE fixo.dbo.nova(id INT)", "DROP TABLE fixo.dbo.t", "INSERT dbo.vis VALUES (2)", "DISABLE TRIGGER tt ON fixo.dbo.t",
                "EXEC sp_rename 'fixo.dbo.t', 't2'", "EXEC sp_rename 'fixo.dbo.t.id', 'id2', 'COLUMN'", "DBCC CHECKIDENT('fixo.dbo.n', RESEED, 50)", "SELECT NEXT VALUE FOR fixo.dbo.sq",
                "INSERT dbo.gat VALUES (1)", "TRUNCATE TABLE dbo.sin", "DROP SYNONYM fixo.dbo.fora", "CREATE SYNONYM fixo.dbo.outro FOR master.dbo.livre", "DROP TABLE fixo.dbo.fora",
                "CREATE TRIGGER fixo.dbo.tx ON dbo.gat AFTER INSERT AS SELECT 1"] { assert_eq!(number(e.execute(sql)), expected, "{option}: {sql}"); }
            // DEFAULT com sequência do outro banco: recusado quando usa a sequência, e só então.
            for sql in ["INSERT dbo.defs(v) VALUES (1)", "INSERT dbo.defs(id, v) VALUES (DEFAULT, 1)", "INSERT dbo.defs DEFAULT VALUES"] { assert_eq!(number(e.execute(sql)), expected, "{option}: {sql}"); }
            assert_eq!(number(e.execute("INSERT dbo.defs(id, v) VALUES (50, 5)")), 0, "{option}");
            assert_eq!(e.execute("SELECT id, v FROM dbo.defs").unwrap().rows, [["50", "5"]], "{option}");
            e.execute("DELETE dbo.defs").unwrap();
            // Pela view, vale o banco da tabela dela; o da view só precisa estar aberto. Medido no SQL Server 2025.
            assert_eq!(number(e.execute("INSERT fixo.dbo.vdentro VALUES (2)")), expected, "{option}");
            // O gatilho grava primeiro no banco livre: a recusa seguinte desfaz também essa linha.
            assert_eq!(number(e.execute("INSERT fixo.dbo.vdois VALUES (1)")), expected, "{option}");
            assert_eq!(e.execute("SELECT COUNT(*) FROM dbo.livre").unwrap().rows, [["0"]], "{option}");
            assert_eq!(e.execute("SELECT @@TRANCOUNT").unwrap().rows, [["0"]], "{option}");
            let through = if option == "READ_ONLY" { 0 } else { expected };
            for sql in ["INSERT fixo.dbo.vfora VALUES (8)", "UPDATE fixo.dbo.vfora SET id = 9 WHERE id = 8", "UPDATE z SET id = 8 FROM fixo.dbo.vfora z WHERE z.id = 9", "INSERT fixo.dbo.vgat VALUES (5)"] {
                assert_eq!(number(e.execute(sql)), through, "{option}: {sql}");
            }
            let written = e.execute("SELECT id FROM dbo.livre ORDER BY id").unwrap().rows;
            if through == 0 { assert_eq!(written, [["8"], ["77"]]) } else { assert!(written.is_empty(), "{written:?}") }
            assert_eq!(number(e.execute("DELETE fixo.dbo.vfora")), through, "{option}");
            assert_eq!(e.execute("SELECT COUNT(*) FROM dbo.livre").unwrap().rows, [["0"]], "{option}");
            // O sinônimo fica no banco onde foi criado, seja qual for o destino dele.
            for sql in ["CREATE SYNONYM dbo.sin2 FOR fixo.dbo.t", "DROP SYNONYM dbo.sin2"] { assert_eq!(number(e.execute(sql)), 0, "{option}: {sql}"); }
            for sql in ["CREATE SYNONYM dbo.sin FOR fixo.dbo.t", "DROP TABLE dbo.sin", "DROP VIEW dbo.sin"] {
                let found = number(e.execute(sql));
                assert!(found != 0 && found != expected, "{option}: {sql}: {found}");
            }
            // O gatilho que grava no outro banco derruba também o comando que o disparou.
            assert_eq!(e.execute("SELECT COUNT(*) FROM dbo.gat").unwrap().rows, [["0"]], "{option}");
        }
        e.execute("ALTER DATABASE fixo SET ONLINE").unwrap();
        e.execute("USE fixo").unwrap();
        for sql in ["CREATE USER u1 WITHOUT LOGIN", "DROP USER u0", "CREATE ROLE r1", "ALTER ROLE r0 ADD MEMBER u0", "GRANT SELECT ON dbo.t TO u0", "ALTER SCHEMA s2 TRANSFER dbo.t", "CREATE SCHEMA s3",
            "DISABLE TRIGGER tt ON dbo.t", "CREATE VIEW dbo.v AS SELECT 1 AS a", "CREATE MASTER KEY ENCRYPTION BY PASSWORD = 'Chave-de-teste-1'", "EXEC sp_rename 'dbo.t', 't2'", "SELECT NEXT VALUE FOR dbo.sq",
            "DBCC CHECKIDENT('dbo.n', RESEED)", "DBCC CHECKIDENT('dbo.n', RESEED, 50)", "EXEC sp_addextendedproperty 'q', 'v', 'SCHEMA', 'dbo', 'TABLE', 't'",
            "EXEC sp_updateextendedproperty 'p', 'w', 'SCHEMA', 'dbo', 'TABLE', 't'", "EXEC sp_dropextendedproperty 'p', 'SCHEMA', 'dbo', 'TABLE', 't'", "EXEC sp_addrole 'r1'", "EXEC sp_droprole 'r0'",
            "EXEC sp_addrolemember 'r0', 'u0'", "EXEC sp_droprolemember 'r0', 'u0'", "EXEC sp_adduser 'sa', 'u1'", "EXEC sp_grantdbaccess 'sa', 'u1'", "EXEC sp_revokedbaccess 'u0'", "EXEC sp_dropuser 'u0'",
            "EXEC sp_change_users_login 'Update_One', 'u0', 'sa'"] { assert_eq!(number(e.execute(sql)), 3906, "{sql}"); }
        // O sinônimo é deste banco, mas as linhas são do outro. O alias vem antes da tabela daqui que tem o mesmo nome.
        for sql in ["DROP SYNONYM dbo.fora", "UPDATE t SET id = 5 FROM master.dbo.t x"] { assert_eq!(number(e.execute(sql)), 3906, "{sql}"); }
        for sql in ["INSERT master.dbo.t VALUES (4)", "UPDATE t SET id = 5 FROM master.dbo.t t"] { assert_eq!(number(e.execute(sql)), 0, "{sql}"); }
        assert_eq!(e.execute("SELECT id FROM master.dbo.t").unwrap().rows, [["5"]]);
        for sql in ["INSERT dbo.fora VALUES (8)", "DELETE dbo.fora WHERE id = 8", "INSERT dbo.vfora VALUES (8)", "DELETE dbo.vfora WHERE id = 8"] { assert_eq!(number(e.execute(sql)), 0, "{sql}"); }
        // A recusa não abre a transação implícita.
        e.execute("SET IMPLICIT_TRANSACTIONS ON").unwrap();
        for sql in ["INSERT dbo.t VALUES (9)", "INSERT dbo.vdentro VALUES (9)", "CREATE TABLE dbo.t9(id INT)", "DROP SYNONYM dbo.fora"] {
            assert_eq!(number(e.execute(sql)), 3906, "{sql}");
            assert_eq!(e.execute("SELECT @@TRANCOUNT").unwrap().rows, [["0"]], "{sql}");
        }
        e.execute("SET IMPLICIT_TRANSACTIONS OFF").unwrap();
        // Continuam livres: leitura, tabela temporária, outro banco, o que é do servidor e o próprio ALTER DATABASE.
        for sql in ["CREATE TABLE #t(id INT); INSERT #t SELECT id FROM dbo.t; DROP TABLE #t", "DECLARE @t TABLE(id INT); INSERT @t VALUES (1)", "INSERT master.dbo.livre SELECT id FROM dbo.t",
            "CREATE TABLE tempdb.dbo.solta(id INT); INSERT tempdb.dbo.solta VALUES (1); DROP TABLE tempdb.dbo.solta", "DBCC CHECKIDENT('dbo.n')", "DBCC CHECKIDENT('dbo.n', NORESEED)", "EXEC sp_helpuser",
            "EXEC sp_change_users_login 'Report'", "CREATE LOGIN lg WITH PASSWORD = 'Senha-de-teste-1', CHECK_POLICY = OFF", "GRANT VIEW SERVER STATE TO lg", "EXEC sp_defaultdb 'lg', 'master'", "DROP LOGIN lg",
            "ALTER DATABASE fixo SET RECOVERY SIMPLE"] { assert_eq!(number(e.execute(sql)), 0, "{sql}"); }
        assert_eq!(e.execute("SELECT id FROM dbo.t").unwrap().rows, [["1"]]);
        assert_eq!(e.execute("SELECT id FROM master.dbo.livre").unwrap().rows, [["1"]]);

        // Depois de reabrir, vale já na primeira chamada, mesmo por RPC e sem nenhum lote antes.
        let dir = e.data_dir.clone();
        drop(e);
        let mut e = Engine::open(dir).unwrap();
        let mut s = crate::SessionState { current_db: "fixo".into(), ..e.new_session() };
        let text = |v: &str| (None, cassql_types::SqlValue::String(v.into()), false);
        assert_eq!(number(e.execute_rpc(&mut s, "sp_rename", &[text("dbo.t"), text("t2")])), 3906);
        e.close_session(&mut s);
        for sql in ["ALTER DATABASE fixo SET READ_WRITE", "EXEC sp_rename 'fixo.dbo.t', 't2'", "INSERT fixo.dbo.t2 VALUES (2)"] { assert_eq!(number(e.execute(sql)), 0, "{sql}"); }
        // Nenhuma das recusas, em READ_ONLY ou OFFLINE, avançou a sequência.
        assert_eq!(e.execute("SELECT NEXT VALUE FOR fixo.dbo.sq").unwrap().rows, [["1"]]);
        assert_eq!(number(e.execute("INSERT dbo.defs(v) VALUES (9)")), 0);
        assert_eq!(e.execute("SELECT id, v FROM dbo.defs").unwrap().rows, [["2", "9"]]);
    }

    #[test]
    fn log_de_erros_real_do_servidor_e_do_agent() {
        use cassql_core::error_log::{AGENT, SERVER};
        let dir = std::env::temp_dir().join(format!("cassql_exec_log_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // O único teste deste executável que abre os logs, que são do processo inteiro.
        std::fs::write(dir.join("cassql.log"), "2026-12-29T04:17:31.370000Z  INFO cassql: Pronto para conexões 100%\n\
            2026-12-29T05:17:31.370000Z  WARN cassql_net::server: TDS login authentication failed login=ana\n").unwrap();
        SERVER.open(&dir).unwrap();
        AGENT.open(&dir).unwrap();
        let mut e = Engine::open(dir.join("dados")).unwrap();
        let rows = |e: &mut Engine, sql: &str| e.execute(sql).unwrap_or_else(|x| panic!("{sql}: {x}")).rows;
        let erro = |e: &mut Engine, sql: &str| crate::classify_error(&e.execute(sql).unwrap_err()).0;

        let todos = rows(&mut e, "EXEC xp_readerrorlog");
        assert_eq!(todos.iter().map(|r| (r[1].as_str(), r[2].as_str())).collect::<Vec<_>>(),
            [("Server", "Pronto para conexões 100%"), ("Logon", "WARN: TDS login authentication failed login=ana")]);
        for (sql, quantas) in [("EXEC xp_readerrorlog 0, 1, N'pronto'", 1), ("EXEC xp_readerrorlog 0, 1, N'LOGIN', N'ana'", 1), ("EXEC xp_readerrorlog 0, 1, N'login', N'pronto'", 0),
            ("EXEC xp_readerrorlog 0, 1, N'Pron%'", 0), ("EXEC xp_readerrorlog 0, 1, N'0%'", 1), ("EXEC xp_readerrorlog -1", 2), ("EXEC sp_readerrorlog @p3 = N'pronto'", 1),
            ("EXEC xp_readerrorlog 0, 1, NULL, NULL, '20200101', '20300101'", 2), ("EXEC xp_readerrorlog 0, 1, NULL, NULL, '20300101', '20310101', N'asc'", 0)] {
            assert_eq!(rows(&mut e, sql).len(), quantas, "{sql}");
        }
        assert_eq!(rows(&mut e, "EXEC xp_readerrorlog 0, 1, NULL, NULL, NULL, NULL, N'desc'")[0][1], "Logon");
        for sql in ["EXEC xp_readerrorlog 9", "EXEC xp_readerrorlog 0, 3", "EXEC xp_readerrorlog NULL", "EXEC xp_readerrorlog N'abc'", "EXEC xp_readerrorlog 0, 1, NULL, NULL, NULL, NULL, N'xx'", "EXEC sp_enumerrorlogs 3"] {
            assert_eq!(erro(&mut e, sql), 22004, "{sql}");
        }
        assert_eq!(erro(&mut e, "EXEC sp_readerrorlog 0, 1, NULL, NULL, NULL"), 8144);
        assert_eq!(erro(&mut e, "EXEC sp_readerrorlog @outro = 1"), 8145);
        for (sql, nivel) in [("EXEC xp_readerrorlog NULL", 12), ("EXEC xp_readerrorlog 0, 3", 15), ("EXEC xp_readerrorlog 9", 16)] {
            assert_eq!(crate::classify_error(&e.execute(sql).unwrap_err()).2, nivel, "{sql}");
        }
        assert_eq!(rows(&mut e, "SELECT SERVERPROPERTY('ErrorLogFileName')")[0][0], SERVER.path().unwrap().display().to_string());

        // Trabalho com êxito e com falha: início e fim no log do Agent, sem o texto do comando nem do erro.
        for (nome, comando) in [("bom", "SELECT 1"), ("ruim", "RAISERROR(''Segredo123'', 16, 1)")] {
            e.execute(&format!("EXEC msdb.dbo.sp_add_job @job_name = N'{nome}'; EXEC msdb.dbo.sp_add_jobstep @job_name = N'{nome}', @step_name = N'p', @command = N'{comando}'; \
                EXEC msdb.dbo.sp_start_job N'{nome}'")).unwrap();
        }
        let agent = rows(&mut e, "EXEC xp_readerrorlog 0, 2");
        let achou = |nivel: &str, texto: &str| agent.iter().any(|r| r[1] == nivel && r[2].contains(texto));
        assert!(achou("3", "'bom' iniciado") && achou("3", "'bom' terminou") && achou("3", "'ruim' iniciado") && achou("1", "'ruim': o passo 1 falhou") && achou("1", "'ruim' falhou"), "{agent:?}");
        assert!(!format!("{agent:?}").contains("Segredo123"));

        e.execute("EXEC sp_cycle_errorlog; EXEC msdb.dbo.sp_cycle_agent_errorlog").unwrap();
        for (tipo, arquivado) in [(1, 2), (2, agent.len())] {
            assert_eq!(rows(&mut e, &format!("EXEC sp_enumerrorlogs {tipo}")).iter().map(|r| r[0].as_str()).collect::<Vec<_>>(), ["0", "1"]);
            assert_eq!(rows(&mut e, &format!("EXEC xp_readerrorlog 1, {tipo}")).len(), arquivado);
            assert!(rows(&mut e, &format!("EXEC xp_readerrorlog 0, {tipo}"))[0][2].contains("reinitialized"));
        }
        assert_eq!(rows(&mut e, "CREATE TABLE #l(d datetime, p nvarchar(64), t nvarchar(4000)); INSERT #l EXEC xp_readerrorlog 1, 1; SELECT COUNT(*) FROM #l"), [["2"]]);
    }

    #[test]
    fn sp_databases_and_spaceused_and_configure() {
        let mut e = eng("sp");
        assert!(e.execute("EXEC sp_databases").unwrap().rows.iter().any(|r| r[0] == "master"));
        let r = e.execute("EXEC sp_spaceused").unwrap();
        assert_eq!(r.result_sets.len(), 2);
        e.execute("EXEC sp_configure 'show advanced options', 1").unwrap();
        e.execute("RECONFIGURE").unwrap();
        let r = e.execute("EXEC sp_configure 'user options'").unwrap();
        assert_eq!(r.rows[0][0], "user options");
    }

    #[test]
    fn adm_rename_database_persists_and_sys_databases_reflects() {
        let dir = std::env::temp_dir().join(format!("cassql_adm_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let mut e = Engine::open(dir.clone()).unwrap();
            e.execute("CREATE DATABASE adb").unwrap();
            e.execute("USE adb").unwrap();
            e.execute("CREATE TABLE dbo.t(id INT)").unwrap();
            e.execute("INSERT INTO dbo.t VALUES (1)").unwrap();
            e.execute("USE master").unwrap();
            e.execute("ALTER DATABASE adb MODIFY NAME = bdb").unwrap();
            let r = e.execute("SELECT name FROM sys.databases WHERE name IN ('adb','bdb')").unwrap();
            assert_eq!(r.rows.len(), 1);
            assert_eq!(r.rows[0][0], "bdb");
            e.execute("EXEC sp_renamedb 'bdb','cdb'").unwrap();
            e.execute("ALTER DATABASE cdb SET RESTRICTED_USER").unwrap();
            e.execute("ALTER DATABASE cdb SET READ_ONLY").unwrap();
            e.execute("ALTER DATABASE cdb COLLATE Latin1_General_CI_AS").unwrap();
            let err = e.execute("ALTER DATABASE master MODIFY NAME = zz").unwrap_err();
            assert!(matches!(err, cassql_core::CasError::Sql { number: 5030, .. }));
        }
        let mut e = Engine::open(dir).unwrap();
        let r = e
            .execute("SELECT user_access_desc, is_read_only, collation_name FROM sys.databases WHERE name='cdb'")
            .unwrap();
        assert_eq!(r.rows[0][0], "RESTRICTED_USER");
        assert_eq!(r.rows[0][2], "Latin1_General_CI_AS");
        e.execute("USE cdb").unwrap();
        let err = e.execute("INSERT INTO dbo.t VALUES (2)").unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Sql { number: 3906, .. }));
        let r = e.execute("SELECT DATABASEPROPERTYEX('cdb','Updateability')").unwrap();
        assert_eq!(r.rows[0][0], "READ_ONLY");
    }

    #[test]
    fn adm_exec_too_many_args_8144_and_sp_rename_objects_and_cursor_status() {
        let mut e = eng("rn");
        e.execute("CREATE TABLE dbo.t(id INT PRIMARY KEY, n INT)").unwrap();
        e.execute("CREATE INDEX ix_a ON dbo.t(n)").unwrap();
        e.execute("CREATE PROCEDURE dbo.p1 @a INT AS SELECT @a").unwrap();
        e.execute("CREATE VIEW dbo.v1 AS SELECT id FROM dbo.t").unwrap();
        let err = e.execute("EXEC dbo.p1 1, 2").unwrap_err();
        assert!(matches!(err, cassql_core::CasError::Sql { number: 8144, .. }));
        e.execute("EXEC sp_rename 't.ix_a', 'ix_b', 'INDEX'").unwrap();
        e.execute("EXEC sp_rename 'p1', 'p2'").unwrap();
        e.execute("EXEC sp_rename 'v1', 'v2'").unwrap();
        assert_eq!(e.execute("SELECT name FROM sys.procedures").unwrap().rows[0][0], "p2");
        assert_eq!(e.execute("SELECT name FROM sys.views").unwrap().rows[0][0], "v2");
        assert!(e.execute("SELECT name FROM sys.indexes WHERE name='ix_b'").unwrap().rows.len() == 1);
        let r = e.execute("SELECT definition FROM sys.sql_modules m JOIN sys.views v ON v.object_id=m.object_id").unwrap();
        assert!(r.rows[0][0].to_ascii_uppercase().starts_with("CREATE VIEW"));
        e.execute("DECLARE adm_cur CURSOR FOR SELECT id FROM dbo.t").unwrap();
        assert_eq!(e.execute("SELECT CURSOR_STATUS('global','adm_cur')").unwrap().rows[0][0], "-1");
        assert_eq!(e.execute("SELECT CURSOR_STATUS('global','zz')").unwrap().rows[0][0], "-3");
        e.execute("DEALLOCATE adm_cur").unwrap();
    }
}

fn exec_sp_datatype_info(params: &[(Option<String>, SqlValue, bool)]) -> CasResult<ExecResult> {
    let filter_dt = find_sproc_param(params, &["@data_type"], 0)
        .filter(|v| !v.is_null())
        .and_then(|v| v.to_i64().ok())
        .map(|v| v as i16)
        .filter(|&v| v != 0);

    let columns = vec![
        TypedColumn { name: "TYPE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: false },
        TypedColumn { name: "DATA_TYPE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "PRECISION".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "LITERAL_PREFIX".into(), sql_type: SqlType::VarChar { max: Some(32) }, nullable: true },
        TypedColumn { name: "LITERAL_SUFFIX".into(), sql_type: SqlType::VarChar { max: Some(32) }, nullable: true },
        TypedColumn { name: "CREATE_PARAMS".into(), sql_type: SqlType::VarChar { max: Some(32) }, nullable: true },
        TypedColumn { name: "NULLABLE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "CASE_SENSITIVE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "SEARCHABLE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "UNSIGNED_ATTRIBUTE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "MONEY".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "AUTO_INCREMENT".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "LOCAL_TYPE_NAME".into(), sql_type: SqlType::NVarChar { max: Some(128) }, nullable: true },
        TypedColumn { name: "MINIMUM_SCALE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "MAXIMUM_SCALE".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "SQL_DATA_TYPE".into(), sql_type: SqlType::SmallInt, nullable: false },
        TypedColumn { name: "SQL_DATETIME_SUB".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "NUM_PREC_RADIX".into(), sql_type: SqlType::Int, nullable: true },
        TypedColumn { name: "INTERVAL_PRECISION".into(), sql_type: SqlType::SmallInt, nullable: true },
        TypedColumn { name: "USERTYPE".into(), sql_type: SqlType::SmallInt, nullable: true },
    ];

    struct DtDef {
        name: &'static str,
        data_type: i16,
        precision: i32,
        lit_pre: Option<&'static str>,
        lit_suf: Option<&'static str>,
        create_params: Option<&'static str>,
        unsigned: Option<i16>,
        money: i16,
        auto_inc: Option<i16>,
        min_scale: Option<i16>,
        max_scale: Option<i16>,
        sql_dt: i16,
        dt_sub: Option<i16>,
        radix: Option<i32>,
        usertype: i16,
    }

    const TYPES: &[DtDef] = &[
        DtDef { name: "bit", data_type: -7, precision: 1, lit_pre: None, lit_suf: None, create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -7, dt_sub: None, radix: None, usertype: 16 },
        DtDef { name: "tinyint", data_type: -6, precision: 3, lit_pre: None, lit_suf: None, create_params: None, unsigned: Some(1), money: 0, auto_inc: Some(0), min_scale: Some(0), max_scale: Some(0), sql_dt: -6, dt_sub: None, radix: Some(10), usertype: 5 },
        DtDef { name: "bigint", data_type: -5, precision: 19, lit_pre: None, lit_suf: None, create_params: None, unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: Some(0), max_scale: Some(0), sql_dt: -5, dt_sub: None, radix: Some(10), usertype: 0 },
        DtDef { name: "image", data_type: -4, precision: 2_147_483_647, lit_pre: Some("0x"), lit_suf: None, create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -4, dt_sub: None, radix: None, usertype: 20 },
        DtDef { name: "varbinary", data_type: -3, precision: 8000, lit_pre: Some("0x"), lit_suf: None, create_params: Some("max length"), unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -3, dt_sub: None, radix: None, usertype: 4 },
        DtDef { name: "binary", data_type: -2, precision: 8000, lit_pre: Some("0x"), lit_suf: None, create_params: Some("length"), unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -2, dt_sub: None, radix: None, usertype: 3 },
        DtDef { name: "text", data_type: -1, precision: 2_147_483_647, lit_pre: Some("'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -1, dt_sub: None, radix: None, usertype: 19 },
        DtDef { name: "char", data_type: 1, precision: 8000, lit_pre: Some("'"), lit_suf: Some("'"), create_params: Some("length"), unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: 1, dt_sub: None, radix: None, usertype: 1 },
        DtDef { name: "numeric", data_type: 2, precision: 38, lit_pre: None, lit_suf: None, create_params: Some("precision,scale"), unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: Some(0), max_scale: Some(38), sql_dt: 2, dt_sub: None, radix: Some(10), usertype: 10 },
        DtDef { name: "decimal", data_type: 3, precision: 38, lit_pre: None, lit_suf: None, create_params: Some("precision,scale"), unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: Some(0), max_scale: Some(38), sql_dt: 3, dt_sub: None, radix: Some(10), usertype: 24 },
        DtDef { name: "money", data_type: 3, precision: 19, lit_pre: Some("$"), lit_suf: None, create_params: None, unsigned: Some(0), money: 1, auto_inc: Some(0), min_scale: Some(4), max_scale: Some(4), sql_dt: 3, dt_sub: None, radix: Some(10), usertype: 11 },
        DtDef { name: "smallmoney", data_type: 3, precision: 10, lit_pre: Some("$"), lit_suf: None, create_params: None, unsigned: Some(0), money: 1, auto_inc: Some(0), min_scale: Some(4), max_scale: Some(4), sql_dt: 3, dt_sub: None, radix: Some(10), usertype: 21 },
        DtDef { name: "int", data_type: 4, precision: 10, lit_pre: None, lit_suf: None, create_params: None, unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: Some(0), max_scale: Some(0), sql_dt: 4, dt_sub: None, radix: Some(10), usertype: 7 },
        DtDef { name: "smallint", data_type: 5, precision: 5, lit_pre: None, lit_suf: None, create_params: None, unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: Some(0), max_scale: Some(0), sql_dt: 5, dt_sub: None, radix: Some(10), usertype: 6 },
        DtDef { name: "float", data_type: 6, precision: 15, lit_pre: None, lit_suf: None, create_params: None, unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: None, max_scale: None, sql_dt: 6, dt_sub: None, radix: Some(10), usertype: 8 },
        DtDef { name: "real", data_type: 7, precision: 7, lit_pre: None, lit_suf: None, create_params: None, unsigned: Some(0), money: 0, auto_inc: Some(0), min_scale: None, max_scale: None, sql_dt: 7, dt_sub: None, radix: Some(10), usertype: 23 },
        DtDef { name: "varchar", data_type: 12, precision: 8000, lit_pre: Some("'"), lit_suf: Some("'"), create_params: Some("max length"), unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: 12, dt_sub: None, radix: None, usertype: 2 },
        DtDef { name: "nchar", data_type: -8, precision: 4000, lit_pre: Some("N'"), lit_suf: Some("'"), create_params: Some("length"), unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -8, dt_sub: None, radix: None, usertype: 0 },
        DtDef { name: "nvarchar", data_type: -9, precision: 4000, lit_pre: Some("N'"), lit_suf: Some("'"), create_params: Some("max length"), unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -9, dt_sub: None, radix: None, usertype: 0 },
        DtDef { name: "ntext", data_type: -10, precision: 1_073_741_823, lit_pre: Some("N'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -10, dt_sub: None, radix: None, usertype: 0 },
        DtDef { name: "uniqueidentifier", data_type: -11, precision: 36, lit_pre: Some("'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -11, dt_sub: None, radix: None, usertype: 0 },
        DtDef { name: "xml", data_type: -16, precision: 0, lit_pre: Some("N'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: -16, dt_sub: None, radix: None, usertype: 0 },
        DtDef { name: "date", data_type: 91, precision: 10, lit_pre: Some("'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: None, max_scale: None, sql_dt: 9, dt_sub: Some(1), radix: None, usertype: 0 },
        DtDef { name: "time", data_type: 92, precision: 16, lit_pre: Some("'"), lit_suf: Some("'"), create_params: Some("scale"), unsigned: None, money: 0, auto_inc: None, min_scale: Some(0), max_scale: Some(7), sql_dt: 9, dt_sub: Some(2), radix: None, usertype: 0 },
        DtDef { name: "datetime", data_type: 93, precision: 23, lit_pre: Some("'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: Some(3), max_scale: Some(3), sql_dt: 9, dt_sub: Some(3), radix: None, usertype: 12 },
        DtDef { name: "smalldatetime", data_type: 93, precision: 16, lit_pre: Some("'"), lit_suf: Some("'"), create_params: None, unsigned: None, money: 0, auto_inc: None, min_scale: Some(0), max_scale: Some(0), sql_dt: 9, dt_sub: Some(3), radix: None, usertype: 22 },
        DtDef { name: "datetime2", data_type: 93, precision: 27, lit_pre: Some("'"), lit_suf: Some("'"), create_params: Some("scale"), unsigned: None, money: 0, auto_inc: None, min_scale: Some(0), max_scale: Some(7), sql_dt: 9, dt_sub: Some(3), radix: None, usertype: 0 },
        DtDef { name: "datetimeoffset", data_type: -155, precision: 34, lit_pre: Some("'"), lit_suf: Some("'"), create_params: Some("scale"), unsigned: None, money: 0, auto_inc: None, min_scale: Some(0), max_scale: Some(7), sql_dt: -155, dt_sub: None, radix: None, usertype: 0 },
    ];

    let rows: Vec<Vec<SqlValue>> = TYPES
        .iter()
        .filter(|d| filter_dt.map(|f| d.data_type == f).unwrap_or(true))
        .map(|d| {
            vec![
                SqlValue::String(d.name.into()),
                SqlValue::I16(d.data_type),
                SqlValue::I32(d.precision),
                d.lit_pre.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null),
                d.lit_suf.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null),
                d.create_params.map(|s| SqlValue::String(s.into())).unwrap_or(SqlValue::Null),
                SqlValue::I16(1),
                SqlValue::I16(0),
                SqlValue::I16(3),
                d.unsigned.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                SqlValue::I16(d.money),
                d.auto_inc.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                SqlValue::String(d.name.into()),
                d.min_scale.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                d.max_scale.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                SqlValue::I16(d.sql_dt),
                d.dt_sub.map(SqlValue::I16).unwrap_or(SqlValue::Null),
                d.radix.map(SqlValue::I32).unwrap_or(SqlValue::Null),
                SqlValue::Null,
                SqlValue::I16(d.usertype),
            ]
        })
        .collect();

    let mut out = ExecResult::default();
    out.push_result_set(ResultSet { columns, rows });
    out.return_status = Some(0);
    Ok(out)
}

// AGT: SQL Server Agent glue (logic and persistence live in cassql-agent).
pub fn raft_agent_call(stmt: &Statement) -> Option<(String, Vec<cassql_agent::Param>)> {
    use cassql_sql_parser::Literal;
    let Statement::Exec(ExecStmt { target: ExecTarget::Procedure(target), args, return_var: None }) = stmt else { return None; };
    let [db, schema, proc] = target.parts.as_slice() else { return None; };
    if !db.eq_ignore_ascii_case("msdb") || !schema.eq_ignore_ascii_case("dbo") { return None; }
    let proc = proc.to_ascii_lowercase();
    let job: &[&str] = &["job_name", "job_id"];
    let schedule: &[&str] = &["schedule_id", "schedule_name"];
    let freq: &[&str] = &["freq_type", "freq_interval", "freq_subday_type", "freq_subday_interval", "freq_recurrence_factor",
        "active_start_date", "active_end_date", "active_start_time", "active_end_time"];
    let (selectors, options, frequency): (&[&str], &[&str], &[&str]) = match proc.as_str() {
        "sp_add_job" => (&[], &["job_name", "enabled", "description"], &[]),
        "sp_update_job" => (job, &["new_name", "enabled", "description"], &[]),
        "sp_add_jobstep" | "sp_update_jobstep" => (job,
            &["step_id", "step_name", "new_name", "command", "subsystem", "database_name", "on_success_action", "on_fail_action"], &[]),
        "sp_add_schedule" => (&[], &["schedule_name", "enabled"], freq),
        "sp_update_schedule" => (schedule, &["new_name", "enabled"], freq),
        "sp_add_jobschedule" => (job, &["name", "enabled"], freq),
        "sp_attach_schedule" => (job, schedule, &[]),
        "sp_start_job" | "sp_help_jobhistory" => (job, &[], &[]),
        _ => return None,
    };
    let mut seen = std::collections::HashSet::new();
    let mut params = Vec::with_capacity(args.len());
    for arg in args {
        let key = arg.name.as_deref()?.strip_prefix('@')?.to_ascii_lowercase();
        if arg.output || !seen.insert(key.clone())
            || !(selectors.contains(&key.as_str()) || options.contains(&key.as_str()) || frequency.contains(&key.as_str()))
        { return None; }
        let Expr::Literal(value) = &arg.value else { return None; };
        match (key.as_str(), value) {
            ("command", Literal::String(text) | Literal::NString(text)) if !text.trim().is_empty() => {},
            ("subsystem", Literal::String(text) | Literal::NString(text)) if text.eq_ignore_ascii_case("TSQL") => {},
            ("database_name", Literal::String(text) | Literal::NString(text)) if text.eq_ignore_ascii_case("master") => {},
            ("job_id", Literal::String(text) | Literal::NString(text)) if uuid::Uuid::parse_str(text).is_ok() => {},
            ("job_name" | "step_name" | "new_name" | "schedule_name" | "name", Literal::String(text) | Literal::NString(text))
                if !text.trim().is_empty() && text.len() <= 128 => {},
            ("description", Literal::String(text) | Literal::NString(text)) if text.len() <= 1024 => {},
            ("enabled", Literal::Int(0 | 1)) | ("on_success_action", Literal::Int(1 | 3)) | ("on_fail_action", Literal::Int(2)) => {},
            ("step_id" | "schedule_id", Literal::Int(value)) if *value > 0 && i32::try_from(*value).is_ok() => {},
            (key, Literal::Int(value)) if frequency.contains(&key) && (0..=i64::from(i32::MAX)).contains(value) => {},
            _ => return None,
        }
        params.push((Some(key), value.to_sql_value(), false));
    }
    let job_selected = seen.contains("job_id") ^ seen.contains("job_name");
    let schedule_selected = seen.contains("schedule_id") ^ seen.contains("schedule_name");
    let valid = match proc.as_str() {
        "sp_add_job" => seen.contains("job_name"),
        "sp_add_jobstep" => job_selected && seen.contains("step_name") && seen.contains("command") && !seen.contains("new_name"),
        "sp_update_jobstep" => job_selected && (seen.contains("step_id") || seen.contains("step_name")),
        "sp_add_schedule" => seen.contains("schedule_name"),
        "sp_update_schedule" => schedule_selected,
        "sp_add_jobschedule" => job_selected && seen.contains("name"),
        "sp_attach_schedule" => job_selected && schedule_selected,
        "sp_help_jobhistory" => params.is_empty() || job_selected,
        _ => job_selected,
    };
    valid.then_some((proc, params))
}

pub fn raft_agent_result(out: cassql_agent::ProcOut) -> ExecResult {
    let mut result = ExecResult::default();
    for table in out.tables { result.push_result_set(agt_table_to_result_set(table)); }
    result.info_messages = out.messages;
    result.return_status = Some(out.status);
    result
}

fn agt_exec_proc(
    engine: &Engine,
    session: &SessionState,
    name: &str,
    params: &[(Option<String>, SqlValue, bool)],
) -> CasResult<ExecResult> {
    crate::sec::check_agent(engine, session, "EXECUTE", name)?;
    if name.starts_with("sp_add_") || name.starts_with("sp_update_") || name.starts_with("sp_delete_")
        || matches!(name, "sp_attach_schedule" | "sp_detach_schedule" | "sp_start_job" | "sp_stop_job" | "sp_purge_jobhistory")
    {
        crate::ensure_session_can_write(engine, session)?;
    }
    // Sem autenticação o nome do login é o que o cliente mandar, e o dono do trabalho precisa ser sysadmin.
    let login = if session.auth_disabled { "sa" } else { &session.login_name };
    let out = {
        let mut a = engine.agent.lock().map_err(|_| CasError::Storage("agent lock poisoned".into()))?;
        a.call_proc(name, params, login)?
    };
    let mut res = ExecResult::default();
    for t in out.tables {
        res.push_result_set(agt_table_to_result_set(t));
    }
    res.output_params = out.outputs;
    res.info_messages = out.messages;
    if let Some(id) = out.start_job {
        agt_run_job(engine, id, session)?;
    }
    res.return_status = Some(out.status);
    Ok(res)
}

pub fn agt_table_to_result_set(t: cassql_agent::AgentTable) -> ResultSet {
    ResultSet {
        columns: t
            .cols
            .into_iter()
            .map(|(name, sql_type)| TypedColumn { name, sql_type, nullable: true })
            .collect(),
        rows: t.rows,
    }
}

/// Runs a job now (sp_start_job). The agent lock is NOT held while steps execute.
/// ponytail: synchronous (SQL Server starts it asynchronously); a long step blocks the caller.
fn agt_run_job(engine: &Engine, job_id: uuid::Uuid, caller: &SessionState) -> CasResult<()> {
    let job = {
        let a = engine.agent.lock().map_err(|_| CasError::Storage("agent lock poisoned".into()))?;
        a.get_job(job_id).cloned().ok_or_else(|| CasError::NotFound(format!("job {}", job_id)))?
    };
    cassql_agent::log_job_start(&job.name, &caller.login_name);
    let entries = cassql_agent::execute_job(&job, &format!("User {}", caller.login_name), |db, cmd| {
        crate::sec::check_agent_owner(engine, &job.owner)?;
        let mut sess = engine.new_session();
        sess.login_name = "sa".to_string();
        sess.app_name = "SQLAgent - TSQL JobStep".to_string();
        if !db.is_empty() && !sess.current_db.eq_ignore_ascii_case(db) {
            let use_sql = format!("USE [{}]", db.replace(']', "]]"));
            if let Err(e) = engine.execute_in_session(&mut sess, &use_sql) {
                engine.close_session(&mut sess);
                return Err(e.to_string());
            }
        }
        let res = engine
            .execute_in_session(&mut sess, cmd)
            .and_then(|r| {
                // statement errors come back as ExecEvent::Error inside Ok (batch not aborted): the step must fail.
                match r.events.iter().find_map(|e| match e {
                    crate::ExecEvent::Error(x) if x.number != 3621 => Some((x.number, x.message.clone())),
                    _ => None,
                }) {
                    Some((number, message)) => Err(CasError::Sql { number, message }),
                    None => Ok(r),
                }
            })
            .map(|r| if r.message.is_empty() { "Executed as user: sa.  The step succeeded.".to_string() } else { format!("Executed as user: sa. {}  The step succeeded.", r.message) })
            .map_err(|e| match e {
                CasError::Sql { number, message } => format!("Executed as user: sa. {} [SQLSTATE 42000] (Error {}).  The step failed.", message, number),
                other => other.to_string(),
            });
        engine.close_session(&mut sess);
        res
    }, || crate::ensure_not_killed(engine, caller).is_err());
    cassql_agent::log_job_end(&job.name, &entries);
    let mut a = engine.agent.lock().map_err(|_| CasError::Storage("agent lock poisoned".into()))?;
    a.record_run(job_id, entries)
}
