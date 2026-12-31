use cassql_sql_parser::{AssemblyPermissionSet, ClrStmt, ExecTarget, FunctionReturn};

use super::*;
use cassql_exec::clr_raft::{Inspection, InsertTarget, Invocation};

#[derive(Deserialize, Serialize)]
pub(super) struct Materialized {
    pub(super) result: ExecResult,
    pub(super) target: Option<InsertTarget>,
    #[serde(default)]
    pub(super) invocation: Option<Invocation>,
}

pub(super) enum ClrRequest { Ddl, Call { statement: Box<Statement>, target: Option<InsertTarget> } }

fn refusal() -> CasError {
    CasError::Sql { number: 40510, message: "CLR Raft aceita assemblies SAFE em hexadecimal e chamadas diretas; gatilhos, agregados e tipos externos são recusados.".into() }
}

pub(super) fn classify(stmt: &Statement) -> Option<CasResult<ClrRequest>> {
    let hex = |source: &Expr| matches!(source, Expr::Literal(Literal::Hex(bytes)) if !bytes.is_empty());
    let safe = |set: Option<AssemblyPermissionSet>| set.is_none_or(|set| set == AssemblyPermissionSet::Safe);
    let allowed = match stmt {
        Statement::Clr(ClrStmt::CreateAssembly { name, authorization, sources, permission_set }) => identifier(name)
            && authorization.as_deref().is_none_or(identifier) && !sources.is_empty() && sources.iter().all(hex) && safe(*permission_set),
        Statement::Clr(ClrStmt::AlterAssembly { name, source, permission_set, .. }) => identifier(name)
            && source.as_ref().is_none_or(hex) && safe(*permission_set),
        Statement::Clr(ClrStmt::DropAssembly { names, .. }) => !names.is_empty() && names.iter().all(|name| identifier(name)),
        Statement::Clr(_) => false,
        Statement::CreateProcedure { name, external: Some(_), .. } | Statement::AlterProcedure { name, external: Some(_), .. }
        | Statement::CreateFunction { name, external: Some(_), returns: FunctionReturn::Scalar(_) | FunctionReturn::ClrTable { .. }, .. }
        | Statement::AlterFunction { name, external: Some(_), returns: FunctionReturn::Scalar(_) | FunctionReturn::ClrTable { .. }, .. } => table(name),
        _ if stmt.external_name().is_some() => false,
        Statement::Exec(call) => {
            let ExecTarget::Procedure(name) = &call.target else { return None; };
            let system = name.parts.len() == 1 || name.parts.len() == 2 && name.schema().is_some_and(|s| s.eq_ignore_ascii_case("sys"));
            let literal = |arg: &cassql_sql_parser::ExecArg| !arg.output && matches!(arg.value, Expr::Literal(_));
            match name.name().to_ascii_lowercase().as_str() {
                "sp_add_trusted_assembly" | "sp_drop_trusted_assembly" if system => call.return_var.is_none() && call.args.iter().all(literal),
                "sp_configure" if system => matches!(call.args.as_slice(), [name, value]
                    if call.return_var.is_none() && name.name.is_none() && value.name.is_none() && literal(name) && literal(value)
                        && matches!(&name.value, Expr::Literal(Literal::String(s) | Literal::NString(s)) if s.eq_ignore_ascii_case("clr enabled"))
                        && matches!(value.value, Expr::Literal(Literal::Int(0 | 1)))),
                _ if call_shape(stmt) => return Some(Ok(ClrRequest::Call { statement: Box::new(stmt.clone()), target: None })),
                _ => return None,
            }
        }
        Statement::Reconfigure { with_override } => !with_override,
        Statement::DropProcedure { names, .. } | Statement::DropFunction { names, .. } => matches!(names.as_slice(), [name] if table(name)),
        Statement::Insert { ctes, table: name, columns, output: None, source } if ctes.is_empty() && table(name)
            && columns.iter().all(|column| identifier(column)) => {
            let statement = match source {
                InsertSource::Exec(call) => Statement::Exec(call.clone()),
                InsertSource::Query(query) => Statement::Query(query.clone()),
                _ => return None,
            };
            if !call_shape(&statement) { return None; }
            return Some(Ok(ClrRequest::Call { statement: Box::new(statement), target: Some(InsertTarget { table: name.parts.clone(), columns: columns.clone() }) }));
        }
        Statement::Query(_) if call_shape(stmt) => return Some(Ok(ClrRequest::Call { statement: Box::new(stmt.clone()), target: None })),
        _ => return None,
    };
    Some(allowed.then_some(ClrRequest::Ddl).ok_or_else(refusal))
}

/// Definição ou configuração do C# que cada nó aplica com os metadados lidos no líder.
pub(super) fn definition(stmt: &Statement) -> bool { matches!(classify(stmt), Some(Ok(ClrRequest::Ddl))) }

fn module_name(name: &ObjectName) -> bool {
    name.parts.len() == 2 && name.parts.iter().all(|part| identifier(part))
        && name.schema().is_some_and(|schema| !schema.eq_ignore_ascii_case("sys"))
        && !["sp_", "xp_"].iter().any(|prefix| name.name().to_ascii_lowercase().starts_with(prefix))
}

