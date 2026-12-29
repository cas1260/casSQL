use super::*;

type Parameter = (Option<String>, SqlValue, bool);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command { Flush, RemoveQuery, RemovePlan, Reset, Force, Unforce }

impl Command {
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Flush => &[],
            Self::RemoveQuery => &["query_id"],
            Self::RemovePlan | Self::Reset => &["plan_id"],
            Self::Force => &["query_id", "plan_id", "disable_optimized_plan_forcing", "replica_group_id"],
            Self::Unforce => &["query_id", "plan_id", "replica_group_id"],
        }
    }

    fn required(self) -> usize {
        match self { Self::Flush => 0, Self::Force | Self::Unforce => 2, _ => 1 }
    }
}

pub(crate) fn system_proc(engine: &Engine, session: &SessionState, qualified: &str, name: &str, params: &[Parameter]) -> Option<CasResult<ExecResult>> {
    let command = match name {
        "sp_query_store_flush_db" => Command::Flush,
        "sp_query_store_remove_query" => Command::RemoveQuery,
        "sp_query_store_remove_plan" => Command::RemovePlan,
        "sp_query_store_reset_exec_stats" => Command::Reset,
        "sp_query_store_force_plan" => Command::Force,
        "sp_query_store_unforce_plan" => Command::Unforce,
        _ => return None,
    };
    if qualified.rsplit('.').nth(1).is_some_and(|schema| !schema.is_empty() && !schema.eq_ignore_ascii_case("sys") && !schema.eq_ignore_ascii_case("dbo")) {
        return None;
    }
    Some(execute(engine, session, command, name, params))
}

fn sql_error(number: i32, message: impl Into<String>) -> CasError { CasError::Sql { number, message: message.into() } }

fn arguments(command: Command, name: &str, params: &[Parameter]) -> CasResult<[Option<i64>; 4]> {
    let names = command.arguments();
    if params.len() < command.required() {
        return Err(sql_error(313, format!("An insufficient number of arguments were supplied for the procedure or function {name}.")));
    }
    if params.len() > names.len() {
        return Err(sql_error(8144, format!("Procedure or function {name} has too many arguments specified.")));
    }
    let mut args = [None; 4];
    for (position, (key, value, _)) in params.iter().enumerate() {
        let i = key.as_ref().map_or(Some(position), |key| names.iter().position(|name| key.trim_start_matches('@').eq_ignore_ascii_case(name)))
            .ok_or_else(|| sql_error(8145, format!("{} is not a parameter for procedure {name}.", key.as_deref().unwrap_or_default())))?;
        if args[i].is_some() { return Err(sql_error(8144, format!("Procedure or function {name} has too many arguments specified."))); }
        let expected = if names[i] == "disable_optimized_plan_forcing" { SqlType::Bit } else { SqlType::BigInt };
        let type_error = || sql_error(214, format!("Procedure expects parameter '@{}' of type '{}'.", names[i], if expected == SqlType::Bit { "bit" } else { "bigint" }));
        let value = implicit_convert(value, &expected).map_err(|_| type_error())?;
        args[i] = Some(value.to_i64().map_err(|_| type_error())?);
    }
    if args[..command.required()].iter().any(Option::is_none) {
        return Err(sql_error(313, format!("An insufficient number of arguments were supplied for the procedure or function {name}.")));
    }
    Ok(args)
}

