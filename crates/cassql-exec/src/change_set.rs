//! Imagens lógicas de linhas de uma transação. O transporte e a publicação Raft ficam no chamador.

use std::collections::{BTreeMap, HashMap};

use cassql_catalog::{CatalogManager, IndexCatalogMeta, TableMeta};
use cassql_core::{det, CasError, CasResult, TxnId};
use cassql_sql_parser::{ObjectName, Statement};
use cassql_storage::{IndexMeta, RowId, StorageManager};
use cassql_txn::UndoEntry;
use cassql_types::SqlValue;
use serde::{Deserialize, Serialize};

use crate::{Engine, SessionState};
pub use cassql_core::det::{CounterChange, CounterKey, CounterKind};

thread_local! {
    static LEAD_INTERRUPTED: std::cell::RefCell<Option<Box<dyn Fn() -> bool>>> = const { std::cell::RefCell::new(None) };
}

/// Quem leva aos outros nós o que esta thread executa. Sem líder na thread, o motor confirma sozinho, como fora do cluster.
pub trait Leader {
    /// Abre a transação com `open`, quando este nó puder admiti-la.
    fn begin(&self, engine: &Engine, open: &mut dyn FnMut() -> CasResult<TxnId>) -> CasResult<TxnId>;

    /// Confirma o nível externo de `tid` em todos os nós. No erro 40511 só o log decide o fim dela: quem chama não a desfaz
    /// nem a usa mais. Em outro erro, a transação que continuar ativa é de quem chama.
    fn commit(&self, engine: &Engine, session: &SessionState, tid: TxnId) -> CasResult<()>;

    /// Identidade de uma transação no livro Ledger, única em todo o cluster. É chamado com o catálogo preso.
    fn ledger_transaction(&self) -> CasResult<u64>;

    /// Erro quando a execução deve parar: a liderança mudou ou a conexão caiu.
    fn check(&self) -> CasResult<()>;

    /// Como `check`, para uma chamada C#: ela também para se o nó estiver encerrando ou instalando cópia de estado.
    fn check_call(&self) -> CasResult<()>;

    /// Filas lidas por uma transação que a sessão desfez: a volta conta para a mensagem venenosa em todos os nós.
    fn poisoned(&self, queues: Vec<String>);

    /// Dorme sem prender comando de estrutura nem imagem, se não houver transação aberta.
    fn idle(&self, duration: std::time::Duration);

    /// Executa uma definição permanente em todos os nós, na mesma posição do log. `sql` é o texto só desta instrução.
    fn define(&self, engine: &Engine, session: &SessionState, stmt: &Statement, sql: &str) -> CasResult<crate::ExecResult>;
}

fn broker_route(command: &cassql_sql_parser::BrokerStmt) -> Route {
    use cassql_sql_parser::BrokerStmt::*;
    match command {
        Route { .. } | RemoteBinding { .. } | Endpoint { .. } => self::Route::Refuse("Service Broker entre servidores"),
        BeginDialog { .. } | BeginConversationTimer { .. } | Send { .. } | EndConversation { .. } | Receive { .. } | GetConversationGroup { .. }
            | MoveConversation { .. } | WaitFor { .. } => self::Route::Here,
        CreateMessageType { .. } | AlterMessageType { .. } | DropMessageType { .. } | CreateContract { .. } | DropContract { .. }
            | CreateQueue { .. } | AlterQueue { .. } | DropQueue { .. } | CreateService { .. } | AlterService { .. } | DropService { .. } => self::Route::Define,
    }
}

/// Fecha o bloco aberto: grava em todos os nós.
pub(crate) fn ledger_digest(call: &cassql_sql_parser::ExecStmt) -> bool {
    matches!(&call.target, cassql_sql_parser::ExecTarget::Procedure(name) if name.parts.len() <= 2
        && name.schema().is_none_or(|schema| schema.eq_ignore_ascii_case("sys")) && name.name().eq_ignore_ascii_case("sp_generate_database_ledger_digest"))
        && call.args.is_empty() && call.return_var.is_none()
}

/// Configuração e lista de confiança do C#; quem replica confere os argumentos.
fn clr_setting(call: &cassql_sql_parser::ExecStmt) -> bool {
    matches!(&call.target, cassql_sql_parser::ExecTarget::Procedure(name) if name.parts.len() <= 2
        && name.schema().is_none_or(|schema| schema.eq_ignore_ascii_case("sys"))
        && ["sp_configure", "sp_add_trusted_assembly", "sp_drop_trusted_assembly"].iter().any(|known| name.name().eq_ignore_ascii_case(known)))
        && !call.args.is_empty()
}

/// Transações Ledger de um conjunto replicado.
pub struct LedgerCommits(Vec<crate::ledger::Placed>);

pub fn touches_ledger(engine: &Engine, tid: TxnId) -> bool {
    !engine.txn.lock().unwrap().ledger_changes_for_commit(tid).is_empty()
}

/// Grava as linhas do livro na transação ainda aberta, para seguirem no conjunto. O chamador prepara uma por vez, até o desfecho.
pub fn prepare_ledger(engine: &Engine, session: &SessionState, tid: TxnId) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    let txn = engine.txn.lock().unwrap();
    let changes = txn.ledger_changes_for_commit(tid);
    if changes.is_empty() { return Ok(()); }
    engine.ledger.lock().unwrap().prepare(engine, &mut cat, &txn, tid, session, changes)?;
    txn.mark_ledger_prepared(tid);
    Ok(())
}

pub fn ledger_follows(engine: &Engine, commits: &LedgerCommits) -> bool { engine.ledger.lock().unwrap().follows(&commits.0) }

/// Antes de publicar as linhas: quem prepara a próxima já precisa ver o livro avançado.
pub fn confirm_ledger(engine: &Engine, commits: LedgerCommits) { engine.ledger.lock().unwrap().confirm_placed(commits.0); }