fn call_shape(stmt: &Statement) -> bool {
    let value = |expr: &Expr| constant(expr, &HashSet::new());
    match stmt {
        Statement::Exec(call) => matches!(&call.target, ExecTarget::Procedure(name) if module_name(name))
            && call.return_var.is_none() && call.args.iter().all(|arg| !arg.output && value(&arg.value)),
        Statement::Query(query) => {
            let SetExpr::Select(select) = &query.body else { return false; };
            if !query.ctes.is_empty() || !query.order_by.is_empty() || query.for_clause.is_some() || query.offset_fetch.is_some()
                || query.max_recursion.is_some() || select.distinct || select.into.is_some() || select.top.is_some()
                || !select.group_by.is_empty() || select.having.is_some() || select.where_clause.is_some() { return false; }
            match (select.from.as_slice(), select.projection.as_slice()) {
                ([], [SelectItem::Expr { expr: Expr::Function { name, args, distinct: false, over: None, within_group }, .. }]) =>
                    module_name(name) && within_group.is_empty() && args.iter().all(|arg| matches!(arg, FunctionArg::Expr(expr) if value(expr))),
                ([from], [SelectItem::Wildcard]) => from.joins.is_empty() && matches!(&from.relation,
                    TableFactor::TableFunction { name, args, .. } if module_name(name) && args.iter().all(value)),
                _ => false,
            }
        }
        _ => false,
    }
}

impl Backend {
    pub(super) async fn prepare_clr(&self, epoch: LeaderEpoch, session: &SessionState, stmt: Statement, request: ClrRequest,
        cancel: Option<watch::Receiver<bool>>) -> CasResult<(Vec<Inspection>, Option<Materialized>)> {
        self.node.require_sql_v2(epoch).await?;
        let node = self.node.clone();
        let spid = session.session_id;
        let mut caller = SessionState { session_id: spid, login_name: session.login_name.clone(), cluster_principal_id: session.cluster_principal_id,
            current_db: session.current_db.clone(), ..Default::default() };
        let interrupted = || cancel.as_ref().is_some_and(|signal| *signal.borrow())
            .then(|| CasError::Sql { number: 0, message: "Chamada C# cancelada; nada foi proposto.".into() });
        if let Some(error) = interrupted() { return Err(error); }
        // Com o líder trocado ou alguém pedindo a admissão exclusiva (encerramento ou cópia de estado),
        // o resultado seria descartado: interrompe em vez de segurar quem espera.
        let discarded = || if self.node.leader_epoch() != Some(epoch) {
            Some(CasError::Sql { number: 976, message: "Este nó deixou de ser o líder Raft durante a chamada C#; nada foi proposto. Reconecte pelo gateway rw.".into() })
        } else {
            self.machine.tds_admission.try_read().is_err().then(|| CasError::Sql { number: 976,
                message: "Chamada C# interrompida pelo encerramento ou pela cópia de estado deste nó; nada foi proposto.".into() })
        };
        let work = self.read_on_machine(move |machine| {
            let gate = machine.gate.lock().map_err(|_| unclean())?;
            if gate.epoch != Some(epoch) || node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
            let engine = machine.engine()?;
            engine.auth.authorize_cluster_login(&caller.login_name, caller.cluster_principal_id)?;
            match request {
                ClrRequest::Ddl => {
                    drop(gate);
                    Ok((cassql_exec::clr_raft::prepare_ddl(&engine, &mut caller, &stmt)?, None))
                }
                ClrRequest::Call { statement, target } => {
                    let invocation = cassql_exec::clr_raft::prepare_call(&engine, &caller, &statement)?;
                    if let Some(target) = &target {
                        // A regra da aplicação, no mesmo formato V2 (tipos do Ledger), antes de rodar o C#.
                        let insert = Statement::Insert { ctes: Vec::new(), table: ObjectName { parts: target.table.clone() },
                            columns: target.columns.clone(), output: None, source: InsertSource::Values(Vec::new()) };
                        det::raft_sql_v2_scope(0, || cassql_exec::procedural::validate_raft_dml_in_database(&engine, &insert, &caller.current_db))?;
                    }
                    drop(gate);
                    let result = cassql_exec::clr_raft::invoke(&engine, &mut caller, &statement)?;
                    let gate = machine.gate.lock().map_err(|_| unclean())?;
                    if gate.epoch != Some(epoch) || node.leader_epoch() != Some(epoch) { return Err(indeterminate()); }
                    invocation.verify(&engine, &caller)?;
                    Ok((Vec::new(), Some(Materialized { result, target, invocation: Some(invocation) })))
                }
            }
        });
        tokio::pin!(work);
        let mut stop = None;
        let outcome = loop {
            tokio::select! {
                outcome = &mut work => break outcome,
                // O C# só olha o pedido pelo SPID; aqui ele é repassado enquanto a chamada roda.
                _ = tokio::time::sleep(Duration::from_millis(50)), if stop.is_none() => {
                    stop = interrupted().or_else(discarded);
                    if stop.is_some() { cassql_types::cancel::request(spid); }
                }
            }
        };
        cassql_types::cancel::clear(spid);
        match stop.or_else(interrupted) { Some(error) => Err(error), None => outcome }
    }
}