fn execute(engine: &Engine, session: &SessionState, command: Command, name: &str, params: &[Parameter]) -> CasResult<ExecResult> {
    let query_store = &engine.query_store;
    if !query_store.local || cassql_core::det::is_active() {
        return Err(sql_error(40510, "O Repositório de Consultas não é suportado no cluster Raft."));
    }
    let db = &session.current_db;
    check_database_open(engine, session, db, false)?;
    if let Some(caller) = sec::caller_to_check(engine, session) {
        if engine.auth.authorize_database(&caller, db, cassql_auth::Permission::Alter).is_err() {
            return Err(sql_error(12421, "User does not have necessary permissions to execute Query Store stored procedure."));
        }
    }
    let [first, second, third, fourth] = arguments(command, name, params)?;
    let (a, b) = (first.unwrap_or_default(), second.unwrap_or_default());
    let cat = engine.catalog.lock().unwrap();
    let db = cat.get_database(db).ok_or_else(|| sql_error(911, format!("Database '{db}' does not exist. Make sure that the name is entered correctly.")))?;
    let id = db.database_id;
    let enabled = query_store.shared.stores.lock().unwrap().get(&id).is_some_and(Store::enabled);
    let force = matches!(command, Command::Force | Command::Unforce);
    let out = ExecResult { return_status: Some(0), ..ExecResult::default() };
    if !enabled && force {
        return Err(sql_error(12405, format!("The command failed because the query store is not enabled for database ({id}). Make sure that the query store is enabled for the database and rerun the command.")));
    }
    if command == Command::Reset && !enabled { return Ok(out); }
    if command == Command::Flush {
        drop(cat);
        query_store.shared.flush(id, Utc::now().timestamp_millis(), true).map_err(storage_error)?;
        return Ok(out);
    }
    let missing_query = || sql_error(12402, format!("Query with provided query_id ({a}) is not found in the Query Store for database ({id}). Check the query_id value and rerun the command."));
    let missing_plan = || sql_error(12403, format!("Query plan with provided plan_id ({a}) is not found in the Query Store for database ({id}). Check the plan_id value and rerun the command."));
    let replica = if command == Command::Force { fourth } else { third };
    query_store.update(id, |store| {
        let data = &mut store.data;
        match command {
            Command::RemoveQuery => {
                if !data.queries.iter().any(|query| query.id == a) { return Err(missing_query()); }
                data.prune(a);
            }
            Command::RemovePlan | Command::Reset => {
                let pos = data.plans.iter().position(|plan| plan.id == a).ok_or_else(missing_plan)?;
                if command == Command::RemovePlan {
                    if data.plans[pos].forced {
                        return Err(sql_error(12426, format!("Plan with provided plan id ({a}) cannot be deleted since it has active forcing policy.")));
                    }
                    data.plans.remove(pos);
                }
                data.stats.retain(|stats| stats.plan != a);
                data.prune_intervals();
            }
            Command::Force | Command::Unforce => {
                if !data.queries.iter().any(|query| query.id == a) { return Err(missing_query()); }
                let pos = data.plans.iter().position(|plan| plan.query == a && plan.id == b && matches!(replica, None | Some(1)))
                    .ok_or_else(|| sql_error(12406, format!("Query plan with provided plan_id ({b}) is not found in the Query Store for query ({a}). Check the plan_id value and rerun the command.")))?;
                if command == Command::Force {
                    for plan in data.plans.iter_mut().filter(|plan| plan.query == a) { plan.forced = false; }
                }
                let selected = &mut data.plans[pos];
                selected.forced = command == Command::Force;
                selected.disable_optimized = selected.forced && third.unwrap_or(0) != 0;
                selected.failure_count = 0;
                selected.failure_reason = 0;
            }
            Command::Flush => unreachable!(),
        }
        Ok(())
    }).map_err(storage_error).map_err(|error| match (command, error) {
        (Command::Force | Command::Unforce, CasError::Sql { number: 12402, message }) => sql_error(12402, format!("\u{1}{message}")),
        (Command::Reset, CasError::Sql { number: 12403, message }) => sql_error(12403, format!("\u{1}{message}")),
        (_, error) => error,
    })?;
    Ok(out)
}

fn storage_error(error: CasError) -> CasError {
    if matches!(error, CasError::Sql { .. }) { return error; }
    tracing::warn!(%error, "Falha ao executar procedimento do Repositório de Consultas");
    sql_error(12408, "An operation to read/write to the Query Store failed. Check the error logs to correct the source of the read/write failure")
}