enum Route { Here, Define, Refuse(&'static str) }

fn refused(what: &str) -> CasError {
    CasError::Sql { number: 40510, message: format!("{what} não é suportado no SQL Raft V4.") }
}

/// Definição que só muda o catálogo e guarda o texto do módulo. Criar não executa o corpo; cada instrução dele passa pela guarda ao rodar.
pub fn module_definition(stmt: &Statement) -> bool {
    stmt.external_name().is_none() && (whole_batch(stmt) || matches!(stmt, Statement::DropView { .. } | Statement::DropProcedure { .. }
        | Statement::DropFunction { .. } | Statement::DropTrigger { .. } | Statement::EnableDisableTrigger { on: Some(_), .. }
        | Statement::CreateSchema { .. } | Statement::DropSchema { .. } | Statement::CreateSynonym { .. } | Statement::DropSynonym { .. }
        | Statement::CreateType { .. } | Statement::DropType { .. }))
}

/// O motor guarda o lote inteiro como definição, com os comentários.
fn whole_batch(stmt: &Statement) -> bool {
    matches!(stmt, Statement::CreateView { .. } | Statement::AlterView { .. } | Statement::CreateProcedure { .. } | Statement::AlterProcedure { .. }
        | Statement::CreateFunction { .. } | Statement::AlterFunction { .. } | Statement::CreateTrigger { .. } | Statement::AlterTrigger { .. })
}

fn definition_text(batch: &str, stmt: &Statement) -> Option<String> {
    if whole_batch(stmt) {
        let parsed = cassql_sql_parser::parse_sql(&crate::eval::preprocess_sql(batch)).ok()?;
        return matches!(parsed.as_slice(), [only] if std::mem::discriminant(only) == std::mem::discriminant(stmt)).then(|| batch.to_owned());
    }
    let tokens = cassql_sql_lexer::tokenize_spanned(batch).ok()?;
    cassql_sql_parser::query_store_statement_text(batch, tokens, stmt)
}

/// Destino de cada instrução no líder, inclusive as aninhadas. O que não é capturado nem replicado é recusado antes de agir;
/// uma instrução nova na gramática cai na recusa.
fn route(stmt: &Statement) -> Route {
    let own = crate::session_object;
    match stmt {
        Statement::CreateTable { name, .. } | Statement::AlterTable { name, .. } | Statement::CreateIndex { table: name, .. }
            | Statement::DropIndex { table: Some(name), .. } | Statement::CreateProcedure { name, external: None, .. } if own(name) => Route::Here,
        Statement::DropTable { names, .. } | Statement::DropProcedure { names, .. } if names.iter().all(own) => Route::Here,
        Statement::DropTable { names, .. } | Statement::DropProcedure { names, .. } if names.iter().any(own) =>
            Route::Refuse("DROP de objetos temporários e permanentes juntos"),
        stmt if module_definition(stmt) => Route::Define,
        Statement::Exec(call) if ledger_digest(call) || clr_setting(call) => Route::Define,
        Statement::Clr(_) | Statement::Reconfigure { .. } => Route::Define,
        stmt if stmt.external_name().is_some() => Route::Define,
        Statement::Broker(command) => broker_route(command),
        // Administração do Agent: cada nó muda o próprio cadastro na mesma posição do log.
        Statement::Exec(_) if crate::procedural::raft_agent_call(stmt).is_some_and(|(name, _)| name != "sp_help_jobhistory") => Route::Define,
        // UPDATE STATISTICS só confere a permissão.
        Statement::AlterIndex { action, .. } if action == "STATISTICS" => Route::Here,
        Statement::Dbcc { command, .. } => match command.trim().to_ascii_uppercase().as_str() {
            "CHECKIDENT" => Route::Define,
            "USEROPTIONS" | "OPENTRAN" | "INPUTBUFFER" | "CHECKCONSTRAINTS" | "SHOW_STATISTICS" => Route::Here,
            _ => Route::Refuse("Este DBCC"),
        },
        Statement::Query(_) | Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. } | Statement::Merge { .. }
            | Statement::TruncateTable { .. } | Statement::Use { .. } | Statement::Declare { .. } | Statement::SetVariable { .. }
            | Statement::SetOption(_) | Statement::If { .. } | Statement::While { .. } | Statement::Break | Statement::Continue
            | Statement::Block(_) | Statement::TryCatch { .. } | Statement::Throw { .. } | Statement::Raiserror { .. } | Statement::Return(_)
            | Statement::Goto(_) | Statement::Label(_) | Statement::Exec(_) | Statement::Print(_) | Statement::DeclareCursor { .. }
            | Statement::OpenCursor { .. } | Statement::FetchCursor { .. } | Statement::CloseCursor { .. } | Statement::DeallocateCursor { .. }
            | Statement::WaitFor { .. } | Statement::BeginTran { .. } | Statement::Commit { .. } | Statement::Rollback { .. }
            | Statement::SaveTran { .. } => Route::Here,
        Statement::CreateTable { .. } | Statement::AlterTable { .. } | Statement::DropTable { .. } | Statement::CreateIndex { .. }
            | Statement::DropIndex { .. } | Statement::CreateSequence { .. } | Statement::AlterSequence { .. } | Statement::DropSequence { .. }
            | Statement::CreateDatabase { .. } | Statement::AlterDatabase { .. } | Statement::DropDatabase { .. }
            | Statement::CreateLogin { .. } | Statement::AlterLogin { .. } | Statement::DropLogin { .. } | Statement::CreateUser { .. }
            | Statement::AlterUser { .. } | Statement::DropUser { .. } | Statement::CreateRole { .. } | Statement::AlterRole { .. }
            | Statement::DropRole { .. } | Statement::CreateServerRole { .. } | Statement::AlterServerRole { .. }
            | Statement::DropServerRole { .. } | Statement::Permission { .. } => Route::Define,
        _ => Route::Refuse("Este comando"),
    }
}

/// `None`: a instrução roda neste nó, e o COMMIT leva as linhas dela. `Some`: já foi executada em todos.
pub(crate) fn define(engine: &Engine, session: &SessionState, stmt: &Statement, batch: Option<&str>) -> CasResult<Option<crate::ExecResult>> {
    let Some(leader) = leader() else { return Ok(None) };
    if permanent_select_into(stmt) { return Err(permanent_into_error()); }
    match route(stmt) {
        Route::Here => return Ok(None),
        Route::Refuse(what) => return Err(refused(what)),
        Route::Define => {}
    }
    if session.implicit_transactions && session.current_txn.is_none() {
        return Err(refused("Definição permanente com IMPLICIT_TRANSACTIONS ON; execute-a com o commit automático ligado. Isso"));
    }
    if session.current_txn.is_some() {
        return Err(refused("Definição permanente dentro de transação ou gatilho; execute-a separadamente. Isso"));
    }
    if session.proc_depth != 0 || session.function_depth != 0 || engine.auth.has_exec_context(session.session_id) {
        return Err(refused("Definição permanente dentro de procedure, função ou EXECUTE AS"));
    }
    // Todos os nós executam este texto: outra instrução junto dele seria repetida.
    let sql = batch.and_then(|batch| definition_text(batch, stmt)).ok_or_else(|| refused("Definição permanente neste ponto do lote"))?;
    leader.define(engine, session, stmt, &sql).map(Some)
}

/// Procedures do sistema que só leem ou só mexem na sessão.
const LOCAL_PROCEDURES: &[&str] = &[
    "sp_set_session_context", "sp_executesql", "sp_prepare", "sp_execute", "sp_prepexec", "sp_unprepare", "sp_reset_connection", "sp_msdbuserpriv",
    "sp_spaceused", "sp_who", "sp_who2", "sp_databases", "sp_depends", "sp_special_columns", "sp_table_privileges", "sp_enumerrorlogs",
    "sp_readerrorlog", "xp_readerrorlog", "sp_columns", "sp_columns_100", "sp_pkeys", "sp_fkeys", "sp_statistics", "sp_statistics_100",
    "sp_stored_procedures", "sp_datatype_info", "sp_datatype_info_100", "sp_server_info", "sp_tables", "xp_instance_regread", "xp_regread",
    "xp_msver", "sp_msgetversion", "sp_getapplock", "sp_releaseapplock", "sp_updatestats", "sp_recompile",
    "sp_verify_database_ledger",
];

/// Nomes que o motor atende antes de procurar uma procedure do usuário, e que gravam fora da captura.
const SYSTEM_WRITES: &[&str] = &[
    "sp_addsrvrolemember", "sp_dropsrvrolemember", "sp_addrolemember", "sp_droprolemember", "sp_addrole", "sp_droprole", "sp_adduser",
    "sp_grantdbaccess", "sp_revokedbaccess", "sp_dropuser", "sp_defaultdb", "sp_addlogin", "sp_droplogin", "sp_password", "sp_changedbowner",
    "sp_change_users_login", "sp_configure", "sp_addextendedproperty", "sp_updateextendedproperty", "sp_dropextendedproperty",
    "sp_addumpdevice", "sp_dropdevice", "sp_delete_backuphistory", "sp_delete_database_backuphistory", "sp_fulltext_service",
    "sp_cycle_errorlog", "sp_cycle_agent_errorlog", "sp_addmessage", "sp_dropmessage", "sp_renamedb", "sp_rename", "sp_refreshview",
    "sp_add_trusted_assembly", "sp_drop_trusted_assembly", "sp_generate_database_ledger_digest",
    "sp_verify_database_ledger_from_digest_storage", "xp_dirtree", "xp_fileexist", "xp_fixeddrives", "xp_availablemedia",
];

/// `name` já sem colchetes nem banco; `short`, só o último nome, em minúsculas. `user` diz se a procedure foi criada no banco.
fn procedure_allowed(name: &str, short: &str, user: impl FnOnce(&str, &str) -> bool) -> bool {
    if !short.starts_with("sp_") && !short.starts_with("xp_") || LOCAL_PROCEDURES.contains(&short) || short.starts_with("sp_help") { return true; }
    let mut parts = name.rsplit('.');
    let object = parts.next().unwrap_or(name);
    let schema = parts.next().filter(|schema| !schema.is_empty()).unwrap_or("dbo");
    !SYSTEM_WRITES.contains(&short) && !short.starts_with("sp_query_store_") && !cassql_agent::AgentManager::handles_proc(short) && user(schema, object)
}

pub(crate) fn check_procedure(engine: &Engine, session: &SessionState, name: &str, short: &str) -> CasResult<()> {
    if leader().is_none() || procedure_allowed(name, short, |schema, object|
        engine.catalog.lock().unwrap().get_procedure_in_db(&session.current_db, schema, object).is_some()) { return Ok(()); }
    Err(refused(&format!("O procedimento {short}")))
}

/// Motivo para um módulo já gravado não servir ao V4, pelas mesmas regras que valem quando ele roda. Não executa nada.
pub fn module_issue(cat: &CatalogManager, db: &str, body: &str) -> Option<String> {
    match cassql_sql_parser::parse_sql(&crate::eval::preprocess_sql(body)) {
        Ok(batch) if !batch.is_empty() => batch_issue(cat, &mut db.to_owned(), &batch),
        _ => Some("texto ilegível".into()),
    }
}

fn batch_issue(cat: &CatalogManager, db: &mut String, batch: &[Statement]) -> Option<String> {
    batch.iter().find_map(|stmt| statement_issue(cat, db, stmt))
}

/// Há `USE` de outro banco no trecho? Erro, BREAK ou a condição podem parar antes ou depois dele.
fn switches(db: &str, batch: &[Statement]) -> bool {
    batch.iter().any(|stmt| match stmt {
        Statement::Use { database } => !database.eq_ignore_ascii_case(db),
        Statement::Block(batch) => switches(db, batch),
        Statement::TryCatch { try_body, catch_body } => switches(db, try_body) || switches(db, catch_body),
        Statement::If { then_branch, else_branch, .. } => switches(db, std::slice::from_ref(&**then_branch))
            || else_branch.as_deref().is_some_and(|stmt| switches(db, std::slice::from_ref(stmt))),
        Statement::While { body, .. } => switches(db, std::slice::from_ref(&**body)),
        _ => false,
    })
}

/// `db` acompanha o `USE`, que vale para o que vem depois dele no mesmo texto.
fn statement_issue(cat: &CatalogManager, db: &mut String, stmt: &Statement) -> Option<String> {
    // O que pode ou não rodar não decide o banco do que vem depois.
    let maybe = |batch: &[Statement]| {
        if switches(db, batch) { return Some("USE dentro de IF, WHILE ou TRY; não dá para conferir antes".into()); }
        batch_issue(cat, &mut db.clone(), batch)
    };
    match stmt {
        Statement::Use { database } => {
            if cat.database_exists(database) { db.clone_from(database); }
            None
        }
        Statement::Block(batch) => batch_issue(cat, db, batch),
        Statement::TryCatch { try_body, catch_body } => maybe(try_body).or_else(|| maybe(catch_body)),
        Statement::If { then_branch, else_branch, .. } => maybe(std::slice::from_ref(&**then_branch))
            .or_else(|| else_branch.as_deref().and_then(|stmt| maybe(std::slice::from_ref(stmt)))),
        Statement::While { body, .. } => maybe(std::slice::from_ref(&**body)),
        Statement::Query(_) if permanent_select_into(stmt) => Some("SELECT INTO de tabela permanente".into()),
        Statement::Insert { source: cassql_sql_parser::InsertSource::Exec(call), .. } => call_issue(cat, db, call),
        _ => match (route(stmt), stmt) {
            (Route::Here, Statement::Exec(call)) => call_issue(cat, db, call),
            (Route::Here, _) => None,
            (Route::Define, _) => Some("definição permanente dentro do módulo".into()),
            (Route::Refuse(what), _) => Some(format!("{what} não é suportado no SQL Raft V4")),
        },
    }
}

fn call_issue(cat: &CatalogManager, db: &str, call: &cassql_sql_parser::ExecStmt) -> Option<String> {
    use cassql_sql_parser::{ExecTarget, Expr, Literal};
    let undecided = || Some("SQL dinâmico montado ao rodar; não dá para conferir antes".into());
    let db = match &call.target {
        ExecTarget::Procedure(name) => name.database().filter(|other| cat.database_exists(other)).unwrap_or(db),
        ExecTarget::DynamicSql(_) => db,
    };
    let text = match &call.target {
        ExecTarget::DynamicSql(text) => text,
        ExecTarget::Procedure(name) => {
            let short = name.name().to_ascii_lowercase();
            if short.starts_with('@') || matches!(short.as_str(), "sp_prepare" | "sp_prepexec") { return undecided(); }
            if short != "sp_executesql" {
                return (!procedure_allowed(&name.parts.join("."), &short, |schema, object| cat.get_procedure_in_db(db, schema, object).is_some()))
                    .then(|| format!("O procedimento {short} não é suportado no SQL Raft V4"));
            }
            let named = call.args.iter().find(|arg| arg.name.as_deref().is_some_and(crate::procedural::is_statement_argument));
            &named.or(call.args.first())?.value
        }
    };
    match text {
        Expr::Literal(Literal::String(sql) | Literal::NString(sql)) => module_issue(cat, db, sql),
        _ => undecided(),
    }
}

/// Tabelas cuja gravação tem efeitos que o conjunto de linhas ainda não leva.
pub(crate) fn check_table(engine: &Engine, session: &SessionState, name: &ObjectName) -> CasResult<()> {
    if leader().is_none() || crate::session_object(name) { return Ok(()); }
    let cat = engine.catalog.lock().unwrap();
    let (db, schema, table) = crate::resolve_object_with_synonym(&cat, &session.current_db, name);
    let what = match cat.get_table_in_db(&db, &schema, &table) {
        Some(table) if table.queue.is_some() || table.internal => "Gravação em fila ou tabela interna",
        Some(table) if table.partition_map.is_some() => "Gravação em tabela distribuída",
        Some(table) if table.columns.iter().any(|column| column.clr_type.is_some()) => "Gravação em coluna de tipo CLR",
        _ => return Ok(()),
    };
    Err(refused(what))
}

thread_local! {
    static LEADER: std::cell::RefCell<Option<std::rc::Rc<dyn Leader>>> = const { std::cell::RefCell::new(None) };
}

/// Executa `run` como líder e devolve, à parte, os contadores gastos que nenhum COMMIT levou.
pub fn lead<R>(leader: std::rc::Rc<dyn Leader>, run: impl FnOnce() -> R) -> (R, Vec<CounterChange>) {
    struct Restore(Option<std::rc::Rc<dyn Leader>>);
    impl Drop for Restore {
        fn drop(&mut self) { LEADER.replace(self.0.take()); }
    }
    let _restore = Restore(LEADER.replace(Some(leader)));
    det::raft_v4_counters(run)
}

pub(crate) fn leader() -> Option<std::rc::Rc<dyn Leader>> { LEADER.with_borrow(Clone::clone) }

/// O log pode ou não ter confirmado: só ele encerra a transação.
pub(crate) fn undecided(error: &CasError) -> bool { matches!(error, CasError::Sql { number: 40511, .. }) }

/// O desfecho depende do log ou da liderança: o lote para aqui, e nem o CATCH roda.
pub(crate) fn ends_batch(error: &CasError) -> bool {
    matches!(error, CasError::RaftV4PolicyChanged | CasError::Sql { number: 976 | 40511 | 40512, .. }) && leader().is_some()
}

pub(crate) fn sleep(duration: std::time::Duration) {
    match leader() { Some(leader) => leader.idle(duration), None => std::thread::sleep(duration) }
}

/// Filas que a transação leu; o chamador as leva na mesma entrada do COMMIT.
pub fn take_received(engine: &Engine, tid: TxnId) -> Vec<String> { crate::broker::take_received(engine, tid) }

/// A transação confirmada zera as voltas seguidas de cada fila; a desfeita soma uma.
pub fn settle_received(engine: &Engine, queues: &[String], committed: bool) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    queues.iter().try_for_each(|key| crate::broker::count_receive(&mut cat, key, committed))
}

pub(crate) fn check_call() -> CasResult<()> { leader().map_or(Ok(()), |leader| leader.check_call()) }

pub(crate) fn check_leader() -> CasResult<()> {
    if let Some(leader) = leader() { leader.check()?; }
    if LEAD_INTERRUPTED.with_borrow(|check| check.as_ref().is_some_and(|check| check())) {
        return Err(CasError::Sql { number: 40512, message: "Transação Raft indisponível nesta liderança; reconecte.".into() });
    }
    Ok(())
}

pub fn begin_local(engine: &Engine, session: &SessionState) -> CasResult<TxnId> {
    crate::begin_sql_txn(engine, session, true, true)
}

/// O chamador é dono da transação aberta; o motor só desfaz a instrução que falhar.
pub fn execute_local(engine: &Engine, session: &mut SessionState, statement: &cassql_sql_parser::Statement,
    interrupted: impl Fn() -> bool + 'static,
) -> CasResult<crate::ExecResult> {
    struct Restore(Option<Box<dyn Fn() -> bool>>);
    impl Drop for Restore {
        fn drop(&mut self) { LEAD_INTERRUPTED.replace(self.0.take()); }
    }
    let _restore = Restore(LEAD_INTERRUPTED.replace(Some(Box::new(interrupted))));
    crate::procedural::authorize_raft_database(engine, session, &session.current_db)?;
    let resets = session.raft_identity_resets.clone();
    session.batch_depth += 1;
    let result = crate::procedural::execute_raft_statement(engine, session, statement, None);
    let result = engine.end_batch(session, result);
    if let Err(error) = &result { engine.abort_txn_on_error(session, error)?; }
    if session.current_txn.is_none() { complete_local_session(session, false); }
    else if result.is_err() { session.raft_identity_resets = resets; }
    result
}

pub fn is_open(engine: &Engine, tid: TxnId) -> bool {
    engine.txn.lock().unwrap().state(tid) == Some(cassql_txn::TxnState::Active)
}

pub fn rollback_local(engine: &Engine, tid: TxnId) -> CasResult<()> {
    crate::rollback_full_txn(engine, tid)
}

fn permanent_select_into(statement: &cassql_sql_parser::Statement) -> bool {
    matches!(statement, cassql_sql_parser::Statement::Query(query)
        if crate::query::leftmost_select_into(&query.body).is_some_and(|target| target.parts.len() != 1 || !target.name().starts_with('#')))
}

pub(crate) fn permanent_into_error() -> CasError {
    CasError::Sql { number: 40510, message: "SELECT INTO permanente não é suportado no Raft V4. Use CREATE TABLE e INSERT … SELECT, ou SELECT INTO #temporaria.".into() }
}

pub fn apply_counters(engine: &Engine, counters: &[CounterChange]) -> CasResult<()> {
    if counters.is_empty() { return Ok(()); }
    engine.catalog.lock().unwrap().apply_raft_counters(counters)
}

pub fn gather_identity_resets(engine: &Engine, session: &SessionState) -> CasResult<Vec<CounterChange>> {
    if session.raft_identity_resets.is_empty() { return Ok(Vec::new()); }
    // O TRUNCATE mantém a trava exclusiva da tabela até o desfecho: ninguém gera IDENTITY nela nesse intervalo.
    let cat = engine.catalog.lock().unwrap();
    session.raft_identity_resets.iter().map(|(&key, &(value, generated))| cat.next_raft_counter(key, value, generated, None)).collect()
}

pub fn complete_local_session(session: &mut SessionState, committed: bool) {
    if committed { session.temp_state.undo.clear(); } else { session.restore_temp_tables(0); }
    session.raft_identity_resets.clear();
    session.raft_reset_savepoints.clear();
    session.current_txn = None;
    session.trancount = 0;
}

/// Só o aplicador de uma entrada confirmada chama este caminho. Não reexecuta o DML.
pub fn confirm_local(engine: &Engine, session: &SessionState, tid: TxnId) -> CasResult<()> {
    let seed = det::DetSeed { now_utc_micros: 0, utc_offset_secs: 0, seed: [0; 32] };
    match det::scope(seed, || crate::commit_durable(engine, session, tid))? {
        0 => Ok(()),
        _ => Err(CasError::Storage("Desfecho Raft V4 recebeu um COMMIT interno.".into())),
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeSet {
    tables: Vec<Table>,
    rows: Vec<RowChange>,
    counters: Vec<CounterChange>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    database_id: i32,
    object_id: i32,
    database: String,
    schema: String,
    name: String,
    storage_generation: String,
    columns: Vec<Column>,
    indexes: Vec<IndexCatalogMeta>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Column {
    name: String,
    type_name: String,
    nullable: bool,
    collation: String,
}

impl Table {
    fn new(cat: &CatalogManager, meta: &TableMeta) -> CasResult<Self> {
        let database_id = cat.get_database(&meta.database).ok_or_else(|| {
            CasError::Storage("Banco da tabela ausente na captura Raft.".into())
        })?.database_id;
        let mut indexes = meta.indexes.clone();
        indexes.sort_unstable_by(|a, b| (a.index_id, &a.name).cmp(&(b.index_id, &b.name)));
        Ok(Self {
            database_id, object_id: meta.object_id, database: meta.database.clone(),
            schema: meta.schema.clone(), name: meta.name.clone(),
            storage_generation: meta.storage_key.clone(),
            columns: meta.columns.iter().map(|column| Column {
                name: column.name.clone(), type_name: column.type_name.clone(),
                nullable: column.nullable, collation: column.collation.clone(),
            }).collect(),
            indexes,
        })
    }

    fn divergence(&self, reason: &str) -> CasError {
        CasError::Storage(format!("Divergência Raft em {}.{}.{}: {reason}.", self.database, self.schema, self.name))
    }

    fn decode_image(&self, raw: &[u8]) -> CasResult<Vec<SqlValue>> {
        let mut values: Vec<SqlValue> = serde_json::from_slice(raw).map_err(|_| self.divergence("imagem de linha inválida"))?;
        // Versões antigas de ALTER TABLE deixavam colunas novas ausentes na linha.
        if values.len() < self.columns.len() { values.resize(self.columns.len(), SqlValue::Null); }
        if !self.fits(&values) {
            return Err(self.divergence("imagem de linha maior que o esquema"));
        }
        Ok(values)
    }

    /// Só a tabela de conversas do Service Broker grava além das colunas: até três opções, e a ausência também tem significado.
    fn fits(&self, values: &[SqlValue]) -> bool {
        values.get(self.columns.len()..).is_some_and(|options| options.is_empty()
            || self.schema == "sys" && self.name == cassql_catalog::BROKER_ENDPOINTS_TABLE && matches!(options,
                [SqlValue::Bool(_)] | [SqlValue::Bool(_), SqlValue::Bool(true)] | [SqlValue::Bool(_), SqlValue::Bool(_), SqlValue::Bool(true)]))
    }

    fn decode_final_image(&self, raw: &[u8], indexes: &[IndexMeta]) -> CasResult<Vec<SqlValue>> {
        let values = self.decode_image(raw).map_err(|error| {
            // Sem o escopo V3, o JSON do heap representa um FLOAT/REAL não finito como null dentro do tipo.
            if serde_json::from_slice::<Vec<serde_json::Value>>(raw).is_ok_and(|row| row.iter().any(|value| {
                ["F32", "F64"].iter().any(|tag| value.get(*tag).is_some_and(serde_json::Value::is_null))
            })) {
                crate::nonfinite_raft_row()
            } else {
                error
            }
        })?;
        crate::encode_raft_row(indexes, &values)?;
        Ok(values)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RowChange {
    table: usize,
    before: Option<Vec<SqlValue>>,
    after: Option<Vec<SqlValue>>,
}

impl ChangeSet {
    /// Desfecho sem linhas, por exemplo rollback após gastar um IDENTITY.
    pub fn counters_only(counters: impl IntoIterator<Item = CounterChange>) -> Self {
        let mut latest = BTreeMap::<_, CounterChange>::new();
        for change in counters {
            let order = latest.get(&change.key).map_or(0, |previous| previous.order);
            if change.is_newer_than(order) {
                latest.insert(change.key, change);
            }
        }
        Self { tables: Vec::new(), rows: Vec::new(), counters: latest.into_values().collect() }
    }

    pub fn counters(&self) -> &[CounterChange] { &self.counters }

    pub fn ledger_commits(&self) -> CasResult<LedgerCommits> {
        let mut placed = Vec::new();
        for (index, table) in self.tables.iter().enumerate().filter(|(_, table)| table.schema == "sys" && table.name == crate::ledger::TRANSACTIONS) {
            let header = self.rows.iter().find(|row| self.tables[row.table].database_id == table.database_id
                && self.tables[row.table].schema == "sys" && self.tables[row.table].name == crate::ledger::BLOCKS).and_then(|row| row.after.as_deref());
            for row in self.rows.iter().filter(|row| row.table == index) {
                let (None, Some(values)) = (&row.before, &row.after) else { return Err(table.divergence("transação Ledger alterada")); };
                placed.push(crate::ledger::place(table.database_id, values, header)?);
            }
        }
        Ok(LedgerCommits(placed))
    }

    /// Só para desfecho sem confirmação: um DROP pode entrar no log antes do consumo da transação desfeita.
    pub fn discard_extinct_counters(&mut self, cat: &CatalogManager) { self.counters.retain(|counter| cat.raft_counter_exists(counter.key)); }

    pub fn merge_counters(&mut self, changes: impl IntoIterator<Item = CounterChange>) {
        self.counters = Self::counters_only(std::mem::take(&mut self.counters).into_iter().chain(changes)).counters;
    }

    pub fn is_empty(&self) -> bool { self.rows.is_empty() && self.counters.is_empty() }

    pub fn has_rows(&self) -> bool { !self.rows.is_empty() }

    pub fn databases(&self) -> impl Iterator<Item = &str> { self.tables.iter().map(|table| table.database.as_str()) }

    pub fn validate_shape(&self) -> CasResult<()> {
        let mut seen = std::collections::BTreeSet::new();
        for counter in &self.counters {
            if !counter.is_newer_than(0) || !seen.insert(counter.key) {
                return Err(CasError::Storage("Ordem ou identidade de contador inválida no conjunto Raft.".into()));
            }
        }
        for row in &self.rows {
            let table = self.tables.get(row.table).ok_or_else(|| CasError::Storage("Tabela inválida no conjunto Raft.".into()))?;
            if row.before.is_none() && row.after.is_none()
                || row.before.iter().chain(&row.after).any(|values| !table.fits(values)) {
                return Err(table.divergence("layout da alteração inválido"));
            }
        }
        Ok(())
    }
}

/// Captura a transação ainda aberta, com as travas de escrita preservadas pelo chamador.
/// O limite cobre a soma das imagens brutas antes/depois, sem copiar o undo inteiro.
pub fn capture(engine: &Engine, tid: TxnId, counters: impl IntoIterator<Item = CounterChange>, mut bytes: usize) -> CasResult<ChangeSet> {
    let mut set = ChangeSet::counters_only(counters);
    let cat = engine.catalog.lock().unwrap();
    let txn = engine.txn.lock().unwrap();
    txn.with_active_undo(tid, |state, nesting, undo| {
        if state == cassql_txn::XactState::Uncommittable { return Err(cassql_txn::uncommittable_txn_error()); }
        if nesting != 1 {
            return Err(CasError::Sql { number: 40510, message: "Só o COMMIT externo confirma alterações no Raft V4.".into() });
        }
        let mut tables = HashMap::new();
        let mut indexes = Vec::new();
        let mut previous_images = HashMap::new();
        for entry in undo.iter().rev() {
            let (key, rid, before, deleted) = match entry {
                // Só alimenta o preparo do livro; as linhas dele já estão no undo.
                UndoEntry::Ledger(_) => continue,
                UndoEntry::Insert { table, page_id, slot_id } => (table, RowId::new(*page_id, *slot_id), None, false),
                UndoEntry::Update { table, page_id, slot_id, old_row } => (table, RowId::new(*page_id, *slot_id), Some(old_row.as_slice()), false),
                UndoEntry::Delete { table, page_id, slot_id, old_row } => (table, RowId::new(*page_id, *slot_id), Some(old_row.as_slice()), true),
                _ => return Err(CasError::Sql { number: 40510, message: "Efeito fora da captura de linhas Raft; execute separadamente fora da transação.".into() }),
            };
            let table = match tables.get(key) {
                Some(&index) => index,
                None => {
                    let meta = cat.find_table_by_storage_key(key).ok_or_else(|| CasError::Storage("Tabela da linha ausente na captura Raft.".into()))?;
                    let index = set.tables.len();
                    set.tables.push(Table::new(&cat, meta)?);
                    indexes.push(cat.storage_ref().list_table_indexes(key));
                    tables.insert(key, index);
                    index
                }
            };
            let charge = |raw: &[u8], budget: &mut usize| {
                *budget = budget.checked_sub(raw.len()).ok_or(CasError::RaftV4TooLarge)?;
                Ok::<(), CasError>(())
            };
            let final_image = |raw: &[u8], budget: &mut usize| {
                let values = set.tables[table].decode_final_image(raw, &indexes[table])?;
                charge(raw, budget)?;
                Ok::<_, CasError>(values)
            };
            // O antes mais recente é o depois da mudança anterior da mesma linha, mesmo depois de realocar o RowId.
            let after = if deleted {
                None
            } else if let Some(raw) = previous_images.remove(&(table, rid)) {
                Some(final_image(raw, &mut bytes)?)
            } else {
                let raw = cat.storage_ref().get_row(rid)?.ok_or_else(|| set.tables[table].divergence("linha ausente na captura"))?;
                Some(final_image(&raw, &mut bytes)?)
            };
            if let Some(raw) = before {
                previous_images.insert((table, rid), raw);
            }
            let before = before.map(|raw| {
                charge(raw, &mut bytes)?;
                set.tables[table].decode_image(raw)
            }).transpose()?;
            set.rows.push(RowChange { table, before, after });
        }
        set.rows.reverse();
        Ok(set)
    }).ok_or_else(|| CasError::Storage("Transação inativa na captura Raft.".into()))?
}

struct Target {
    key: String,
    indexes: Vec<IndexMeta>,
    unique: Option<IndexMeta>,
    // ponytail: um scan por heap sem chave; use um índice de imagem apenas se a medição justificar.
    // Só guardamos imagens citadas no conjunto, com no máximo uma posição por uso previsto.
    candidates: HashMap<Vec<u8>, (usize, Vec<RowId>)>,
}

impl Target {
    fn open(cat: &CatalogManager, table: &Table) -> CasResult<Self> {
        let meta = cat.get_table_in_db(&table.database, &table.schema, &table.name)
            .ok_or_else(|| table.divergence("tabela ausente"))?;
        if Table::new(cat, meta)? != *table || !cat.storage_ref().has_table(&meta.storage_key) {
            return Err(table.divergence("identidade, colunas ou índices do catálogo diferentes"));
        }
        let storage = cat.storage_ref();
        let actual = storage.list_table_indexes(&meta.storage_key);
        let mut unique = None;
        let mut expected = 0;
        for index in meta.indexes.iter().filter_map(|index| meta.storage_index(index)) {
            expected += 1;
            if !actual.iter().any(|stored| stored.name == index.name && stored.same_definition(&index)
                && stored.kind == index.kind && stored.filter_predicate.is_none()) {
                return Err(table.divergence("índice ativo ausente ou incompatível"));
            }
            if index.is_unique() && index.filter_predicate.is_none() && unique.as_ref().is_none_or(|previous: &IndexMeta| index.name < previous.name) {
                unique = Some(index);
            }
        }
        if actual.len() != expected {
            return Err(table.divergence("índice físico sem definição ativa no catálogo"));
        }
        Ok(Self { key: meta.storage_key.clone(), indexes: actual, unique, candidates: HashMap::new() })
    }

    fn locate(&mut self, storage: &StorageManager, table: &Table, values: &[SqlValue], image: &[u8]) -> CasResult<(RowId, Vec<u8>)> {
        if let Some(index) = &self.unique {
            let key: Vec<_> = index.column_indices.iter().map(|&pos| values[pos].clone()).collect();
            for rid in storage.index_seek(&index.name, &key)? {
                if let Some(raw) = storage.get_row(rid)? {
                    if raw == image || serde_json::to_vec(&table.decode_image(&raw)?)? == image {
                        return Ok((rid, raw));
                    }
                }
            }
            return Err(table.divergence("imagem anterior não encontrada no índice único"));
        }
        let rid = self.candidates.get_mut(image).and_then(|(_, rows)| rows.pop())
            .ok_or_else(|| table.divergence("imagem anterior não encontrada no heap"))?;
        let raw = storage.get_row(rid)?.ok_or_else(|| table.divergence("linha encontrada não está mais no heap"))?;
        Ok((rid, raw))
    }
}

/// Aplica e confirma fisicamente um conjunto sem reexecutar DML, gatilhos nem instalar os contadores.
/// O chamador serializa a aplicação, reserva o índice da entrada e para o nó em qualquer erro.
pub fn apply_rows(engine: &Engine, index: u64, set: &ChangeSet) -> CasResult<()> {
    set.validate_shape()?;
    if set.rows.is_empty() { return Ok(()); }
    let seed = det::DetSeed { now_utc_micros: 0, utc_offset_secs: 0, seed: [0; 32] };
    let mut session = SessionState::default();
    det::raft_sql_v3_scope(index, || det::scope(seed, || {
        crate::with_dml_txn(engine, &mut session, |tid, _| {
            let mut cat = engine.catalog.lock().unwrap();
            let mut targets: Vec<_> = set.tables.iter().map(|table| Target::open(&cat, table)).collect::<CasResult<_>>()?;
            for row in &set.rows {
                let target = &mut targets[row.table];
                if let Some(before) = row.before.as_ref().filter(|_| target.unique.is_none()) {
                    target.candidates.entry(serde_json::to_vec(before)?).or_default().0 += 1;
                }
            }
            for (table, target) in set.tables.iter().zip(&mut targets).filter(|(_, t)| !t.candidates.is_empty()) {
                cat.storage_ref().for_each_row(&target.key, |rid, raw| {
                    let image = if target.candidates.contains_key(raw) { None } else {
                        Some(serde_json::to_vec(&table.decode_image(raw)?)?)
                    };
                    if let Some((limit, rows)) = target.candidates.get_mut(image.as_deref().unwrap_or(raw)) {
                        if rows.len() < *limit { rows.push(rid); }
                    }
                    Ok(())
                })?;
            }
            for row in &set.rows {
                let table = &set.tables[row.table];
                let target = &mut targets[row.table];
                let before = row.before.as_deref().map(|values| {
                    let (rid, raw) = target.locate(cat.storage_ref(), table, values, &serde_json::to_vec(values)?)?;
                    Ok::<_, CasError>((rid, raw, values))
                }).transpose()?;
                if let Some(values) = &row.after {
                    let bytes = crate::encode_raft_row(&target.indexes, values)?;
                    let candidate = target.candidates.get_mut(bytes.as_slice());
                    let rid = if let Some((rid, raw, old)) = before {
                        crate::update_physical_row(engine, &mut cat, tid, &target.key, rid, (old, &raw), (values, bytes))
                    } else {
                        crate::insert_physical_row(engine, &mut cat, tid, &target.key, values, bytes)
                    }.map_err(|error| match error {
                        CasError::Sql { number: 2601 | 2627, .. } => table.divergence("conflito em índice único"),
                        error => error,
                    })?;
                    if let Some((limit, rows)) = candidate {
                        if rows.len() < *limit { rows.push(rid); }
                    }
                } else if let Some((rid, raw, old)) = before {
                    crate::delete_physical_row(engine, &mut cat, tid, &target.key, rid, (raw, old))?;
                }
            }
            Ok(())
        })
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::*;

    struct Fixture {
        engine: Option<Engine>,
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("cassql_changes_{}", uuid::Uuid::new_v4()));
            let engine = Engine::open_with_buffer_pool(path.clone(), 64).unwrap();
            Self { engine: Some(engine), path }
        }

        fn engine(&self) -> &Engine { self.engine.as_ref().unwrap() }

        fn run(&self, session: &mut SessionState, sql: &str) {
            self.engine().execute_in_session_strict(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        }

        fn raw_rows(&self, name: &str) -> Vec<(RowId, Vec<u8>)> {
            let cat = self.engine().catalog.lock().unwrap();
            let table = cat.get_table_in_db("master", "dbo", name).unwrap();
            cat.storage_ref().scan_rows_with_ids(&table.storage_key).unwrap()
        }

        fn content(&self, name: &str) -> Vec<Vec<u8>> {
            let mut rows: Vec<_> = self.raw_rows(name).into_iter().map(|(_, raw)| raw).collect();
            rows.sort_unstable();
            rows
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(self.engine.take());
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn captura_e_aplica_lob_chave_e_gatilho_com_rowids_diferentes() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut leader = SessionState::default();
        let mut follower = SessionState::default();
        for (node, session, reserve_slot) in [(&source, &mut leader, false), (&target, &mut follower, true)] {
            node.run(session, "CREATE TABLE dados(id INT PRIMARY KEY, corpo VARCHAR(MAX) NOT NULL)");
            node.run(session, "CREATE TABLE trilha(id INT)");
            node.run(session, "CREATE TRIGGER tr_dados ON dados AFTER UPDATE AS INSERT trilha SELECT id FROM inserted");
            if reserve_slot {
                node.run(session, "INSERT dados VALUES (0, 'reserva')");
                node.run(session, "DELETE FROM dados WHERE id=0");
            }
            node.run(session, "INSERT dados VALUES (1, 'a'), (2, REPLICATE('b', 6900))");
        }
        let initial = source.raw_rows("dados")[0].0;
        assert_ne!(initial, target.raw_rows("dados")[0].0);
        source.run(&mut leader, "BEGIN TRANSACTION");
        source.run(&mut leader, "UPDATE dados SET id=10, corpo=REPLICATE('c',5000) WHERE id=1");
        let current = source.raw_rows("dados").into_iter().find(|(_, raw)| {
            serde_json::from_slice::<Vec<SqlValue>>(raw).unwrap()[0] == SqlValue::I32(10)
        }).unwrap().0;
        assert_ne!(initial, current, "o primeiro UPDATE precisa realocar a linha");
        source.run(&mut leader, "SAVE TRANSACTION tentativa");
        source.run(&mut leader, "UPDATE dados SET id=99 WHERE id=10");
        source.run(&mut leader, "ROLLBACK TRANSACTION tentativa");
        source.run(&mut leader, "UPDATE dados SET id=11, corpo=REPLICATE(CONVERT(VARCHAR(MAX),'d'),20000) WHERE id=10");
        source.run(&mut leader, "INSERT dados VALUES (3, 'nova')");
        let set = capture(source.engine(), leader.current_txn.unwrap(), [], 128 * 1024).unwrap();
        source.run(&mut leader, "COMMIT");
        apply_rows(target.engine(), 20, &set).unwrap();

        assert_eq!(source.content("dados"), target.content("dados"));
        assert_eq!(source.content("trilha"), target.content("trilha"));
        assert_eq!(target.content("trilha").len(), 2);
        let cat = target.engine().catalog.lock().unwrap();
        let table = cat.get_table_in_db("master", "dbo", "dados").unwrap();
        let index = table.storage_index(&table.indexes[0]).unwrap();
        assert!(cat.storage_ref().index_seek(&index.name, &[SqlValue::I32(1)]).unwrap().is_empty());
        let hits = cat.storage_ref().index_seek(&index.name, &[SqlValue::I32(11)]).unwrap();
        assert_eq!(hits.len(), 1);
        let raw = cat.storage_ref().get_row(hits[0]).unwrap().unwrap();
        let row: Vec<SqlValue> = serde_json::from_slice(&raw).unwrap();
        assert_eq!(row, [SqlValue::I32(11), SqlValue::String("d".repeat(20000))]);
    }

    #[test]
    fn heap_sem_chave_consome_uma_duplicata_e_reusa_a_imagem_criada() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut leader = SessionState::default();
        let mut follower = SessionState::default();
        for (node, session) in [(&source, &mut leader), (&target, &mut follower)] {
            node.run(session, "CREATE TABLE fila(v INT, texto VARCHAR(20))");
            node.run(session, "INSERT fila VALUES (1, 'igual'), (1, 'igual'), (2, NULL)");
        }
        source.run(&mut leader, "BEGIN TRANSACTION");
        source.run(&mut leader, "UPDATE TOP (1) fila SET v=3 WHERE v=1");
        source.run(&mut leader, "DELETE fila WHERE v=3");
        source.run(&mut leader, "UPDATE fila SET texto='fim' WHERE texto IS NULL");
        let set = capture(source.engine(), leader.current_txn.unwrap(), [], 1024).unwrap();
        source.run(&mut leader, "COMMIT");
        apply_rows(target.engine(), 21, &set).unwrap();

        assert_eq!(source.content("fila"), target.content("fila"));
        assert_eq!(target.content("fila").len(), 2);
    }

    #[test]
    fn divergencia_na_segunda_tabela_desfaz_o_primeiro_efeito() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut leader = SessionState::default();
        let mut follower = SessionState::default();
        for (node, session) in [(&source, &mut leader), (&target, &mut follower)] {
            node.run(session, "CREATE TABLE primeira(id INT PRIMARY KEY, v INT)");
            node.run(session, "CREATE TABLE segunda(id INT PRIMARY KEY, v INT)");
            node.run(session, "INSERT primeira VALUES (1, 10)");
            node.run(session, "INSERT segunda VALUES (1, 10)");
        }
        target.run(&mut follower, "UPDATE segunda SET v=999 WHERE id=1");
        source.run(&mut leader, "BEGIN TRANSACTION");
        source.run(&mut leader, "DELETE FROM primeira WHERE id=1");
        source.run(&mut leader, "UPDATE segunda SET v=20 WHERE id=1");
        let set = capture(source.engine(), leader.current_txn.unwrap(), [], 1024).unwrap();
        source.run(&mut leader, "ROLLBACK");

        let before = target.content("primeira");
        let error = apply_rows(target.engine(), 22, &set).unwrap_err();
        assert!(matches!(error, CasError::Storage(message) if message.contains("segunda") && message.contains("imagem anterior") && !message.contains("999")));
        assert_eq!(target.content("primeira"), before);
        let cat = target.engine().catalog.lock().unwrap();
        let table = cat.get_table_in_db("master", "dbo", "primeira").unwrap();
        let index = table.storage_index(&table.indexes[0]).unwrap();
        assert_eq!(cat.storage_ref().index_seek(&index.name, &[SqlValue::I32(1)]).unwrap().len(), 1);
        assert!(target.engine().txn.lock().unwrap().active_txns().is_empty());
        drop(cat);
        let wal = target.engine().wal.lock().unwrap();
        let records = wal.read_all().unwrap();
        let applied = det::RAFT_TXN_ID_BASE + (22 << 16);
        assert!(records.iter().any(|rec| rec.txn_id == applied && matches!(rec.rtype, cassql_wal::WalRecordType::Abort)));
        assert!(!records.iter().any(|rec| rec.txn_id == applied && matches!(rec.rtype, cassql_wal::WalRecordType::Commit)));
    }

    #[test]
    fn indice_ativo_ausente_no_heap_impede_aplicar_insert() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut leader = SessionState::default();
        let mut follower = SessionState::default();
        source.run(&mut leader, "CREATE TABLE dados(id INT PRIMARY KEY)");
        target.run(&mut follower, "CREATE TABLE dados(id INT PRIMARY KEY)");
        source.run(&mut leader, "BEGIN TRANSACTION");
        source.run(&mut leader, "INSERT dados VALUES (1)");
        let set = capture(source.engine(), leader.current_txn.unwrap(), [], 1024).unwrap();
        source.run(&mut leader, "ROLLBACK");
        {
            let mut cat = target.engine().catalog.lock().unwrap();
            let table = cat.get_table_in_db("master", "dbo", "dados").unwrap();
            let index = table.storage_index(&table.indexes[0]).unwrap();
            cat.storage().drop_index(&index.name).unwrap();
        }
        assert!(matches!(apply_rows(target.engine(), 23, &set), Err(CasError::Storage(message)) if message.contains("índice ativo ausente")));
        assert!(target.raw_rows("dados").is_empty());
    }

    #[test]
    fn captura_respeita_limite_sem_consumir_undo() {
        let source = Fixture::new();
        let mut session = SessionState::default();
        source.run(&mut session, "CREATE TABLE dados(v VARCHAR(MAX))");
        source.run(&mut session, "BEGIN TRANSACTION");
        source.run(&mut session, "INSERT dados VALUES (REPLICATE(CONVERT(VARCHAR(MAX),'a'),12000))");
        let tid = session.current_txn.unwrap();
        assert!(matches!(capture(source.engine(), tid, [], 100), Err(CasError::RaftV4TooLarge)));
        assert_eq!(capture(source.engine(), tid, [], 16 * 1024).unwrap().rows.len(), 1);
        source.run(&mut session, "ROLLBACK");
        assert!(source.raw_rows("dados").is_empty());
        assert!(capture(source.engine(), tid, [], 16 * 1024).is_err());
    }

    #[test]
    fn captura_recusa_transacao_condenada_antes_da_proposta() {
        let source = Fixture::new();
        let mut session = SessionState::default();
        source.run(&mut session, "CREATE TABLE dados(v INT)");
        source.run(&mut session, "BEGIN TRANSACTION; INSERT dados VALUES(1)");
        let engine = source.engine();
        let tid = session.current_txn.unwrap();
        engine.txn.lock().unwrap().mark_uncommittable(tid).unwrap();
        assert!(matches!(capture(engine, tid, [], 4096), Err(CasError::Sql { number: 3930, .. })));
        source.run(&mut session, "ROLLBACK");
        assert!(source.content("dados").is_empty());
    }

    #[test]
    fn execucao_local_reutiliza_xact_abort_do_motor() {
        let source = Fixture::new();
        let engine = source.engine();
        let mut session = SessionState { xact_abort: true, ..Default::default() };
        source.run(&mut session, "CREATE TABLE dados(id INT PRIMARY KEY)");
        source.run(&mut session, "INSERT dados VALUES(1)");
        source.run(&mut session, "BEGIN TRANSACTION; INSERT dados VALUES(2)");
        let stmt = cassql_sql_parser::parse_sql("INSERT dados VALUES(1)").unwrap().remove(0);
        assert!(execute_local(engine, &mut session, &stmt, || false).is_err());
        assert!(session.current_txn.is_none());
        assert_eq!(source.content("dados").len(), 1);
    }

    #[test]
    fn id_local_nao_entra_na_faixa_de_transacao_do_log() {
        let source = Fixture::new();
        let engine = source.engine();
        let session = SessionState::default();
        engine.txn.lock().unwrap().advance_next_id(det::RAFT_TXN_ID_BASE - 1);
        let local = begin_local(engine, &session).unwrap();
        assert_eq!(local.0, det::RAFT_TXN_ID_BASE - 1);
        assert!(matches!(begin_local(engine, &session), Err(CasError::Storage(message)) if message.contains("Faixa local")));
        rollback_local(engine, local).unwrap();
    }

    #[test]
    fn leitura_raft_esconde_heap_indice_e_contagens_ate_commit() {
        let source = Fixture::new();
        let mut writer = SessionState::default();
        let mut reader = SessionState::default();
        source.run(&mut writer, "CREATE TABLE dados(id INT PRIMARY KEY)");
        source.run(&mut writer, "INSERT dados VALUES(1), (2)");
        let engine = source.engine();
        let seed = det::DetSeed::fresh();
        for replicated in [false, true] {
            let execute = |writer: &mut SessionState, sql: &str| {
                if replicated { det::raft_sql_v3_scope(50, || det::scope(seed, || source.run(writer, sql))); }
                else { source.run(writer, sql); }
            };
            // Épocas de teste distintas evitam reutilizar o identificador V3 de BEGIN.
            execute(&mut writer, "BEGIN TRANSACTION; DELETE dados WHERE id=1; INSERT dados VALUES(3),(4)");
            let mut check = |committed| {
                for (sql, count) in [
                    ("SELECT COUNT(*) FROM dados", if committed { 3 } else { 2 }),
                    ("SELECT COUNT(*) FROM dados WHERE id=1", if committed { 0 } else { 1 }),
                    ("SELECT COUNT(*) FROM dados WHERE id=3", if committed { 1 } else { 0 }),
                    ("SELECT rows FROM sys.partitions WHERE object_id=OBJECT_ID('dados')", if committed { 3 } else { 2 }),
                    ("SELECT row_count FROM sys.dm_db_partition_stats WHERE object_id=OBJECT_ID('dados')", if committed { 3 } else { 2 }),
                    ("SELECT MAX(rows) FROM sys.sysindexes WHERE id=OBJECT_ID('dados')", if committed { 3 } else { 2 }),
                ] {
                    let out = det::local_query_scope(|| false, || engine.execute_in_session_strict(&mut reader, sql)).unwrap();
                    assert_eq!(out.typed_rows[0][0].to_i64().unwrap(), count, "{sql}");
                }
            };
            check(false);
            execute(&mut writer, "COMMIT");
            check(true);
            source.run(&mut writer, "DELETE dados WHERE id IN(3,4); INSERT dados VALUES(1)");
        }
    }

    fn rejeicao_antes_da_proposta(definition: &str, value: SqlValue, number: i32) {
        let source = Fixture::new();
        let mut session = SessionState::default();
        source.run(&mut session, definition);
        source.run(&mut session, "BEGIN TRANSACTION");
        let engine = source.engine();
        let tid = session.current_txn.unwrap();
        let mut cat = engine.catalog.lock().unwrap();
        let key = cat.storage_key_for("master", "dbo", "dados").unwrap();
        let row = [value];
        crate::insert_physical_row(engine, &mut cat, tid, &key, &row, serde_json::to_vec(&row).unwrap()).unwrap();
        drop(cat);
        assert!(matches!(capture(engine, tid, [], 4 * 1024 * 1024), Err(CasError::Sql { number: got, .. }) if got == number));
        source.run(&mut session, "ROLLBACK");
    }

    #[test]
    fn captura_recusa_float_nao_finito_com_8115() {
        rejeicao_antes_da_proposta("CREATE TABLE dados(v FLOAT)", SqlValue::F64(f64::INFINITY), 8115);
    }

    #[test]
    fn captura_recusa_linha_maior_que_um_mib_com_1701() {
        rejeicao_antes_da_proposta("CREATE TABLE dados(v VARCHAR(MAX))", SqlValue::String("a".repeat(crate::MAX_RAFT_ROW_BYTES)), 1701);
    }

    #[test]
    fn captura_recusa_chave_acima_de_1700_bytes_com_1946() {
        rejeicao_antes_da_proposta("CREATE TABLE dados(v VARCHAR(1800) PRIMARY KEY)", SqlValue::String("a".repeat(1700)), 1946);
    }

    #[test]
    fn contador_carrega_ordem_da_alocacao_mesmo_sem_linhas() {
        let identity = CounterKey { database_id: 5, object_id: 101, kind: CounterKind::Identity };
        let sequence = CounterKey { kind: CounterKind::Sequence, ..identity };
        let change = |key, order, value, generated| CounterChange { key, order, value, generated, modified_at_ms: None };
        let first = change(identity, 1, 1, true);
        let later = change(identity, 2, 2, true);
        let before_cycle = change(sequence, 3, 99, true);
        let reset = change(sequence, 4, 0, false);

        let source = Fixture::new();
        let mut session = SessionState::default();
        source.run(&mut session, "BEGIN TRANSACTION");
        let set = capture(source.engine(), session.current_txn.unwrap(), [later, first, reset, before_cycle], 0).unwrap();
        assert!(set.rows.is_empty() && !set.is_empty());
        let materialized: ChangeSet = serde_json::from_slice(&serde_json::to_vec(&set).unwrap()).unwrap();
        assert_eq!(materialized.counters(), &[later, reset]);
        assert_eq!(ChangeSet::counters_only([first, change(sequence, 5, -1, true)]).counters().len(), 2);
        assert!(!first.is_newer_than(later.order), "commit atrasado não pode voltar o IDENTITY a 1");
        assert!(!later.is_newer_than(later.order), "repetir a mesma ordem não reaplica o contador");
        assert!(reset.is_newer_than(before_cycle.order), "RESTART e ciclo podem diminuir o valor");
        source.run(&mut session, "ROLLBACK");
    }

    #[test]
    fn identidade_confirmada_fora_de_ordem_reabre_sem_regredir() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut session = SessionState::default();
        for node in [&source, &target] { node.run(&mut session, "CREATE TABLE t(id INT IDENTITY(1,1))"); }
        let alloc = |engine: &Engine| {
            let (value, changes) = det::raft_v4_counters(|| engine.catalog.lock().unwrap().next_identity_in_db("master", "dbo", "t"));
            (value.unwrap(), changes)
        };
        let (first, old) = alloc(source.engine());
        let (second, new) = alloc(source.engine());
        assert_eq!([first, second], [1, 2]);
        apply_counters(target.engine(), &new).unwrap();
        apply_counters(target.engine(), &old).unwrap();
        let reopened = cassql_catalog::CatalogManager::open_with_buffer_pool(target.path.clone(), 16).unwrap();
        assert_eq!(reopened.raft_counter_order(new[0].key), 2);
        assert_eq!(reopened.get_table_in_db("master", "dbo", "t").unwrap().columns[0].identity_current, 2);
    }

    /// Confirma no próprio motor e guarda cada conjunto, como o log faria.
    struct Recorder {
        sets: std::cell::RefCell<Vec<ChangeSet>>,
        defined: std::cell::RefCell<Vec<String>>,
        lose_from: usize,
    }

    impl Leader for Recorder {
        fn begin(&self, _engine: &Engine, open: &mut dyn FnMut() -> CasResult<TxnId>) -> CasResult<TxnId> { open() }
        fn check(&self) -> CasResult<()> { Ok(()) }
        fn check_call(&self) -> CasResult<()> { Ok(()) }
        fn poisoned(&self, _: Vec<String>) {}
        fn idle(&self, duration: std::time::Duration) { std::thread::sleep(duration); }
        fn ledger_transaction(&self) -> CasResult<u64> { Ok(det::RAFT_TXN_ID_BASE + (90 << 16) + 0x8000 + self.sets.borrow().len() as u64) }
        fn define(&self, _: &Engine, _: &SessionState, _: &Statement, sql: &str) -> CasResult<crate::ExecResult> {
            self.defined.borrow_mut().push(sql.into());
            Ok(Default::default())
        }
        fn commit(&self, engine: &Engine, session: &SessionState, tid: TxnId) -> CasResult<()> {
            if self.sets.borrow().len() == self.lose_from {
                return Err(CasError::Sql { number: 40511, message: "indeterminado".into() });
            }
            prepare_ledger(engine, session, tid)?;
            let mut set = capture(engine, tid, det::take_raft_v4_counters(), 1 << 20)?;
            let ledger = set.ledger_commits()?;
            assert!(ledger_follows(engine, &ledger));
            confirm_ledger(engine, ledger);
            set.merge_counters(gather_identity_resets(engine, session)?);
            apply_counters(engine, set.counters())?;
            confirm_local(engine, session, tid)?;
            self.sets.borrow_mut().push(set);
            Ok(())
        }
    }

    fn led(node: &Fixture, session: &mut SessionState, lose_from: usize, sql: &str) -> (CasResult<crate::ExecResult>, Vec<ChangeSet>, Vec<CounterChange>) {
        let recorder = std::rc::Rc::new(Recorder { sets: Default::default(), defined: Default::default(), lose_from });
        let (result, spent) = lead(recorder.clone(), || node.engine().execute_in_session(session, sql));
        (result, recorder.sets.take(), spent)
    }

    #[test]
    fn lote_leva_cada_confirmacao_ao_lider_na_ordem() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut session = SessionState::default();
        for node in [&source, &target] {
            node.run(&mut session, "CREATE TABLE t(id INT IDENTITY(1,1) PRIMARY KEY, v INT UNIQUE)");
        }
        let (result, sets, spent) = led(&source, &mut session, usize::MAX, "DECLARE @i INT = 1; \
            WHILE @i <= 3 BEGIN INSERT t(v) VALUES(@i); SET @i += 1 END; \
            BEGIN TRY INSERT t(v) VALUES(1) END TRY BEGIN CATCH INSERT t(v) VALUES(100) END CATCH; \
            BEGIN TRANSACTION; BEGIN TRANSACTION; UPDATE t SET v=v+10 WHERE v<100; COMMIT; DELETE t WHERE v=11; COMMIT; \
            BEGIN TRANSACTION; INSERT t(v) VALUES(500); ROLLBACK");
        result.unwrap();
        assert_eq!(sets.len(), 5, "três voltas do WHILE, o CATCH e o COMMIT externo");
        assert_eq!(spent.len(), 1, "o IDENTITY gasto no ROLLBACK ainda precisa ir ao log");
        for (index, set) in sets.iter().enumerate() {
            let set: ChangeSet = serde_json::from_str(&serde_json::to_string(set).unwrap()).unwrap();
            apply_counters(target.engine(), set.counters()).unwrap();
            apply_rows(target.engine(), 40 + index as u64, &set).unwrap();
        }
        assert_eq!(source.content("t"), target.content("t"));
        assert_eq!(target.content("t").len(), 3);
        assert!(session.current_txn.is_none() && session.trancount == 0);
    }

    #[test]
    fn guarda_separa_definicao_e_recusa_antes_do_efeito() {
        let source = Fixture::new();
        let engine = source.engine();
        let mut session = SessionState::default();
        source.run(&mut session, "CREATE TABLE t(id INT)");
        source.run(&mut session, "CREATE PROCEDURE p AS CREATE TABLE dentro(id INT)");
        source.run(&mut session, "CREATE PROCEDURE sp_minha AS INSERT t VALUES(7)");
        let recorder = std::rc::Rc::new(Recorder { sets: Default::default(), defined: Default::default(), lose_from: usize::MAX });
        let run = |session: &mut SessionState, sql: &str| lead(recorder.clone(), || engine.execute_in_session_strict(session, sql)).0;
        run(&mut session, "INSERT t VALUES(1); IF 1=1 CREATE TABLE nova(id INT); INSERT t VALUES(2)").unwrap();
        assert_eq!(recorder.defined.take(), ["CREATE TABLE nova(id INT)"], "só o texto da definição vai ao log");
        assert_eq!(recorder.sets.take().len(), 2);
        let module = "/* nota */ CREATE PROCEDURE q AS BEGIN INSERT t VALUES(NEXT VALUE FOR s); SELECT 1 AS n END";
        run(&mut session, module).unwrap();
        run(&mut session, &format!("EXEC('{module}')")).unwrap();
        run(&mut session, "PRINT 'x'; DROP PROCEDURE IF EXISTS q; DROP VIEW IF EXISTS v").unwrap();
        assert_eq!(recorder.defined.take(), [module, module, "DROP PROCEDURE IF EXISTS q", "DROP VIEW IF EXISTS v"]);
        run(&mut session, "EXEC sp_configure 'clr enabled', 1; RECONFIGURE; DROP ASSEMBLY Sonda").unwrap();
        assert_eq!(recorder.defined.take(), ["EXEC sp_configure 'clr enabled', 1", "RECONFIGURE", "DROP ASSEMBLY Sonda"]);
        run(&mut session, "EXEC sp_minha; CREATE TABLE #x(id INT); DROP TABLE #x").unwrap();
        assert_eq!(recorder.sets.take().len(), 1);
        for sql in ["BEGIN TRANSACTION; CREATE TABLE a(id INT)", "EXEC p", "ALTER INDEX ALL ON t REBUILD", "CREATE VIEW v AS SELECT 1 AS n; SELECT 2", "CHECKPOINT", "SET IMPLICIT_TRANSACTIONS ON; CREATE TABLE a(id INT)",
            "EXEC sp_rename 't', 'u'", "EXEC sp_configure", "BACKUP DATABASE master TO DISK='x'", "SELECT 1/0 AS n INTO copia", "DBCC TRACEON(1)"] {
            let mut session = SessionState::default();
            assert!(matches!(run(&mut session, sql), Err(CasError::Sql { number: 40510, .. })), "{sql}");
            if let Some(tid) = session.current_txn { rollback_local(engine, tid).unwrap(); }
        }
        assert!(recorder.defined.take().is_empty() && recorder.sets.take().is_empty());
        let cat = engine.catalog.lock().unwrap();
        assert!(cat.table_exists_in_db("master", "dbo", "t") && !cat.table_exists_in_db("master", "dbo", "dentro"));
    }

    #[test]
    fn modulo_gravado_e_conferido_pela_guarda_da_execucao() {
        let node = Fixture::new();
        node.run(&mut SessionState::default(), "CREATE PROCEDURE sp_minha AS SELECT 1 AS n");
        node.run(&mut SessionState::default(), "CREATE DATABASE App");
        node.run(&mut SessionState { current_db: "App".into(), ..Default::default() }, "CREATE PROCEDURE sp_la AS SELECT 1 AS n");
        let cat = node.engine().catalog.lock().unwrap();
        let issue = |body: &str| module_issue(&cat, "master", body);
        for body in ["BEGIN TRY BEGIN TRANSACTION; INSERT t VALUES(1); COMMIT END TRY BEGIN CATCH ROLLBACK; THROW END CATCH",
            "SELECT 1 AS n INTO #x; CREATE INDEX i ON #x(n); DROP TABLE #x", "EXEC sp_minha; EXEC outra 1", "EXEC App.dbo.sp_la; EXEC App..sp_la",
            "EXEC(N'USE App; EXEC sp_la'); EXEC sp_minha", "EXEC sp_executesql N'BEGIN USE App; EXEC sp_la END'", "EXEC('SELECT 1 AS n')",
            "EXEC sp_executesql N'UPDATE t SET v=@v', N'@v int', @v=1", "INSERT t EXEC outra", "MERGE t USING u ON t.id=u.id WHEN MATCHED THEN DELETE;"] {
            assert_eq!(issue(body), None, "{body}");
        }
        for (body, reason) in [("IF 1=1 BEGIN WHILE 1=1 CREATE TABLE a(id INT) END", "definição permanente"), ("SELECT 1 AS n INTO a", "SELECT INTO"),
            ("EXEC(@sql)", "SQL dinâmico"), ("INSERT t EXEC sp_executesql @sql", "SQL dinâmico"), ("EXEC sp_executesql @stmt=@sql", "SQL dinâmico"),
            ("EXEC sp_executesql N'SELECT 1', @statement=@sql", "SQL dinâmico"),
            ("EXEC('EXEC(''DROP TABLE t'')')", "definição permanente"), ("EXEC sp_rename 't', 'u'", "sp_rename"), ("EXEC sp_ausente", "sp_ausente"), ("EXEC sp_la", "sp_la"), ("EXEC App.dbo.sp_minha", "sp_minha"),
            ("EXEC('USE App; EXEC sp_minha')", "sp_minha"), ("EXEC('IF 1=1 USE App; EXEC sp_la')", "USE dentro"),
            ("BEGIN TRY USE App; THROW 50000, 'x', 1; USE master END TRY BEGIN CATCH EXEC sp_minha END CATCH", "USE dentro"),
            ("BEGIN TRY SELECT 1 END TRY BEGIN CATCH CHECKPOINT END CATCH", "Este comando"), ("SELEC 1 FROM", "ilegível")] {
            assert!(issue(body).is_some_and(|text| text.contains(reason)), "{body}: {:?}", issue(body));
        }
    }

    #[test]
    fn livro_replicado_confere_nos_dois_lados() {
        let source = Fixture::new();
        let target = Fixture::new();
        let mut session = SessionState::default();
        for node in [&source, &target] {
            node.run(&mut SessionState::default(), "CREATE DATABASE Cofre");
            session = SessionState { current_db: "Cofre".into(), ..Default::default() };
            node.run(&mut session, "CREATE TABLE dbo.contas (id int NOT NULL PRIMARY KEY, saldo int) WITH (LEDGER = ON)");
        }
        let (result, sets, _) = led(&source, &mut session, usize::MAX, "INSERT dbo.contas VALUES(1,100),(2,50); \
            BEGIN TRANSACTION; UPDATE dbo.contas SET saldo=80 WHERE id=1; SAVE TRANSACTION p; DELETE dbo.contas; ROLLBACK TRANSACTION p; \
            DELETE dbo.contas WHERE id=2; COMMIT; BEGIN TRANSACTION; INSERT dbo.contas VALUES(3,1); ROLLBACK; INSERT dbo.contas VALUES(4,9)");
        result.unwrap();
        assert_eq!(sets.len(), 3);
        for (index, set) in sets.iter().enumerate() {
            let set: ChangeSet = serde_json::from_str(&serde_json::to_string(set).unwrap()).unwrap();
            let ledger = set.ledger_commits().unwrap();
            assert!(ledger_follows(target.engine(), &ledger));
            confirm_ledger(target.engine(), ledger);
            assert!(!ledger_follows(target.engine(), &set.ledger_commits().unwrap()), "a mesma posição não entra duas vezes");
            apply_rows(target.engine(), 90 + index as u64, &set).unwrap();
        }
        let mut rows = Vec::new();
        for node in [&source, &target] {
            let run = |session: &mut SessionState, sql: &str| node.engine().execute_in_session_strict(session, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let digest = run(&mut session, "EXEC sys.sp_generate_database_ledger_digest").typed_rows[0][0].to_string_repr();
            run(&mut session, &format!("EXEC sys.sp_verify_database_ledger N'{}'", digest.replace('\'', "''")));
            rows.push(run(&mut session, "SELECT id, saldo, ledger_start_transaction_id, ledger_start_sequence_number FROM dbo.contas ORDER BY id").typed_rows);
        }
        assert_eq!(rows[0], rows[1]);
        assert_eq!(rows[0].len(), 2);
    }

    #[test]
    fn truncate_em_autocommit_leva_o_reinicio_uma_vez() {
        let source = Fixture::new();
        let mut session = SessionState::default();
        source.run(&mut session, "CREATE TABLE t(id INT IDENTITY(1,1), v INT)");
        let (result, sets, _) = led(&source, &mut session, usize::MAX,
            "INSERT t(v) VALUES(1); INSERT t(v) VALUES(2); TRUNCATE TABLE t; INSERT t(v) VALUES(3); INSERT t(v) VALUES(4)");
        result.unwrap();
        assert_eq!(sets.len(), 5);
        assert!(session.raft_identity_resets.is_empty());
        let engine = source.engine();
        assert_eq!(engine.execute_in_session_strict(&mut session, "SELECT MAX(id) FROM t").unwrap().typed_rows[0][0].to_i64().unwrap(), 2);
    }

    #[test]
    fn desfecho_indeterminado_encerra_o_lote_sem_catch_nem_rollback() {
        let source = Fixture::new();
        let engine = source.engine();
        for sql in [
            "BEGIN TRY INSERT t VALUES(2) END TRY BEGIN CATCH INSERT t VALUES(3) END CATCH; INSERT t VALUES(4)",
            "BEGIN TRY BEGIN TRANSACTION; INSERT t VALUES(2); COMMIT END TRY BEGIN CATCH ROLLBACK END CATCH; INSERT t VALUES(4)",
        ] {
            let mut session = SessionState::default();
            source.run(&mut session, "DROP TABLE IF EXISTS t; CREATE TABLE t(id INT)");
            let (result, sets, _) = led(&source, &mut session, 1, &format!("INSERT t VALUES(1); {sql}"));
            assert!(matches!(result, Err(CasError::Sql { number: 40511, .. })), "{sql}");
            assert_eq!(sets.len(), 1);
            assert!(session.current_txn.is_none() && session.trancount == 0);
            let open = engine.txn.lock().unwrap().active_txns();
            assert_eq!(open.len(), 1, "a transação fica para o log decidir");
            rollback_local(engine, open[0]).unwrap();
            assert_eq!(source.content("t").len(), 1);
        }
    }

    #[test]
    fn reseed_tem_a_mesma_ordem_no_lider_e_no_seguidor() {
        let leader = Fixture::new();
        let follower = Fixture::new();
        let mut session = SessionState::default();
        for node in [&leader, &follower] { node.run(&mut session, "CREATE TABLE t(id INT IDENTITY(1,1))"); }
        let next = |engine: &Engine| det::raft_v4_counters(|| engine.catalog.lock().unwrap().next_identity_in_db("master", "dbo", "t").unwrap());
        // O consumo da transação desfeita ainda não chegou ao log quando o RESEED é aplicado.
        next(leader.engine());
        let (_, late) = next(leader.engine());
        for node in [&leader, &follower] {
            det::raft_sql_v4_command_scope(|| node.engine().catalog.lock().unwrap().reseed_identity("master", "dbo", "t", 50)).unwrap();
        }
        let key = late[0].key;
        let order = |node: &Fixture| node.engine().catalog.lock().unwrap().raft_counter_order(key);
        assert_eq!(order(&leader), order(&follower));
        for node in [&leader, &follower] { apply_counters(node.engine(), &late).unwrap(); }
        for node in [&leader, &follower] { assert_eq!(next(node.engine()).0, 51); }
    }

    #[test]
    fn truncate_recusado_nao_reinicia_o_identity() {
        let source = Fixture::new();
        let engine = source.engine();
        let mut session = SessionState::default();
        source.run(&mut session, "CREATE TABLE t(id INT IDENTITY(1,1), v INT)");
        let next = || det::raft_v4_counters(|| engine.catalog.lock().unwrap().next_identity_in_db("master", "dbo", "t").unwrap());
        for expected in 1..=3 { let (value, counters) = next(); assert_eq!(value, expected); apply_counters(engine, &counters).unwrap(); }
        source.run(&mut session, "BEGIN TRANSACTION");
        let stmt = cassql_sql_parser::parse_sql("TRUNCATE TABLE t").unwrap().remove(0);
        det::raft_v4_counters(|| execute_local(engine, &mut session, &stmt, || false)).0.unwrap();
        let resets = gather_identity_resets(engine, &session).unwrap();
        assert!(!resets[0].generated);
        rollback_local(engine, session.current_txn.unwrap()).unwrap();
        complete_local_session(&mut session, false);
        assert_eq!(next().0, 4);
        // A mesma recusa não pode impedir um TRUNCATE confirmado depois.
        session.raft_identity_resets.insert(resets[0].key, (0, false));
        apply_counters(engine, &gather_identity_resets(engine, &session).unwrap()).unwrap();
        assert_eq!(next().0, 1);
    }

    #[test]
    #[ignore = "medição isolada da captura; executar em release na fase de testes"]
    fn custo_captura_por_linha() {
        const ROWS: usize = 512;
        const SAMPLES: usize = 31;
        for (label, expression) in [("curta", "'texto'"), ("LOB 32 KiB", "REPLICATE(CONVERT(VARCHAR(MAX),'x'),32768)")] {
            let source = Fixture::new();
            let mut session = SessionState::default();
            source.run(&mut session, "CREATE TABLE dados(id INT PRIMARY KEY, v VARCHAR(MAX))");
            source.run(&mut session, "BEGIN TRANSACTION");
            for id in 0..ROWS {
                source.run(&mut session, &format!("INSERT dados VALUES ({id},{expression})"));
            }
            let tid = session.current_txn.unwrap();
            assert_eq!(capture(source.engine(), tid, [], 32 * 1024 * 1024).unwrap().rows.len(), ROWS);
            let mut samples: Vec<_> = (0..SAMPLES).map(|_| {
                let start = Instant::now();
                let set = std::hint::black_box(capture(source.engine(), tid, [], 32 * 1024 * 1024).unwrap());
                let elapsed = start.elapsed();
                assert_eq!(set.rows.len(), ROWS);
                elapsed.as_nanos() / ROWS as u128
            }).collect();
            samples.sort_unstable();
            eprintln!("{label}: {} ns/linha de mediana ({ROWS} linhas, {SAMPLES} amostras)", samples[SAMPLES / 2]);
            source.run(&mut session, "ROLLBACK");
        }
    }
}
