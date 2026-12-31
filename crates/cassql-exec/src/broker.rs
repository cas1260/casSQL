//! Execução local do Service Broker. A fila usa o armazenamento e o WAL de uma tabela.

use super::*;
use cassql_auth::{Caller, Permission};
use cassql_catalog::{
    broker_default_contract, broker_error_body as error_body, broker_system_message_types, BrokerBindingMeta, BrokerContractMessageMeta, BrokerContractMeta, BrokerDatabaseOption, BrokerRouteMeta,
    BrokerMessageTypeMeta, BrokerMeta, BrokerSender, BrokerServiceMeta, BrokerValidation, QueueActivationMeta,
    QueueMeta,
    BROKER_DEFAULT, BROKER_DIALOG_TIMER, BROKER_END_DIALOG, BROKER_ENDPOINTS_TABLE as ENDPOINTS, BROKER_ERROR,
    BROKER_TRANSMISSION_TABLE as TRANSMISSION,
};
use cassql_sql_parser::{BrokerBindingOptions, BrokerDdl, BrokerEndpointOptions, BrokerRouteOptions, BrokerStmt, ConversationEnd, MessageValidation, QueueActivation, QueueExecuteAs, QueueOptions,
    ReceiveFilter, RelatedConversation, SentBy, ServiceContractChange};
use std::time::Duration;
use uuid::Uuid;

mod transport;
pub use transport::{acknowledge_remote, acknowledge_remote_code, incoming_remote, outgoing_remote, outgoing_remote_where, RemoteSend};
#[path = "broker_raft.rs"]
pub mod raft;

fn error(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql { number, message: message.into() }
}

pub(super) fn reject_cluster() -> CasResult<()> {
    if cassql_core::det::is_active() && !cassql_core::det::is_raft_sql_v2() {
        return Err(error(40510, "O Service Broker não está disponível no cluster Raft."));
    }
    Ok(())
}

pub(super) fn ddl_queue(command: &BrokerStmt) -> Option<&ObjectName> {
    match command {
        BrokerStmt::CreateQueue { name, .. } | BrokerStmt::AlterQueue { name, .. } | BrokerStmt::DropQueue { name } => Some(name),
        _ => None,
    }
}

fn queue_name(command: &BrokerStmt) -> Option<&ObjectName> {
    ddl_queue(command).or(match command {
        BrokerStmt::Receive { queue, .. } | BrokerStmt::GetConversationGroup { queue, .. } => Some(queue),
        BrokerStmt::WaitFor { statement, .. } => queue_name(statement),
        _ => None,
    })
}

pub(super) fn check_target(engine: &Engine, session: &SessionState, command: &BrokerStmt) -> CasResult<()> {
    let db = queue_name(command).and_then(ObjectName::database).unwrap_or(&session.current_db);
    sec::check_foreign_db(engine, session, db)?;
    check_writable(engine, session, db)
}

fn service_ddl_name(command: &BrokerStmt) -> Option<&str> {
    match command {
        BrokerStmt::CreateService { name, .. } | BrokerStmt::AlterService { name, .. } | BrokerStmt::DropService { name } => Some(name),
        _ => None,
    }
}

fn check_ddl_permission(engine: &Engine, session: &SessionState, db: &str, command: &BrokerStmt,
    address: Option<&(String, String, String)>, service_queue: Option<&(String, String, String)>) -> CasResult<()> {
    if session.auth_disabled { return Ok(()); }
    let caller = sec::caller(engine, session);
    let create = match command {
        BrokerStmt::CreateQueue { .. } => Some(Permission::CreateQueue),
        BrokerStmt::CreateService { .. } => Some(Permission::CreateService),
        BrokerStmt::CreateContract { .. } => Some(Permission::CreateContract),
        BrokerStmt::CreateMessageType { .. } => Some(Permission::CreateMessageType),
        BrokerStmt::Route { change: BrokerDdl::Create { .. }, .. } => Some(Permission::CreateRoute),
        BrokerStmt::RemoteBinding { change: BrokerDdl::Create { .. }, .. } => Some(Permission::CreateRemoteServiceBinding),
        _ => None,
    };
    if let Some(permission) = create { engine.auth.authorize_database(&caller, db, permission)?; }
    let authorization = match command {
        BrokerStmt::CreateService { authorization, .. } | BrokerStmt::CreateContract { authorization, .. }
        | BrokerStmt::CreateMessageType { authorization, .. } => authorization.as_deref(),
        BrokerStmt::Route { change: BrokerDdl::Create { authorization, .. }, .. }
        | BrokerStmt::RemoteBinding { change: BrokerDdl::Create { authorization, .. }, .. } => authorization.as_deref(),
        _ => None,
    };
    if let Some(owner) = authorization {
        if !current_user(engine, session, db)?.eq_ignore_ascii_case(owner)
            && !engine.auth.can_impersonate(&caller, db, owner) {
            return Err(error(15151, format!("Não é possível atribuir o objeto ao principal '{owner}'.")));
        }
    }
    if let Some((_, schema, queue)) = service_queue {
        let owns_schema = engine.catalog.lock().unwrap().get_schema(db, schema).map(|s| s.principal_id).is_some_and(|owner| {
            engine.auth.current_db_user(&caller, db).into_iter().chain(engine.auth.db_roles_of(&caller, db))
                .any(|principal| engine.auth.db_principal_id(db, &principal) == Some(owner))
        });
        if !owns_schema {
            engine.auth.authorize_object(&caller, db, schema, queue, Permission::References, &[])?;
        }
    }
    if let Some((_, schema, queue)) = address {
        if create.is_none() { return engine.auth.authorize_object(&caller, db, schema, queue, Permission::Alter, &[]); }
        let user = current_user(engine, session, db)?;
        let default = engine.auth.sys_database_principals(db).into_iter().find(|row| row.name.eq_ignore_ascii_case(&user))
            .and_then(|row| row.default_schema_name);
        if !schema.eq_ignore_ascii_case(default.as_deref().unwrap_or("dbo")) {
            engine.auth.authorize_schema_alter(&caller, db, schema)?;
        }
    }
    if create.is_some() || address.is_some() || database_owner(engine, session, db) { return Ok(()); }
    let cat = engine.catalog.lock().unwrap();
    let broker = cat.get_database(db).and_then(|db| db.broker.as_deref());
    let owner = broker.and_then(|broker| match command {
        BrokerStmt::AlterService { name, .. } | BrokerStmt::DropService { name } => broker.services.iter().find(|item| item.name == *name).map(|item| item.principal_id),
        BrokerStmt::DropContract { name } => broker.contracts.iter().find(|item| item.name.eq_ignore_ascii_case(name)).map(|item| item.principal_id),
        BrokerStmt::AlterMessageType { name, .. } | BrokerStmt::DropMessageType { name } => broker.message_types.iter().find(|item| item.name.eq_ignore_ascii_case(name)).map(|item| item.principal_id),
        BrokerStmt::Route { name, .. } => broker.routes().find(|item| item.name.eq_ignore_ascii_case(name)).map(|item| item.principal_id),
        BrokerStmt::RemoteBinding { name, .. } => broker.remote_bindings.iter().find(|item| item.name.eq_ignore_ascii_case(name)).map(|item| item.principal_id),
        _ => None,
    });
    drop(cat);
    if owner == Some(principal(engine, session, db, None)?) { return Ok(()); }
    if let Some(name) = service_ddl_name(command).filter(|_| owner.is_some()) {
        return engine.auth.authorize_securable(&caller, db, PermClass::Service, name, Permission::Alter);
    }
    let global = match command {
        BrokerStmt::Route { .. } => Some(Permission::AlterAnyRoute),
        BrokerStmt::RemoteBinding { .. } => Some(Permission::AlterAnyRemoteServiceBinding),
        _ => None,
    };
    if let Some(permission) = global { return engine.auth.authorize_database(&caller, db, permission); }
    if engine.auth.is_db_role_member(&caller, db, "db_ddladmin", None) == Some(true) { return Ok(()); }
    Err(error(15247, "O usuário não tem permissão para alterar objetos do Service Broker."))
}

fn current_user(engine: &Engine, session: &SessionState, db: &str) -> CasResult<String> {
    if session.auth_disabled {
        return Ok("dbo".into());
    }
    engine.auth.current_db_user(&sec::caller(engine, session), db)
        .ok_or_else(|| error(15151, "O usuário atual não existe no banco da fila."))
}

fn queue_enabled_for_delivery(queue: &TableMeta) -> bool {
    queue.queue.as_ref().is_some_and(|opts| opts.enabled)
}

fn principal(engine: &Engine, session: &SessionState, db: &str, name: Option<&str>) -> CasResult<i32> {
    let user = match name { Some(user) => user.to_owned(), None => current_user(engine, session, db)? };
    engine.auth.db_principal_id(db, &user).ok_or_else(|| error(15151, format!("Principal '{user}' não encontrado.")))
}

fn queue_address(engine: &Engine, session: &SessionState, name: &ObjectName) -> CasResult<(String, String, String)> {
    if name.parts.len() > 3 || name.name().starts_with(['#', '@']) || name.name().is_empty() {
        return Err(error(102, format!("Nome de fila inválido: '{}'.", name.full_name())));
    }
    let (db, mut schema, object) = ddl_target(&session.current_db, name).expect("fila permanente");
    if name.schema().is_none() {
        let user = current_user(engine, session, &db)?;
        if let Some(default) = engine.auth.sys_database_principals(&db).into_iter()
            .find(|row| row.name.eq_ignore_ascii_case(&user)).and_then(|row| row.default_schema_name) {
            schema = default;
        }
    }
    Ok((db, schema, object))
}

fn validation(kind: MessageValidation) -> BrokerValidation {
    match kind {
        MessageValidation::NotValidated => BrokerValidation::None,
        MessageValidation::Empty => BrokerValidation::Empty,
        MessageValidation::WellFormedXml => BrokerValidation::WellFormedXml,
    }
}

fn message_type(broker: &BrokerMeta, name: &str) -> Option<BrokerMessageTypeMeta> {
    broker_system_message_types().chain(broker.message_types.iter().cloned())
        .find(|item| item.name.eq_ignore_ascii_case(name))
}

fn contract(broker: &BrokerMeta, name: &str) -> Option<BrokerContractMeta> {
    std::iter::once(broker_default_contract()).chain(broker.contracts.iter().cloned())
        .find(|item| item.name.eq_ignore_ascii_case(name))
}

fn require_contract(broker: &BrokerMeta, name: &str) -> CasResult<BrokerContractMeta> {
    contract(broker, name).ok_or_else(|| error(8425, format!("Contrato '{name}' não encontrado.")))
}

fn service_index(broker: &BrokerMeta, name: &str) -> CasResult<usize> {
    broker.services.iter().position(|item| item.name == name)
        .ok_or_else(|| error(15151, format!("Serviço '{name}' não encontrado.")))
}

fn queue_table<'a>(cat: &'a CatalogManager, db: &str, schema: &str, name: &str) -> CasResult<&'a TableMeta> {
    cat.get_table_in_db(db, schema, name).filter(|t| t.queue.is_some())
        .ok_or_else(|| error(208, format!("Fila '{schema}.{name}' não encontrada.")))
}

fn configured_queue(
    engine: &Engine, session: &SessionState, cat: &CatalogManager, db: &str, mut queue: QueueMeta, opts: &QueueOptions,
) -> CasResult<QueueMeta> {
    queue.enabled = opts.status.unwrap_or(queue.enabled);
    queue.retention = opts.retention.unwrap_or(queue.retention);
    queue.poison_message_handling = opts.poison_message_handling.unwrap_or(queue.poison_message_handling);
    match &opts.activation {
        Some(QueueActivation::Drop) => queue.activation = None,
        Some(QueueActivation::Set { status, procedure, max_queue_readers, execute_as }) => {
            let previous = queue.activation.as_ref();
            let incomplete = || error(102, "A ativação requer PROCEDURE_NAME, MAX_QUEUE_READERS e EXECUTE AS.");
            let (procedure_database, procedure_schema, procedure_name) = if let Some(proc) = procedure {
                let target = proc.database().unwrap_or(db);
                let schema = proc.schema().unwrap_or("dbo");
                let meta = cat.get_procedure_in_db(target, schema, proc.name())
                    .ok_or_else(|| error(2812, format!("Procedure de ativação '{}' não encontrada.", proc.full_name())))?;
                ((!meta.database.eq_ignore_ascii_case(db)).then(|| meta.database.clone()), meta.schema.clone(), meta.name.clone())
            } else {
                let previous = previous.ok_or_else(incomplete)?;
                (previous.procedure_database.clone(), previous.procedure_schema.clone(), previous.procedure_name.clone())
            };
            let user = match execute_as {
                Some(QueueExecuteAs::SelfPrincipal) => current_user(engine, session, db)?,
                Some(QueueExecuteAs::Owner) => "dbo".into(),
                Some(QueueExecuteAs::User(user)) => user.clone(),
                None => previous.ok_or_else(incomplete)?.execute_as.clone(),
            };
            let id = activation_principal(engine, session, db, &user, matches!(execute_as, Some(QueueExecuteAs::SelfPrincipal)))?;
            if execute_as.is_none() && previous.is_some_and(|old| old.principal_id != id) {
                return Err(error(15151, format!("O usuário de ativação '{user}' foi substituído; informe EXECUTE AS.")));
            }
            queue.activation = Some(QueueActivationMeta {
                enabled: status.unwrap_or_else(|| previous.is_none_or(|old| old.enabled)),
                procedure_database, procedure_schema, procedure_name,
                max_queue_readers: max_queue_readers.or(previous.map(|old| old.max_queue_readers)).ok_or_else(incomplete)?,
                execute_as: user,
                principal_id: id,
                execute_as_owner: match execute_as {
                    Some(QueueExecuteAs::Owner) => Some(true),
                    Some(_) => None,
                    None => previous.and_then(|old| old.execute_as_owner),
                },
            });
        }
        None => {
            if let Some(activation) = queue.activation.as_ref().filter(|_| opts.status == Some(true)) {
                let user = &activation.execute_as;
                if activation_principal(engine, session, db, user, false)? != activation.principal_id {
                    return Err(error(15151, format!("O usuário de ativação '{user}' foi substituído; informe EXECUTE AS.")));
                }
            }
        }
    }
    Ok(queue)
}

fn activation_principal(engine: &Engine, session: &SessionState, db: &str, user: &str, is_self: bool) -> CasResult<i32> {
    let caller = sec::caller(engine, session);
    let denied = || error(15151, format!("Não é possível personificar o usuário de ativação '{user}'."));
    if !is_self && !session.auth_disabled && !engine.auth.can_impersonate(&caller, db, user) {
        return Err(denied());
    }
    let id = engine.auth.db_principal_id(db, user).ok_or_else(denied)?;
    let is_user = engine.auth.sys_database_principals(db).iter().any(|row| row.principal_id == id && row.principal_type != "R");
    if !is_user && id != 1 {
        return Err(denied());
    }
    Ok(id)
}

fn columns(definitions: &[(&str, &str, bool)]) -> Vec<ColumnMeta> {
    definitions.iter().map(|(name, ty, nullable)| ColumnMeta {
        name: (*name).into(), type_name: (*ty).into(), nullable: *nullable, ..ColumnMeta::default()
    }).collect()
}

fn queue_columns() -> Vec<ColumnMeta> {
    let mut columns = columns(&[
        ("status", "tinyint", false), ("priority", "tinyint", false), ("queuing_order", "bigint", false),
        ("conversation_group_id", "uniqueidentifier", false), ("conversation_handle", "uniqueidentifier", false),
        ("message_sequence_number", "bigint", false), ("service_name", "nvarchar(128)", false), ("service_id", "int", false),
        ("service_contract_name", "nvarchar(128)", false), ("service_contract_id", "int", false),
        ("message_type_name", "nvarchar(128)", false), ("message_type_id", "int", false), ("validation", "nchar(2)", false),
        ("message_body", "varbinary(max)", true), ("message_enqueue_time", "datetime", false),
    ]);
    columns[2].is_identity = true;
    columns
}

fn internal_tables() -> [(&'static str, Vec<ColumnMeta>); 2] {
    [(ENDPOINTS, columns(&[
        ("handle", "uniqueidentifier", false), ("peer", "uniqueidentifier", false), ("group_id", "uniqueidentifier", false),
        ("is_initiator", "bit", false), ("service_id", "int", false), ("remote_service", "nvarchar(128)", false),
        ("remote_broker", "uniqueidentifier", true), ("contract_id", "int", false), ("lifetime", "datetime", false),
        ("send_sequence", "bigint", false), ("state", "char(2)", false), ("dialog_timer", "datetime", true),
        ("conversation_id", "uniqueidentifier", false), ("principal_id", "int", false), ("local_only", "bit", false),
    ])), (TRANSMISSION, columns(&[
        ("conversation_handle", "uniqueidentifier", false), ("to_service_name", "nvarchar(256)", false),
        ("to_broker_instance", "nvarchar(128)", true), ("from_service_name", "nvarchar(256)", false),
        ("service_contract_name", "nvarchar(256)", false), ("enqueue_time", "datetime", false),
        ("message_sequence_number", "bigint", false), ("message_type_name", "nvarchar(256)", false),
        ("is_conversation_error", "bit", false), ("is_end_of_dialog", "bit", false),
        ("message_body", "varbinary(max)", true), ("transmission_status", "nvarchar(4000)", false), ("priority", "tinyint", false),
    ]))]
}

fn record_snapshot(engine: &Engine, tid: TxnId, snap: Vec<u8>, dropped: Option<&TableMeta>, cat: &CatalogManager) -> CasResult<()> {
    let (key, rows) = if let Some(table) = dropped {
        let rows = cat.storage_ref().scan_rows_with_ids(&table.storage_key)?.into_iter()
            .map(|(rid, bytes)| (rid.page_id, rid.slot_id, bytes)).collect::<Vec<_>>();
        (table.storage_key.clone(), rows)
    } else {
        (String::new(), Vec::new())
    };
    {
        let mut wal = engine.wal.lock().unwrap();
        wal.append(tid.0, WalRecordType::DropTable { table: encode_wal_ddl_payload(key.clone(), snap.clone(), rows.clone()) })?;
        wal.flush()?;
    }
    let rows = if dropped.is_some() { vec![(key, rows)] } else { Vec::new() };
    engine.txn.lock().unwrap().record_undo(tid, UndoEntry::Ddl { snaps: vec![snap], rows })
}

fn log_new_storage(engine: &Engine, tid: TxnId, key: &str) -> CasResult<()> {
    lock_new_table(engine, tid, key)?;
    let mut wal = engine.wal.lock().unwrap();
    wal.append(tid.0, WalRecordType::CreateTable { table: encode_wal_ddl_payload(key.into(), Vec::new(), Vec::new()) })?;
    wal.flush()
}

fn broker_ddl_name(db: &str) -> (String, String, String) {
    (db.into(), String::new(), String::new())
}

pub(super) fn database_resource(db: &str) -> LockResource {
    LockResource::Object(format!("{db}..").to_lowercase())
}

fn initial_broker() -> BrokerMeta {
    BrokerMeta { enabled: false, ..BrokerMeta::new_local() }
}

fn persist_broker(engine: &Engine, tid: TxnId, cat: &mut CatalogManager, db: &str, broker: BrokerMeta) -> CasResult<()> {
    record_snapshot(engine, tid, cat.ddl_capture_database_features(db, cassql_catalog::DatabaseFeatureScope::Broker)?, None, cat)?;
    cat.update_database_features(db, |database| { database.broker = Some(Box::new(broker)); Ok(()) })?;
    note_maintenance_write(engine, tid);
    Ok(())
}

type QueueAddress = (String, String, String);

fn ddl_targets(engine: &Engine, session: &SessionState, command: &BrokerStmt) -> CasResult<(String, Option<QueueAddress>, Option<QueueAddress>)> {
    let address = ddl_queue(command).map(|name| queue_address(engine, session, name)).transpose()?;
    let db = address.as_ref().map(|(db, _, _)| db.clone()).unwrap_or_else(|| session.current_db.clone());
    let service_queue = match command {
        BrokerStmt::CreateService { queue, .. } | BrokerStmt::AlterService { queue: Some(queue), .. } => {
            let address = queue_address(engine, session, queue)?;
            if !address.0.eq_ignore_ascii_case(&db) {
                return Err(error(40517, "O serviço e a fila devem pertencer ao mesmo banco."));
            }
            Some(address)
        }
        _ => None,
    };
    Ok((db, address, service_queue))
}

pub(super) fn authorize_ddl(engine: &Engine, session: &SessionState, command: &BrokerStmt) -> CasResult<()> {
    let (db, address, service_queue) = ddl_targets(engine, session, command)?;
    check_ddl_permission(engine, session, &db, command, address.as_ref(), service_queue.as_ref())
}

fn execute_ddl(engine: &Engine, session: &mut SessionState, command: &BrokerStmt) -> CasResult<()> {
    let (db, address, service_queue) = ddl_targets(engine, session, command)?;
    check_ddl_permission(engine, session, &db, command, address.as_ref(), service_queue.as_ref())?;
    with_dml_txn(engine, session, |tid, session| {
        let mut names = vec![broker_ddl_name(&db)];
        names.extend(address.iter().chain(&service_queue).cloned());
        if let Some(name) = service_ddl_name(command) { names.push((db.clone(), "service::".into(), name.into())); }
        let locks_rows = matches!(command, BrokerStmt::AlterQueue { .. } | BrokerStmt::DropQueue { .. });
        let _locks = lock_objects(engine, session, &names, |cat| {
            address.iter().filter(|_| locks_rows).filter_map(|(db, schema, name)| cat.storage_key_for(db, schema, name)).collect()
        })?;
        check_ddl_permission(engine, session, &db, command, address.as_ref(), service_queue.as_ref())?;
        check_writable(engine, session, &db)?;
        if matches!(command, BrokerStmt::CreateQueue { .. }) {
            forget_permissions(engine, Some(tid), address.as_slice())?;
        }
        if let BrokerStmt::DropService { name } = command {
            drop_permissions(engine, Some(tid), &db, PermClass::Service, name)?;
        }
        if let Some((_, schema, name)) = address.as_ref().filter(|_| matches!(command, BrokerStmt::DropQueue { .. })) {
            drop_permissions(engine, Some(tid), &db, PermClass::Object, &format!("{schema}.{name}"))?;
        }
        if matches!(command, BrokerStmt::AlterService { .. } | BrokerStmt::DropService { .. }) {
            apply_service_queue_change(engine, session, tid, &db, command, service_queue.as_ref())?;
        }
        let mut cat = engine.catalog.lock().unwrap();
        let existing = cat.get_database(&db).ok_or_else(|| error(911, format!("Banco '{db}' não encontrado.")))?.broker.clone();
        let mut broker = existing.as_deref().cloned().unwrap_or_default();
        if let Some((_, schema, name)) = &address {
            match command {
                BrokerStmt::CreateQueue { options, .. } => {
                    if matches!(schema.to_ascii_lowercase().as_str(), "sys" | "information_schema") || cat.object_name_taken(&db, schema, name) {
                        return Err(error(2714, format!("Nome de fila indisponível: '{schema}.{name}'.")));
                    }
                    let queue = configured_queue(engine, session, &cat, &db, QueueMeta {
                        enabled: true, retention: false, poison_message_handling: true, activation: None, raft_rollbacks: None,
                    }, options)?;
                    record_snapshot(engine, tid, cat.ddl_capture(&db, schema, name), None, &cat)?;
                    cat.create_queue(&db, schema, name, queue_columns(), queue, |key| log_new_storage(engine, tid, key))?;
                    if existing.is_none() { persist_broker(engine, tid, &mut cat, &db, initial_broker())?; }
                }
                BrokerStmt::AlterQueue { options, .. } => {
                    let mut table = queue_table(&cat, &db, schema, name)?.clone();
                    let previous = *table.queue.take().expect("fila validada");
                    table.queue = Some(Box::new(configured_queue(engine, session, &cat, &db, previous, options)?));
                    table.modified_at_ms = cassql_core::det::now_utc().timestamp_millis();
                    record_snapshot(engine, tid, cat.ddl_capture(&db, schema, name), None, &cat)?;
                    cat.replace_table(table)?;
                    note_maintenance_write(engine, tid);
                }
                BrokerStmt::DropQueue { .. } => {
                    let table = queue_table(&cat, &db, schema, name)?;
                    if broker.services.iter().any(|item| item.queue_id == table.object_id) {
                        return Err(error(3729, format!("A fila '{schema}.{name}' é usada por um serviço.")));
                    }
                    record_snapshot(engine, tid, cat.ddl_capture(&db, schema, name), Some(table), &cat)?;
                    cat.drop_table_in_db(&db, schema, name)?;
                }
                _ => unreachable!(),
            }
            return Ok(());
        }
        if existing.is_none() { broker = initial_broker(); }
        let queue_id = service_queue.as_ref().map(|(db, schema, name)| queue_table(&cat, db, schema, name).map(|t| t.object_id)).transpose()?;
        change_objects(engine, session, &db, &mut broker, command, queue_id)?;
        if matches!(command, BrokerStmt::CreateService { .. }) {
            for (name, columns) in internal_tables() {
                if cat.get_internal_table(&db, name).is_none() {
                    record_snapshot(engine, tid, cat.ddl_capture(&db, "sys", name), None, &cat)?;
                    cat.create_internal_table(&db, name, columns, |key| log_new_storage(engine, tid, key))?;
                }
            }
        }
        persist_broker(engine, tid, &mut cat, &db, broker)
    })
}

pub fn network_endpoint(engine: &Engine) -> Option<cassql_catalog::BrokerEndpointMeta> {
    let cat = engine.catalog.lock().unwrap();
    if engine.txn.lock().unwrap().lock_manager().has_exclusive_lock(&network_endpoint_resource()) { return None; }
    cat.get_database("master")?.broker.as_ref()?.endpoint.clone()
}

fn network_endpoint_resource() -> LockResource { LockResource::Object("master.broker.endpoint".into()) }

fn endpoint_ddl(engine: &Engine, session: &mut SessionState, name: &str, change: &BrokerDdl<BrokerEndpointOptions>) -> CasResult<()> {
    use cassql_catalog::{BrokerEndpointMeta, BrokerEndpointState as StoredState};
    use cassql_sql_parser::BrokerEndpointState as SyntaxState;
    let caller = sec::caller(engine, session);
    let perm = if matches!(change, BrokerDdl::Create { .. }) { Permission::CreateEndpoint } else { Permission::AlterAnyEndpoint };
    if !session.current_db.eq_ignore_ascii_case("master") {
        return Err(error(50000, "Execute o DDL de endpoint no banco master."));
    }
    if !session.auth_disabled && !engine.auth.has_server_permission(&caller, perm) {
        return Err(error(15247, "Sem permissão de servidor para alterar o endpoint."));
    }
    broker_name(name, 128)?;
    with_dml_txn(engine, session, |tid, session| {
        lock_wait(engine, session, tid, network_endpoint_resource(), LockMode::Exclusive)?;
        let _locks = lock_objects(engine, session, &[broker_ddl_name("master")], |_| Vec::new())?;
        check_writable(engine, session, "master")?;
        let mut cat = engine.catalog.lock().unwrap();
        let mut broker = cat.get_database("master").and_then(|db| db.broker.as_deref()).cloned().unwrap_or_else(initial_broker);
        let missing = || error(15151, "Endpoint do Service Broker não encontrado.");
        let existing = broker.endpoint.as_mut().filter(|endpoint| endpoint.name.eq_ignore_ascii_case(name));
        let (endpoint, options) = match change {
            BrokerDdl::Drop => {
                existing.ok_or_else(missing)?;
                broker.endpoint = None;
                return persist_broker(engine, tid, &mut cat, "master", broker);
            }
            BrokerDdl::Alter(options) => (existing.ok_or_else(missing)?, options),
            BrokerDdl::Create { authorization, options } => {
                if broker.endpoint.is_some() || name.eq_ignore_ascii_case("TSQL Default TCP") {
                    return Err(error(2714, "Já existe um endpoint do Service Broker ou o nome está em uso."));
                }
                let login = authorization.as_deref().unwrap_or(&session.login_name);
                if authorization.is_some() && !engine.auth.is_sysadmin_caller(&caller) && !session.auth_disabled {
                    return Err(error(15247, "AUTHORIZATION do endpoint requer sysadmin."));
                }
                let owner = engine.auth.sys_server_principals().into_iter().find(|row| row.name.eq_ignore_ascii_case(login))
                    .map(|row| row.principal_id).or_else(|| session.auth_disabled.then_some(1)).ok_or_else(missing)?;
                let id = broker.allocate_id()?;
                (broker.endpoint.insert(BrokerEndpointMeta { id, name: name.into(), principal_id: owner, state: StoredState::Stopped,
                    listen: "127.0.0.1:4022".parse().expect("endereço padrão"), certificate: String::new() }), options)
            }
        };
        if let Some(state) = options.state {
            endpoint.state = match state { SyntaxState::Started => StoredState::Started, SyntaxState::Stopped => StoredState::Stopped, SyntaxState::Disabled => StoredState::Disabled };
        }
        if let Some(port) = options.port { endpoint.listen.set_port(port); }
        if let Some(ip) = &options.ip { endpoint.listen.set_ip(ip.parse().map_err(|_| error(102, "LISTENER_IP inválido."))?); }
        if let Some(certificate) = &options.certificate { broker_name(certificate, 128)?; endpoint.certificate.clone_from(certificate); }
        persist_broker(engine, tid, &mut cat, "master", broker)
    })
}

fn change_objects(
    engine: &Engine, session: &SessionState, db: &str, broker: &mut BrokerMeta, command: &BrokerStmt, queue_id: Option<i32>,
) -> CasResult<()> {
    let duplicate = |name: &str| error(2714, format!("Já existe um objeto do Service Broker chamado '{name}'."));
    let missing = |name: &str| error(15151, format!("Objeto do Service Broker '{name}' não encontrado ou protegido."));
    let in_use = |name: &str| error(3729, format!("O objeto do Service Broker '{name}' está em uso."));
    let caller = sec::caller(engine, session);
    match command {
        BrokerStmt::Route { name, change } => change_route(engine, session, db, broker, name, change)?,
        BrokerStmt::RemoteBinding { name, change } => change_binding(engine, session, db, broker, name, change)?,
        BrokerStmt::CreateMessageType { name, authorization, validation: kind } => {
            if message_type(broker, name).is_some() { return Err(duplicate(name)); }
            let id = broker.allocate_id()?;
            broker.message_types.push(BrokerMessageTypeMeta {
                id, name: name.clone(), principal_id: principal(engine, session, db, authorization.as_deref())?, validation: validation(*kind),
            });
        }
        BrokerStmt::AlterMessageType { name, validation: kind } => {
            broker.message_types.iter_mut().find(|item| item.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| missing(name))?.validation = validation(*kind);
        }
        BrokerStmt::DropMessageType { name } => {
            let index = broker.message_types.iter().position(|item| item.name.eq_ignore_ascii_case(name)).ok_or_else(|| missing(name))?;
            let id = broker.message_types[index].id;
            if broker.contracts.iter().any(|item| item.messages.iter().any(|message| message.message_type_id == id)) { return Err(in_use(name)); }
            broker.message_types.remove(index);
        }
        BrokerStmt::CreateContract { name, authorization, messages } => {
            if contract(broker, name).is_some() { return Err(duplicate(name)); }
            let mut used = BTreeSet::new();
            let messages = messages.iter().map(|(name, sender)| {
                let message = message_type(broker, name).ok_or_else(|| error(8428, format!("Tipo de mensagem '{name}' não encontrado.")))?;
                if !session.auth_disabled {
                    sec::check_broker_reference(engine, &caller, db, PermClass::MessageType, &message.name, message.principal_id)?;
                }
                let message_type_id = message.id;
                if !used.insert(message_type_id) { return Err(duplicate(name)); }
                let sender = match sender { SentBy::Initiator => BrokerSender::Initiator, SentBy::Target => BrokerSender::Target, SentBy::Any => BrokerSender::Any };
                Ok(BrokerContractMessageMeta { message_type_id, sender })
            }).collect::<CasResult<Vec<_>>>()?;
            if !messages.iter().any(|item| item.sender != BrokerSender::Target) {
                return Err(error(8356, "O contrato deve permitir que o iniciador envie pelo menos um tipo de mensagem."));
            }
            let id = broker.allocate_id()?;
            broker.contracts.push(BrokerContractMeta { id, name: name.clone(), principal_id: principal(engine, session, db, authorization.as_deref())?, messages });
        }
        BrokerStmt::DropContract { name } => {
            let index = broker.contracts.iter().position(|item| item.name.eq_ignore_ascii_case(name)).ok_or_else(|| missing(name))?;
            let id = broker.contracts[index].id;
            if broker.services.iter().any(|item| item.contract_ids.contains(&id)) { return Err(in_use(name)); }
            broker.contracts.remove(index);
        }
        BrokerStmt::CreateService { name, authorization, contracts, .. } => {
            if broker.services.iter().any(|item| item.name == *name) { return Err(duplicate(name)); }
            let mut seen = BTreeSet::new();
            let contract_ids = contracts.iter().map(|name| {
                let contract = require_contract(broker, name)?;
                if !session.auth_disabled {
                    sec::check_broker_reference(engine, &caller, db, PermClass::Contract, &contract.name, contract.principal_id)?;
                }
                let id = contract.id;
                if !seen.insert(id) { return Err(duplicate(name)); }
                Ok(id)
            }).collect::<CasResult<Vec<_>>>()?;
            let id = broker.allocate_id()?;
            broker.services.push(BrokerServiceMeta {
                id, name: name.clone(), principal_id: principal(engine, session, db, authorization.as_deref())?,
                queue_id: queue_id.expect("fila do serviço validada"), contract_ids,
            });
        }
        BrokerStmt::AlterService { name, changes, .. } => {
            let index = service_index(broker, name)?;
            if let Some(queue_id) = queue_id { broker.services[index].queue_id = queue_id; }
            for change in changes {
                let (name, add) = match change { ServiceContractChange::Add(name) => (name, true), ServiceContractChange::Drop(name) => (name, false) };
                let id = require_contract(broker, name)?.id;
                let ids = &mut broker.services[index].contract_ids;
                match (add, ids.iter().position(|item| *item == id)) {
                    (true, None) => ids.push(id),
                    (false, Some(index)) => { ids.remove(index); }
                    (true, Some(_)) => return Err(duplicate(name)),
                    (false, None) => return Err(missing(name)),
                }
            }
        }
        BrokerStmt::DropService { name } => { broker.services.remove(service_index(broker, name)?); }
        _ => unreachable!(),
    }
    Ok(())
}

fn broker_name(value: &str, limit: usize) -> CasResult<()> {
    if value.is_empty() || value.contains('\0') || value.encode_utf16().count() > limit {
        return Err(error(102, "Nome do Service Broker inválido."));
    }
    Ok(())
}

fn tcp_address(value: &str) -> bool {
    let Some((prefix, address)) = value.split_once("://") else { return false };
    let Some((host, port)) = address.rsplit_once(':') else { return false };
    let host_ok = host.strip_prefix('[').and_then(|host| host.strip_suffix(']'))
        .map_or_else(|| !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)),
            |host| host.parse::<std::net::Ipv6Addr>().is_ok());
    prefix.eq_ignore_ascii_case("TCP") && port.parse::<u16>().is_ok_and(|port| port != 0) && host_ok
}

fn change_route(engine: &Engine, session: &SessionState, db: &str, broker: &mut BrokerMeta, name: &str,
    change: &BrokerDdl<BrokerRouteOptions>) -> CasResult<()> {
    broker_name(name, 128)?;
    let mut routes: Vec<_> = broker.routes().collect();
    let at = routes.iter().position(|route| route.name.eq_ignore_ascii_case(name));
    let missing = || error(15151, "Rota do Service Broker não encontrada.");
    let (route, options) = match change {
        BrokerDdl::Drop => { routes.remove(at.ok_or_else(missing)?); broker.routes = Some(routes); return Ok(()); }
        BrokerDdl::Alter(options) => (&mut routes[at.ok_or_else(missing)?], options),
        BrokerDdl::Create { authorization, options } => {
            if at.is_some() { return Err(error(2714, "Já existe uma rota com esse nome.")); }
            routes.push(BrokerRouteMeta { name: name.into(), id: broker.allocate_id()?, principal_id: principal(engine, session, db, authorization.as_deref())?, ..Default::default() });
            (routes.last_mut().expect("rota criada"), options)
        }
    };
    if let Some(service) = &options.service_name { broker_name(service, 256)?; route.service_name = Some(service.clone()); }
    if let Some(guid) = &options.broker_instance {
        route.broker_instance = Some(Uuid::parse_str(guid).map_err(|_| error(8169, "BROKER_INSTANCE inválido."))?);
    }
    if let Some(seconds) = options.lifetime {
        if !(0..=i64::from(i32::MAX)).contains(&seconds) { return Err(error(102, "LIFETIME da rota fora do intervalo.")); }
        route.expires = Some(utc_ticks() + seconds * 10_000_000);
    }
    if let Some(address) = &options.address {
        broker_name(address, 256)?;
        if address.eq_ignore_ascii_case("LOCAL") || address.eq_ignore_ascii_case("TRANSPORT") { route.address = address.to_ascii_uppercase(); }
        else if tcp_address(address) { route.address.clone_from(address); }
        else { return Err(error(102, "ADDRESS deve ser LOCAL, TRANSPORT ou TCP://host:porta.")); }
    }
    if let Some(mirror) = &options.mirror_address {
        broker_name(mirror, 256)?;
        if !tcp_address(mirror) { return Err(error(102, "MIRROR_ADDRESS deve ser TCP://host:porta.")); }
        route.mirror_address = Some(mirror.clone());
    }
    if route.mirror_address.is_some() && (!tcp_address(&route.address) || route.service_name.is_none() || route.broker_instance.is_none()) {
        return Err(error(102, "MIRROR_ADDRESS exige ADDRESS TCP, SERVICE_NAME e BROKER_INSTANCE."));
    }
    broker.routes = Some(routes);
    Ok(())
}

fn change_binding(engine: &Engine, session: &SessionState, db: &str, broker: &mut BrokerMeta, name: &str,
    change: &BrokerDdl<BrokerBindingOptions>) -> CasResult<()> {
    broker_name(name, 128)?;
    let at = broker.remote_bindings.iter().position(|binding| binding.name.eq_ignore_ascii_case(name));
    let missing = || error(15151, "Vínculo remoto não encontrado.");
    match change {
        BrokerDdl::Drop => { broker.remote_bindings.remove(at.ok_or_else(missing)?); }
        BrokerDdl::Alter(options) => {
            let binding = &mut broker.remote_bindings[at.ok_or_else(missing)?];
            if let Some(user) = options.user.as_deref() { binding.remote_principal_id = binding_user(engine, session, db, user)?; }
            if let Some(anonymous) = options.anonymous { binding.anonymous = anonymous; }
        }
        BrokerDdl::Create { authorization, options } => {
            let service = options.service_name.as_ref().expect("serviço do vínculo");
            broker_name(service, 256)?;
            if at.is_some() || broker.remote_bindings.iter().any(|binding| binding.service_name == *service) {
                return Err(error(2714, "Já existe um vínculo com esse nome ou serviço."));
            }
            let id = broker.allocate_id()?;
            broker.remote_bindings.push(BrokerBindingMeta { name: name.into(), id, principal_id: principal(engine, session, db, authorization.as_deref())?,
                service_name: service.clone(), remote_principal_id: binding_user(engine, session, db, options.user.as_deref().expect("usuário do vínculo"))?,
                anonymous: options.anonymous.unwrap_or(false) });
        }
    }
    Ok(())
}

fn binding_user(engine: &Engine, session: &SessionState, db: &str, user: &str) -> CasResult<i32> {
    let id = principal(engine, session, db, Some(user))?;
    if !engine.auth.sys_database_principals(db).iter().any(|item| item.principal_id == id && item.principal_type != "R") {
        return Err(error(15151, "USER do vínculo deve ser um usuário do banco."));
    }
    if !database_owner(engine, session, db) && !current_user(engine, session, db)?.eq_ignore_ascii_case(user)
        && !engine.auth.can_impersonate(&sec::caller(engine, session), db, user) {
        return Err(error(15151, "Sem permissão sobre USER do vínculo remoto."));
    }
    Ok(id)
}

type Guid = [u8; 16];
const PRIORITY: i8 = 5;
const READY: i8 = 1;
const ERROR_SEQUENCE: i64 = -1;
const TIMER_SEQUENCE: i64 = -2;
const QUEUE_GROUP: usize = 3;
const QUEUE_HANDLE: usize = 4;

#[derive(Clone)]
struct Endpoint {
    handle: Guid,
    peer: Guid,
    group: Guid,
    initiator: bool,
    service: i32,
    remote_service: String,
    remote_broker: Option<Guid>,
    contract: i32,
    lifetime: SqlValue,
    sequence: i64,
    state: String,
    timer: SqlValue,
    id: Guid,
    principal: i32,
    local_only: bool,
    encryption_required: bool,
    remote_transport: bool,
    destination_bound: bool,
}

impl Endpoint {
    fn decode(row: &[SqlValue]) -> CasResult<Self> {
        match row {
            [SqlValue::Guid(handle), SqlValue::Guid(peer), SqlValue::Guid(group), SqlValue::Bool(initiator), SqlValue::I32(service),
                SqlValue::String(remote_service), remote_broker @ (SqlValue::Guid(_) | SqlValue::Null), SqlValue::I32(contract),
                lifetime @ SqlValue::DateTime(_), SqlValue::I64(sequence), SqlValue::String(state), timer @ (SqlValue::DateTime(_) | SqlValue::Null),
                SqlValue::Guid(id), SqlValue::I32(principal), SqlValue::Bool(local_only), options @ ..] if matches!(options,
                    [] | [SqlValue::Bool(_)] | [SqlValue::Bool(_), SqlValue::Bool(true)] | [SqlValue::Bool(_), SqlValue::Bool(_), SqlValue::Bool(true)]) => Ok(Self {
                    handle: *handle, peer: *peer, group: *group, initiator: *initiator, service: *service, remote_service: remote_service.clone(),
                    remote_broker: as_guid(remote_broker), contract: *contract, lifetime: lifetime.clone(), sequence: *sequence,
                    state: state.clone(), timer: timer.clone(), id: *id, principal: *principal, local_only: *local_only,
                    encryption_required: options.first() != Some(&SqlValue::Bool(false)), remote_transport: options.get(1) == Some(&SqlValue::Bool(true)),
                    destination_bound: options.get(2) == Some(&SqlValue::Bool(true)),
                }),
            _ => Err(error(8461, "Linha de conversa inválida no armazenamento do Service Broker.")),
        }
    }

    fn values(&self) -> Vec<SqlValue> {
        let mut values = vec![SqlValue::Guid(self.handle), SqlValue::Guid(self.peer), SqlValue::Guid(self.group), SqlValue::Bool(self.initiator), SqlValue::I32(self.service),
            SqlValue::String(self.remote_service.clone()), guid_value(self.remote_broker), SqlValue::I32(self.contract), self.lifetime.clone(),
            SqlValue::I64(self.sequence), SqlValue::String(self.state.clone()), self.timer.clone(), SqlValue::Guid(self.id),
            SqlValue::I32(self.principal), SqlValue::Bool(self.local_only)];
        if !self.encryption_required || self.remote_transport || self.destination_bound { values.push(SqlValue::Bool(self.encryption_required)); }
        if self.remote_transport || self.destination_bound { values.push(SqlValue::Bool(self.remote_transport)); }
        if self.destination_bound { values.push(SqlValue::Bool(true)); }
        values
    }

    fn active(&self) -> bool { matches!(self.state.as_str(), "CO" | "SO") }
}

fn as_guid(value: &SqlValue) -> Option<Guid> {
    if let SqlValue::Guid(guid) = value { Some(*guid) } else { None }
}

fn guid_value(guid: Option<Guid>) -> SqlValue {
    guid.map_or(SqlValue::Null, SqlValue::Guid)
}

fn new_guid() -> Guid { *cassql_core::det::uuid_v4().as_bytes() }

fn eval(engine: &Engine, session: &mut SessionState, expression: &Expr) -> CasResult<SqlValue> {
    sec::check_expr_subqueries(engine, session, expression)?;
    eval_expr(engine, session, expression, &RowContext::empty(), &CteMap::new(), None)
}

fn eval_guid(engine: &Engine, session: &mut SessionState, expression: &Expr, null_error: i32) -> CasResult<Guid> {
    let value = eval(engine, session, expression)?;
    if value.is_null() { return Err(error(null_error, "Informe um identificador de conversa ou grupo.")); }
    as_guid(&cassql_types::cast(&value, &SqlType::UniqueIdentifier)?)
        .ok_or_else(|| error(8169, "Identificador de conversa inválido."))
}

fn variable_type(session: &SessionState, variable: &str) -> CasResult<SqlType> {
    let key = variable.to_ascii_lowercase();
    let value = session.variables.get(&key).ok_or_else(|| error(137, format!("Declare a variável escalar '{variable}'.")))?;
    Ok(procedural::exact_var_type(&session.variables, variable).unwrap_or_else(|| value.sql_type()))
}

fn check_guid_variable(session: &SessionState, variable: &str) -> CasResult<()> {
    if variable_type(session, variable)? != SqlType::UniqueIdentifier {
        return Err(error(8402, format!("A variável '{variable}' deve ser uniqueidentifier.")));
    }
    Ok(())
}

fn database_owner(engine: &Engine, session: &SessionState, db: &str) -> bool {
    let caller = sec::caller(engine, session);
    session.auth_disabled || engine.auth.is_sysadmin_caller(&caller) || engine.auth.is_dbo(&caller, db)
        || engine.auth.is_db_role_member(&caller, db, "db_owner", None) == Some(true)
}

fn check_broker_owner(engine: &Engine, session: &SessionState, db: &str, owner: i32) -> CasResult<()> {
    if database_owner(engine, session, db) || principal(engine, session, db, None)? == owner { return Ok(()); }
    Err(error(15247, "O usuário não é proprietário do objeto do Service Broker."))
}

fn check_receive_permission(engine: &Engine, session: &SessionState, queue: &TableMeta) -> CasResult<()> {
    if session.auth_disabled { return Ok(()); }
    engine.auth.authorize_object(&sec::caller(engine, session), &queue.database, &queue.schema, &queue.name, Permission::Receive, &[])
}

fn check_send_permission(engine: &Engine, db: &str, from: &BrokerServiceMeta, target: &BrokerServiceMeta) -> CasResult<()> {
    let owner = if from.principal_id == 1 { "dbo".into() } else {
        engine.auth.sys_database_principals(db).into_iter().find(|row| row.principal_id == from.principal_id && row.principal_type != "R")
            .ok_or_else(|| error(15151, format!("Proprietário do serviço '{}' não encontrado.", from.name)))?.name
    };
    if from.principal_id == target.principal_id { return Ok(()); }
    let caller = Caller { login: String::new(), as_user: Some(owner), as_db: Some(db.into()), as_principal_id: Some(from.principal_id) };
    engine.auth.authorize_securable(&caller, db, PermClass::Service, &target.name, Permission::Send)
}

fn check_timer_permission(engine: &Engine, session: &SessionState, db: &str, service: &BrokerServiceMeta) -> CasResult<()> {
    if database_owner(engine, session, db) || principal(engine, session, db, None)? == service.principal_id { return Ok(()); }
    engine.auth.authorize_securable(&sec::caller(engine, session), db, PermClass::Service, &service.name, Permission::Send)
}

fn check_conversation_owner(engine: &Engine, session: &SessionState, db: &str, endpoint: &Endpoint, cleanup: bool) -> CasResult<()> {
    if !cleanup { return check_broker_owner(engine, session, db, endpoint.principal); }
    if database_owner(engine, session, db) { return Ok(()); }
    Err(error(15247, "O usuário não tem permissão para limpar a conversa."))
}

struct BrokerDatabase {
    meta: BrokerMeta,
    endpoints: String,
    transmission: String,
}

fn broker_database(engine: &Engine, session: &SessionState, tid: TxnId, db: &str) -> CasResult<BrokerDatabase> {
    lock_wait(engine, session, tid, database_resource(db), LockMode::Shared)?;
    check_writable(engine, session, db)?;
    broker_database_metadata(engine, db)
}

fn broker_database_metadata(engine: &Engine, db: &str) -> CasResult<BrokerDatabase> {
    let cat = engine.catalog.lock().unwrap();
    let inactive = || error(8442, format!("Não há serviços do Service Broker no banco '{db}'."));
    Ok(BrokerDatabase {
        meta: cat.get_database(db).and_then(|db| db.broker.as_deref()).cloned().ok_or_else(inactive)?,
        endpoints: cat.get_internal_table(db, ENDPOINTS).ok_or_else(inactive)?.storage_key.clone(),
        transmission: cat.get_internal_table(db, TRANSMISSION).ok_or_else(inactive)?.storage_key.clone(),
    })
}

fn group_resource(db: &str, group: Guid) -> LockResource {
    LockResource::ConversationGroup(db.to_lowercase(), group)
}

fn route_resource(db: &str, handle: Guid) -> LockResource {
    LockResource::ConversationRoute(db.to_lowercase(), handle)
}

fn confirmed(engine: &Engine, session: &SessionState, key: &str) -> CasResult<Vec<Vec<SqlValue>>> {
    scan_with_isolation(engine, session, key, IsolationLevel::ReadCommitted)?.into_iter()
        .map(|row| Ok(serde_json::from_slice(&row)?)).collect()
}

fn endpoints(engine: &Engine, session: &SessionState, key: &str) -> CasResult<Vec<Endpoint>> {
    confirmed(engine, session, key)?.iter().map(|row| Endpoint::decode(row)).collect()
}

type StoredRow = (RowId, Vec<u8>, Vec<SqlValue>);

#[derive(Default)]
struct PendingRows {
    before: BTreeMap<RowId, Option<Vec<u8>>>,
    deletes: BTreeSet<RowId>,
    rewritten: bool,
}

impl PendingRows {
    fn record(&mut self, entry: &UndoEntry) {
        let (rid, before) = match entry {
            UndoEntry::Insert { page_id, slot_id, .. } => (RowId::new(*page_id, *slot_id), None),
            UndoEntry::Delete { page_id, slot_id, old_row, .. } => {
                let rid = RowId::new(*page_id, *slot_id);
                self.deletes.insert(rid);
                (rid, Some(old_row.clone()))
            }
            UndoEntry::Update { page_id, slot_id, old_row, .. } =>
                (RowId::new(*page_id, *slot_id), Some(old_row.clone())),
            UndoEntry::DropTable { .. } => { self.rewritten = true; return; }
            _ => return,
        };
        self.before.insert(rid, before);
    }

    fn images<'a>(&'a self, physical: impl Fn(RowId) -> bool + 'a) -> impl Iterator<Item = &'a [u8]> {
        self.before.iter().filter_map(move |(&rid, old)| {
            if self.deletes.contains(&rid) || physical(rid) { old.as_deref() } else { None }
        })
    }
}

#[derive(Default)]
struct EndpointIndex {
    keys: BTreeMap<RowId, (Guid, Guid, bool)>,
    handles: BTreeSet<(Guid, RowId)>,
    groups: BTreeSet<(Guid, RowId)>,
    network: BTreeSet<Guid>,
}

impl cassql_storage::HeapIndex for EndpointIndex {
    fn insert(&mut self, rid: RowId, values: &[SqlValue]) -> bool {
        let Ok(side) = Endpoint::decode(values) else { return false };
        self.keys.insert(rid, (side.handle, side.group, selectable_endpoint(&side)));
        self.handles.insert((side.handle, rid));
        self.groups.insert((side.group, rid));
        if side.remote_transport { self.network.insert(side.handle); }
        true
    }

    fn remove(&mut self, rid: RowId) {
        if let Some((handle, group, _)) = self.keys.remove(&rid) {
            self.handles.remove(&(handle, rid));
            self.groups.remove(&(group, rid));
            self.network.remove(&handle);
        }
    }
}

#[derive(Clone, Copy)]
enum EndpointKey { Handle(Guid), Group(Guid) }

impl EndpointKey {
    fn rows(self, index: &EndpointIndex) -> impl DoubleEndedIterator<Item = RowId> + '_ {
        let (id, keys) = match self {
            Self::Handle(id) => (id, &index.handles),
            Self::Group(id) => (id, &index.groups),
        };
        keys.range((id, RowId::new(0, 0))..=(id, RowId::new(u64::MAX, u16::MAX))).map(|&(_, rid)| rid)
    }

    fn matches(self, side: &Endpoint) -> bool {
        match self { Self::Handle(id) => side.handle == id, Self::Group(id) => side.group == id }
    }

    fn confirmed(self, engine: &Engine, session: &SessionState, key: &str) -> CasResult<Vec<Endpoint>> {
        {
            let mut cat = engine.catalog.lock().unwrap();
            let mut pending = PendingRows::default();
            engine.txn.lock().unwrap().visit_other_table_undo(session.current_txn, &[key], |_, entry| pending.record(entry));
            if let Ok(Some(sides)) = self.read_confirmed(cat.storage(), key, &pending) { return Ok(sides); }
        }
        Ok(endpoints(engine, session, key)?.into_iter().filter(|side| self.matches(side)).collect())
    }

    fn read_confirmed(self, storage: &mut cassql_storage::StorageManager, key: &str, pending: &PendingRows) -> CasResult<Option<Vec<Endpoint>>> {
        if pending.rewritten { return Ok(None); }
        if storage.heap_index::<EndpointIndex>(key).is_none() { return Ok(None); }
        self.read_confirmed_index(storage, key, pending).map(Some)
    }

    fn read_confirmed_index(self, storage: &cassql_storage::StorageManager, key: &str, pending: &PendingRows) -> CasResult<Vec<Endpoint>> {
        let index = storage.cached_heap_index::<EndpointIndex>(key).expect("índice aberto");
        let mut sides = Vec::new();
        for rid in self.rows(index) {
            if pending.before.contains_key(&rid) { continue; }
            let raw = storage.get_row(rid)?.ok_or_else(|| error(8461, "Linha de conversa não encontrada no heap."))?;
            let side = Endpoint::decode(&serde_json::from_slice::<Vec<SqlValue>>(&raw)?)?;
            if !self.matches(&side) { return Err(error(8461, "Linha de conversa diverge do índice.")); }
            sides.push(side);
        }
        for raw in pending.images(|rid| index.keys.contains_key(&rid)) {
            let side = Endpoint::decode(&serde_json::from_slice::<Vec<SqlValue>>(raw)?)?;
            if self.matches(&side) { sides.push(side); }
        }
        Ok(sides)
    }
}

fn endpoint_by_handle(engine: &Engine, session: &SessionState, key: &str, handle: Guid) -> CasResult<Option<Endpoint>> {
    Ok(EndpointKey::Handle(handle).confirmed(engine, session, key)?.into_iter().next())
}

fn physical_endpoint(engine: &Engine, key: &str, handle: Guid) -> CasResult<Option<StoredRow>> {
    {
        let mut cat = engine.catalog.lock().unwrap();
        if let Some(index) = cat.storage().heap_index::<EndpointIndex>(key) {
            let Some(rid) = EndpointKey::Handle(handle).rows(index).next_back() else { return Ok(None) };
            if let Ok(Some(raw)) = cat.storage_ref().get_row(rid) {
                if let Ok(values) = serde_json::from_slice::<Vec<SqlValue>>(&raw) {
                    if values.first() == Some(&SqlValue::Guid(handle)) { return Ok(Some((rid, raw, values))); }
                }
            }
        }
    }
    Ok(physical_rows(engine, key, |row| row.first() == Some(&SqlValue::Guid(handle)))?.pop())
}

fn physical_rows(engine: &Engine, key: &str, matches: impl Fn(&[SqlValue]) -> bool) -> CasResult<Vec<StoredRow>> {
    let cat = engine.catalog.lock().unwrap();
    let rows = cat.storage_ref().scan_rows_with_ids(key)?;
    let mut found = Vec::new();
    for (id, bytes) in rows {
        let values: Vec<SqlValue> = serde_json::from_slice(&bytes)?;
        if matches(&values) { found.push((id, bytes, values)); }
    }
    Ok(found)
}

fn conversation_missing(handle: Guid) -> CasError {
    error(8426, format!("Conversa '{}' não encontrada.", Uuid::from_bytes(handle)))
}

fn lock_endpoint(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, state: &BrokerDatabase, handle: Guid) -> CasResult<(Endpoint, StoredRow)> {
    loop {
        let endpoint = endpoint_by_handle(engine, session, &state.endpoints, handle)?
            .ok_or_else(|| conversation_missing(handle))?;
        let lock = group_resource(db, endpoint.group);
        lock_wait(engine, session, tid, lock.clone(), LockMode::Exclusive)?;
        let row = physical_endpoint(engine, &state.endpoints, handle)?.ok_or_else(|| conversation_missing(handle))?;
        let current = Endpoint::decode(&row.2)?;
        if current.group == endpoint.group { return Ok((current, row)); }
        engine.txn.lock().unwrap().lock_manager().release(tid, &lock);
    }
}

fn lock_ending_route(engine: &Engine, tid: TxnId, db: &str, side: &Endpoint) -> CasResult<()> {
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    // Não espere com o grupo preso: um emissor pode ter enviado e ainda precisar deste grupo.
    lm.acquire(tid, route_resource(db, side.handle), LockMode::Exclusive, 0).map(|_| ())
}

fn store_endpoint(engine: &Engine, tid: TxnId, key: &str, row: StoredRow, side: &Endpoint) -> CasResult<()> {
    let (rid, before, old) = row;
    update_indexed_row(engine, tid, key, rid, &before, &old, &mut side.values())
}

fn service_by_id(state: &BrokerDatabase, id: i32) -> CasResult<&BrokerServiceMeta> {
    state.meta.services.iter().find(|item| item.id == id).ok_or_else(|| error(8423, "O serviço desta conversa foi removido."))
}

fn contract_by_id(state: &BrokerDatabase, id: i32) -> CasResult<BrokerContractMeta> {
    std::iter::once(broker_default_contract()).chain(state.meta.contracts.iter().cloned()).find(|item| item.id == id)
        .ok_or_else(|| error(8425, "O contrato desta conversa foi removido."))
}

fn service_queue(engine: &Engine, db: &str, service: &BrokerServiceMeta) -> CasResult<TableMeta> {
    let cat = engine.catalog.lock().unwrap();
    let queue = cat.all_tables_in_db(db).find(|table| table.object_id == service.queue_id && table.queue.is_some()).cloned();
    queue.ok_or_else(|| error(8440, format!("Fila do serviço '{}' não encontrada.", service.name)))
}

fn lock_queue(engine: &Engine, session: &SessionState, tid: TxnId, queue: &TableMeta) -> CasResult<()> {
    lock_wait(engine, session, tid, LockResource::Table(queue.storage_key.clone()), LockMode::IntentExclusive)
}

fn apply_service_queue_change(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, command: &BrokerStmt,
    destination: Option<&(String, String, String)>) -> CasResult<()> {
    let (name, changes, dropping) = match command {
        BrokerStmt::AlterService { name, changes, .. } => (name, changes.as_slice(), false),
        BrokerStmt::DropService { name } => (name, &[][..], true),
        _ => unreachable!(),
    };
    let state = broker_database_metadata(engine, db)?;
    let service = &state.meta.services[service_index(&state.meta, name)?];
    let source = service_queue(engine, db, service)?;
    let destination = if let Some((db, schema, name)) = destination {
        let cat = engine.catalog.lock().unwrap();
        Some(queue_table(&cat, db, schema, name)?.clone()).filter(|table| table.object_id != source.object_id)
    } else { None };
    let dropped: BTreeSet<_> = changes.iter().filter_map(|change| match change {
        ServiceContractChange::Drop(name) => contract(&state.meta, name).map(|item| item.id),
        _ => None,
    }).collect();
    if destination.is_none() && !dropping && dropped.is_empty() { return Ok(()); }

    let mut sides = endpoints(engine, session, &state.endpoints)?;
    // No V4 a ordem física muda de nó para nó, e os valores novos saem na ordem da visita. As entradas antigas mantêm a ordem que a
    // 0.2.6 usa.
    if cassql_core::det::is_raft_sql_v4_command() { sides.sort_unstable_by_key(|side| side.handle); }
    if let Some(destination) = destination {
        lock_queue(engine, session, tid, &source)?;
        lock_queue(engine, session, tid, &destination)?;
        // Se duas conversas de serviços distintos compartilhavam um grupo, o grupo não pode atravessar as filas.
        let mut new_groups = BTreeMap::new();
        for side in sides.iter().filter(|side| side.service == service.id) {
            if sides.iter().any(|other| other.group == side.group && other.service != service.id) {
                new_groups.entry(side.group).or_insert_with(new_guid);
            }
        }
        for (rid, bytes, old) in physical_rows(engine, &state.endpoints, |row| row.get(4) == Some(&SqlValue::I32(service.id)))? {
            let mut side = Endpoint::decode(&old)?;
            if let Some(&group) = new_groups.get(&side.group) {
                side.group = group;
                update_indexed_row(engine, tid, &state.endpoints, rid, &bytes, &old, &mut side.values())?;
            }
        }
        let mut messages = physical_rows(engine, &source.storage_key, |row| row.get(7) == Some(&SqlValue::I32(service.id)))?;
        messages.sort_unstable_by_key(|(_, _, row)| row[2].to_i64().unwrap_or_default());
        for (rid, before, old) in messages {
            ensure_not_interrupted(engine, session)?;
            let mut moved = old.clone();
            let order = engine.catalog.lock().unwrap().next_identity_in_db(db, &destination.schema, &destination.name)?;
            moved[2] = SqlValue::I64(order);
            if let Some(group) = as_guid(&old[QUEUE_GROUP]).and_then(|group| new_groups.get(&group)) {
                moved[QUEUE_GROUP] = SqlValue::Guid(*group);
            }
            delete_indexed_row(engine, tid, &source.storage_key, rid, before, &old)?;
            insert_indexed_row(engine, tid, &destination.storage_key, &mut moved)?;
        }
    }
    if dropping {
        lock_queue(engine, session, tid, &source)?;
        for (rid, before, old) in physical_rows(engine, &source.storage_key, |row| row.get(7) == Some(&SqlValue::I32(service.id)))? {
            delete_indexed_row(engine, tid, &source.storage_key, rid, before, &old)?;
        }
    }
    for side in sides.iter().filter(|side| side.service == service.id && (dropping || (dropped.contains(&side.contract) && !side.initiator))) {
        ensure_not_interrupted(engine, session)?;
        delete_messages(engine, session, tid, &state.transmission, side.handle, 0, 6)?;
        if side.active() {
            if let Some(peer) = sides.iter().find(|peer| peer.handle == side.peer && peer.active() && (!dropping || peer.service != service.id)) {
                if let Ok(target) = service_by_id(&state, peer.service) {
                    let queue = service_queue(engine, db, target)?;
                    lock_queue(engine, session, tid, &queue)?;
                    let kind = system_message(BROKER_ERROR);
                    let contract = contract_by_id(&state, side.contract)?;
                    let reason = if dropping { "O serviço remoto foi removido." } else { "O serviço remoto deixou de aceitar o contrato." };
                    let message = Message { kind: &kind, contract: &contract, body: error_body(-8469, reason), sequence: ERROR_SEQUENCE };
                    lock_wait(engine, session, tid, group_resource(db, peer.group), LockMode::Exclusive)?;
                    if let Some(row) = physical_endpoint(engine, &state.endpoints, peer.handle)? {
                        let mut side = Endpoint::decode(&row.2)?;
                        enqueue(engine, tid, &queue, &side, target, &message)?;
                        receive_terminal(&mut side, BROKER_ERROR);
                        store_endpoint(engine, tid, &state.endpoints, row, &side)?;
                    }
                }
            }
        }
        if let Some((rid, before, old)) = physical_endpoint(engine, &state.endpoints, side.handle)? {
            let mut current = Endpoint::decode(&old)?;
            current.state = "EO".into();
            update_indexed_row(engine, tid, &state.endpoints, rid, &before, &old, &mut current.values())?;
        }
    }
    Ok(())
}

fn begin_dialog(engine: &Engine, session: &mut SessionState, command: &BrokerStmt) -> CasResult<()> {
    let BrokerStmt::BeginDialog { handle, from_service, to_service, broker_instance, contract, related, lifetime, encryption } = command else { unreachable!() };
    check_guid_variable(session, handle)?;
    let target = eval(engine, session, to_service)?;
    let target = match target {
        SqlValue::Null => return Err(error(8421, "Informe o nome do serviço de destino.")),
        SqlValue::String(name) if !name.is_empty() && name.encode_utf16().count() <= 256 => name,
        _ => return Err(error(8412, "Nome do serviço de destino inválido.")),
    };
    let instance = broker_instance.as_ref().map(|value| eval(engine, session, value)).transpose()?;
    let current_database = instance.as_ref().is_some_and(|value| value.to_string_repr().eq_ignore_ascii_case("CURRENT DATABASE"));
    let cluster = cassql_core::det::is_raft_sql_v2() || crate::change_set::leader().is_some();
    if cluster && instance.is_some() && !current_database {
        return Err(error(40510, "O Service Broker Raft só entrega dentro do próprio banco."));
    }
    let local_only = current_database || cluster;
    let remote_broker = match instance {
        None => None,
        Some(_) if local_only => None,
        Some(value) => Some(*Uuid::parse_str(&value.to_string_repr()).map_err(|_| error(8413, "GUID do Broker de destino inválido."))?.as_bytes()),
    };
    let lifetime = lifetime.as_ref().map(|value| eval(engine, session, value)).transpose()?.unwrap_or(SqlValue::I32(i32::MAX));
    if lifetime.is_null() { return Err(error(8406, "O prazo da conversa não pode ser NULL.")); }
    let lifetime = lifetime.to_i64()?;
    if !(1..=i64::from(i32::MAX)).contains(&lifetime) { return Err(error(8411, "Prazo da conversa fora do intervalo permitido.")); }
    let related = match related {
        Some(RelatedConversation::Conversation(value)) => Some((eval_guid(engine, session, value, 8418)?, true)),
        Some(RelatedConversation::Group(value)) => Some((eval_guid(engine, session, value, 8420)?, false)),
        None => None,
    };
    let db = session.current_db.clone();
    let new_handle = with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, &db)?;
        let from = state.meta.services.iter().find(|service| service.name == *from_service)
            .ok_or_else(|| error(8423, format!("Serviço '{from_service}' não encontrado.")))?;
        let queue = service_queue(engine, &db, from)?;
        check_receive_permission(engine, session, &queue)?;
        let contract = require_contract(&state.meta, contract.as_deref().unwrap_or(BROKER_DEFAULT))?;
        if !session.auth_disabled {
            sec::check_broker_reference(engine, &sec::caller(engine, session), &db, PermClass::Contract, &contract.name, contract.principal_id)?;
        }
        let group = match related {
            Some((handle, true)) => {
                let (side, _) = lock_endpoint(engine, session, tid, &db, &state, handle)?;
                if side.service != from.id {
                    return Err(error(8414, "O grupo relacionado pertence a outro serviço."));
                }
                side.group
            }
            Some((group, false)) => {
                lock_wait(engine, session, tid, group_resource(&db, group), LockMode::Exclusive)?;
                for side in endpoints(engine, session, &state.endpoints)?.into_iter().filter(|side| side.group == group) {
                    if side.service != from.id {
                        return Err(error(8414, "O grupo relacionado pertence a outro serviço."));
                    }
                }
                group
            }
            None => {
                let group = new_guid();
                lock_wait(engine, session, tid, group_resource(&db, group), LockMode::Exclusive)?;
                group
            }
        };
        let side = Endpoint {
            handle: new_guid(), peer: new_guid(), group, initiator: true, service: from.id, remote_service: target,
            remote_broker, contract: contract.id, lifetime: SqlValue::datetime_micros(cassql_core::det::now_utc().timestamp_micros() + lifetime * 1_000_000),
            sequence: 0, state: "SO".into(), timer: SqlValue::Null, id: new_guid(), principal: principal(engine, session, &db, None)?, local_only,
            encryption_required: encryption.unwrap_or(true), remote_transport: false, destination_bound: false,
        };
        insert_indexed_row(engine, tid, &state.endpoints, &mut side.values())?;
        note_maintenance_write(engine, tid);
        Ok(side.handle)
    })?;
    session.variables.insert(handle.to_ascii_lowercase(), SqlValue::Guid(new_handle));
    Ok(())
}

fn utf16(value: &str) -> Vec<u8> {
    value.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn unicode_expression(session: &SessionState, expression: &Expr) -> bool {
    match expression {
        Expr::Literal(Literal::NString(_)) => true,
        Expr::Literal(Literal::String(_)) => false,
        Expr::Variable(name) => !matches!(procedural::exact_var_type(&session.variables, name), Some(SqlType::VarChar { .. } | SqlType::Char { .. })),
        Expr::Cast { data_type, .. } | Expr::Convert { data_type, .. } =>
            !matches!(parse_sql_type_str(&data_type_to_string(data_type)), SqlType::VarChar { .. } | SqlType::Char { .. }),
        Expr::Binary { left, right, .. } => unicode_expression(session, left) || unicode_expression(session, right),
        _ => true,
    }
}

fn message_body(engine: &Engine, session: &mut SessionState, body: Option<&Expr>) -> CasResult<SqlValue> {
    let Some(expression) = body else { return Ok(SqlValue::Null) };
    let value = eval(engine, session, expression)?;
    match value {
        SqlValue::Null => Err(error(8433, "O corpo da mensagem não pode ser NULL.")),
        SqlValue::String(text) if unicode_expression(session, expression) => Ok(SqlValue::Bytes(utf16(&text))),
        value => cassql_types::cast(&value, &SqlType::VarBinary { max: None }),
    }
}

fn xml_body(bytes: &[u8]) -> bool {
    cassql_types::convert::decode_xml_bytes(bytes).is_ok_and(|text| cassql_funcs::xml_is_well_formed(&text))
}

fn valid_message(message: &BrokerMessageTypeMeta, body: &SqlValue) -> bool {
    let bytes = match body { SqlValue::Bytes(bytes) => bytes.as_slice(), _ => &[] };
    match message.validation {
        BrokerValidation::None => true,
        BrokerValidation::Empty => bytes.is_empty(),
        BrokerValidation::WellFormedXml => !bytes.is_empty() && xml_body(bytes),
    }
}

struct Message<'a> {
    kind: &'a BrokerMessageTypeMeta,
    contract: &'a BrokerContractMeta,
    body: SqlValue,
    sequence: i64,
}

fn enqueue(engine: &Engine, tid: TxnId, queue: &TableMeta, target: &Endpoint, service: &BrokerServiceMeta, message: &Message<'_>) -> CasResult<()> {
    store_message(engine, tid, queue, target, service, message, READY)
}

fn store_message(engine: &Engine, tid: TxnId, queue: &TableMeta, target: &Endpoint, service: &BrokerServiceMeta, message: &Message<'_>, status: i8) -> CasResult<()> {
    let order = engine.catalog.lock().unwrap().next_identity_in_db(&queue.database, &queue.schema, &queue.name)?;
    let sequence = match message.kind.name.as_str() {
        BROKER_ERROR => ERROR_SEQUENCE,
        BROKER_DIALOG_TIMER => TIMER_SEQUENCE,
        _ => message.sequence,
    };
    insert_indexed_row(engine, tid, &queue.storage_key, &mut vec![
        SqlValue::I8(status), SqlValue::I8(PRIORITY), SqlValue::I64(order), SqlValue::Guid(target.group), SqlValue::Guid(target.handle),
        SqlValue::I64(sequence), SqlValue::String(service.name.clone()), SqlValue::I32(service.id),
        SqlValue::String(message.contract.name.clone()), SqlValue::I32(message.contract.id), SqlValue::String(message.kind.name.clone()),
        SqlValue::I32(message.kind.id), SqlValue::String(message.kind.validation.catalog_code().into()), message.body.clone(),
        SqlValue::datetime_micros(cassql_core::det::now_utc().timestamp_micros()),
    ])?;
    if status == READY {
        engine.broker_runtime.lock().unwrap().enqueued.insert(tid);
    }
    Ok(())
}

fn defer_message(engine: &Engine, tid: TxnId, state: &BrokerDatabase, sender: &Endpoint, from: &BrokerServiceMeta, message: &Message<'_>, reason: &str) -> CasResult<()> {
    insert_indexed_row(engine, tid, &state.transmission, &mut vec![
        SqlValue::Guid(sender.handle), SqlValue::String(sender.remote_service.clone()),
        sender.remote_broker.map_or(SqlValue::Null, |guid| SqlValue::String(Uuid::from_bytes(guid).to_string())),
        SqlValue::String(from.name.clone()), SqlValue::String(message.contract.name.clone()), SqlValue::datetime_micros(cassql_core::det::now_utc().timestamp_micros()),
        SqlValue::I64(message.sequence), SqlValue::String(message.kind.name.clone()), SqlValue::Bool(message.kind.name == BROKER_ERROR),
        SqlValue::Bool(message.kind.name == BROKER_END_DIALOG), message.body.clone(), SqlValue::String(reason.into()), SqlValue::I8(PRIORITY),
    ])?;
    note_maintenance_write(engine, tid);
    Ok(())
}

fn system_message(name: &str) -> BrokerMessageTypeMeta {
    broker_system_message_types().find(|kind| kind.name == name).expect("tipo de sistema")
}

#[allow(clippy::too_many_arguments)]
fn reject_message(engine: &Engine, session: &SessionState, tid: TxnId, state: &BrokerDatabase, sender: &mut Endpoint, from: &BrokerServiceMeta,
    contract: &BrokerContractMeta, code: i32, reason: &str) -> CasResult<()> {
    let queue = service_queue(engine, &session.current_db, from)?;
    let kind = system_message(BROKER_ERROR);
    let message = Message { kind: &kind, contract, body: error_body(-code, reason), sequence: ERROR_SEQUENCE };
    if queue_enabled_for_delivery(&queue) {
        lock_queue(engine, session, tid, &queue)?;
        enqueue(engine, tid, &queue, sender, from, &message)?;
    } else {
        let mut local = sender.clone();
        local.remote_service.clone_from(&from.name);
        local.remote_broker = None;
        defer_message(engine, tid, state, &local, from, &message, "A fila de origem está desligada.")?;
    }
    sender.state = "ER".into();
    sender.timer = SqlValue::Null;
    Ok(())
}

fn invalid_body_code(kind: &BrokerMessageTypeMeta) -> i32 {
    if kind.validation == BrokerValidation::Empty { 8430 } else { 9615 }
}

fn receive_terminal(side: &mut Endpoint, kind: &str) {
    if kind == BROKER_ERROR { side.state = "ER".into(); }
    else if side.active() { side.state = "DI".into(); }
    side.timer = SqlValue::Null;
}

fn notify_invalid_body(engine: &Engine, tid: TxnId, state: &BrokerDatabase, queue: &TableMeta,
    service: &BrokerServiceMeta, contract: &BrokerContractMeta, (mut side, row): (Endpoint, StoredRow)) -> CasResult<()> {
    let kind = system_message(BROKER_ERROR);
    let body = error_body(-8499, "O serviço remoto enviou um corpo incompatível com a validação do tipo de mensagem.");
    enqueue(engine, tid, queue, &side, service, &Message { kind: &kind, contract, body, sequence: ERROR_SEQUENCE })?;
    receive_terminal(&mut side, BROKER_ERROR);
    store_endpoint(engine, tid, &state.endpoints, row, &side)
}

#[allow(clippy::too_many_arguments)]
fn deliver_message(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, state: &BrokerDatabase,
    sender: &mut Endpoint, from: &BrokerServiceMeta, message: &Message<'_>) -> CasResult<()> {
    if !sender.remote_transport {
        if let Some(earlier) = confirmed(engine, session, &state.transmission)?.into_iter()
        .find(|row| row.first() == Some(&SqlValue::Guid(sender.handle))) {
            return defer_message(engine, tid, state, sender, from, message, &earlier[11].to_string_repr());
        }
    }
    if let Some(reason) = try_deliver(engine, session, tid, db, state, sender, from, message)? {
        defer_message(engine, tid, state, sender, from, message, reason)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn try_deliver(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, state: &BrokerDatabase,
    sender: &mut Endpoint, from: &BrokerServiceMeta, message: &Message<'_>) -> CasResult<Option<&'static str>> {
    if !state.meta.enabled { return Ok(Some("O Service Broker está desligado no banco de origem.")); }
    if state.meta.remote_bindings.iter().any(|binding| binding.service_name == sender.remote_service) {
        return Ok(Some("O vínculo remoto exige segurança de diálogo por certificado, ainda indisponível."));
    }
    let broker_instance = if sender.local_only { Some(*state.meta.guid.as_bytes()) } else {
        let route = match resolve_route(&state.meta, sender) { Ok(route) => route, Err(reason) => return Ok(Some(reason)) };
        if route.address != "LOCAL" {
            return Ok(Some(transport::prepare_remote(sender, &route, message)));
        }
        if sender.remote_transport { return Ok(Some("Diálogo de rede não pode mudar para entrega local.")); }
        sender.remote_broker.or_else(|| route.broker_instance.map(|guid| *guid.as_bytes()))
    };
    let target = match local_destination(engine, db, state, sender, broker_instance) {
        Ok(target) => target,
        Err(reason) => return Ok(Some(reason)),
    };
    let cross = !target.name.eq_ignore_ascii_case(db);
    if cross && target.is_system { return Ok(Some("Entrega entre bancos para bancos de sistema não é suportada.")); }
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let mut probe = ProbeLocks { manager: &lm, tid, release: Vec::new() };
    let remote;
    let destination = if cross {
        if sender.encryption_required { return Ok(Some("Diálogo entre bancos exige ENCRYPTION = OFF; segurança de diálogo por certificado indisponível.")); }
        // A origem já pode estar travada por uma transação explícita. Nunca espere por outro banco.
        if !probe.try_lock(database_resource(&target.name), LockMode::Shared)? {
            return Ok(Some("Banco de destino ocupado; a entrega será tentada novamente."));
        }
        let verified = match local_destination(engine, db, state, sender, broker_instance) {
            Ok(current) if current.name == target.name && current.database_id == target.database_id => current,
            _ => return Ok(Some("Banco de destino alterado; a entrega será tentada novamente.")),
        };
        remote = broker_database_metadata(engine, &verified.name)?;
        &remote
    } else { state };
    if cross {
        if !probe.try_lock(route_resource(&target.name, sender.peer), LockMode::Exclusive)? {
            return Ok(Some("Conversa de destino ocupada; a entrega será tentada novamente."));
        }
    } else {
        lock_wait(engine, session, tid, route_resource(db, sender.peer), LockMode::Shared)?;
    }
    let peer = endpoint_by_handle(engine, session, &destination.endpoints, sender.peer)?;
    if peer.as_ref().is_some_and(|side| side.peer != sender.handle || side.id != sender.id || side.initiator == sender.initiator) {
        return Ok(Some("O diálogo encontrado no destino não corresponde à origem."));
    }
    if cross && sender.active() && peer.is_none() && (!sender.initiator || sender.destination_bound || sender.state == "CO") {
        return Ok(Some("A outra ponta do diálogo não existe no banco de destino."));
    }
    if peer.as_ref().is_some_and(|side| !side.active()) || (peer.is_none() && (!sender.initiator || sender.destination_bound || sender.state == "CO")) {
        return Ok(None);
    }
    let to = match &peer {
        Some(side) => destination.meta.services.iter().find(|service| service.id == side.service),
        None => destination.meta.services.iter().find(|service| service.name == sender.remote_service),
    };
    let Some(to) = to else { return Ok(Some("O serviço de destino não foi encontrado.")); };
    if cross {
        match engine.auth.authorize_anonymous_broker_send(&target.name, &to.name) {
            Err(CasError::Sql { number: 916, .. }) => return Ok(Some("A função public não tem CONNECT no banco de destino.")),
            Err(CasError::Sql { number: 229, .. }) => return Ok(Some("A função public não tem SEND no serviço de destino.")),
            result => result?,
        }
    } else if !cross && sender.initiator && peer.is_none() && !session.auth_disabled && !matches!(message.kind.name.as_str(), BROKER_ERROR | BROKER_END_DIALOG) {
        match check_send_permission(engine, db, from, to) {
            Err(CasError::Sql { number: 229 | 916 | 15151, .. }) => {
                return Ok(Some("O dono do serviço emissor não tem SEND no destino."));
            }
            result => result?,
        }
    }
    let queue = service_queue(engine, &target.name, to)?;
    if !queue_enabled_for_delivery(&queue) {
        return Ok(Some("A fila de destino está desligada."));
    }
    let contract = if cross { contract(&destination.meta, &message.contract.name) } else { Some(message.contract.clone()) };
    let Some(contract) = contract.filter(|contract| peer.as_ref().map_or_else(|| to.contract_ids.contains(&contract.id), |side| side.contract == contract.id)) else {
        reject_message(engine, session, tid, state, sender, from, message.contract, 8408, "O serviço de destino não aceita o contrato.")?;
        return Ok(None);
    };
    let kind = if cross {
        let Some(kind) = message_type(&destination.meta, &message.kind.name) else { return Ok(Some("Tipo de mensagem ausente no destino.")); };
        let system = matches!(kind.name.as_str(), BROKER_ERROR | BROKER_END_DIALOG);
        if !system && !contract.messages.iter().any(|item| item.message_type_id == kind.id && match item.sender {
            BrokerSender::Any => true, BrokerSender::Initiator => sender.initiator, BrokerSender::Target => !sender.initiator,
        }) { return Ok(Some("O contrato no destino não permite este tipo ou remetente.")); }
        kind
    } else { message.kind.clone() };
    let invalid = [&kind, message.kind].into_iter().find(|kind| !valid_message(kind, &message.body));
    let terminal = matches!(kind.name.as_str(), BROKER_ERROR | BROKER_END_DIALOG);
    if cross {
        if !probe.try_lock(LockResource::Table(queue.storage_key.clone()), LockMode::IntentExclusive)? {
            return Ok(Some("Fila de destino ocupada; a entrega será tentada novamente."));
        }
        // DROP/RENAME/ALTER DATABASE entram pelo catálogo: depois da trava, valide novamente o destino.
        let cat = engine.catalog.lock().unwrap();
        if !cat.get_database(&target.name).is_some_and(|current| current.database_id == target.database_id
            && current.state == DatabaseState::Online && !current.is_read_only && current.user_access.eq_ignore_ascii_case("MULTI_USER"))
            || cat.find_table_by_storage_key(&queue.storage_key).is_none() {
            return Ok(Some("Banco ou fila de destino alterado; a entrega será tentada novamente."));
        }
    } else { lock_queue(engine, session, tid, &queue)?; }
    let peer_row = if let Some(peer) = peer.as_ref().filter(|_| invalid.is_some() || terminal) {
        if !probe.try_lock(group_resource(&target.name, peer.group), LockMode::Exclusive)? {
            return Ok(Some("Grupo de destino ocupado; a entrega será tentada novamente."));
        }
        let row = physical_endpoint(engine, &destination.endpoints, peer.handle)?.ok_or_else(|| conversation_missing(peer.handle))?;
        let current = Endpoint::decode(&row.2)?;
        if current.group != peer.group || !current.active() {
            return Ok(Some("Grupo de destino alterado; a entrega será tentada novamente."));
        }
        Some((current, row))
    } else { None };
    probe.release.clear();
    if let Some(invalid) = invalid {
        if let Some(peer) = peer_row {
            notify_invalid_body(engine, tid, destination, &queue, to, &contract, peer)?;
        }
        reject_message(engine, session, tid, state, sender, from, message.contract, invalid_body_code(invalid), "O corpo da mensagem falhou na validação.")?;
        return Ok(None);
    }
    let peer = match peer {
        Some(peer) => peer,
        None => {
            let peer = Endpoint {
                handle: sender.peer, peer: sender.handle, group: new_guid(), initiator: false, service: to.id, remote_service: from.name.clone(),
                remote_broker: cross.then(|| *state.meta.guid.as_bytes()), contract: contract.id, lifetime: sender.lifetime.clone(), sequence: 0, state: "CO".into(),
                timer: SqlValue::Null, id: sender.id, principal: to.principal_id, local_only: !cross,
                encryption_required: sender.encryption_required, remote_transport: false, destination_bound: cross,
            };
            insert_indexed_row(engine, tid, &destination.endpoints, &mut peer.values())?;
            peer
        }
    };
    enqueue(engine, tid, &queue, &peer, to, &Message { kind: &kind, contract: &contract, body: message.body.clone(), sequence: message.sequence })?;
    if let Some((mut peer, row)) = peer_row {
        receive_terminal(&mut peer, &kind.name);
        store_endpoint(engine, tid, &destination.endpoints, row, &peer)?;
    }
    if cross || !sender.local_only {
        sender.remote_broker = Some(*destination.meta.guid.as_bytes());
        sender.destination_bound = true;
    }
    if sender.state == "SO" { sender.state = "CO".into(); }
    Ok(None)
}

fn resolve_route(broker: &BrokerMeta, sender: &Endpoint) -> Result<BrokerRouteMeta, &'static str> {
    let now = utc_ticks();
    let rank = |route: &BrokerRouteMeta| match (route.service_name.is_some(), route.broker_instance.is_some(), sender.remote_broker.is_some()) {
        (true, true, true) => 0,
        (true, false, _) => 1,
        (true, true, false) => 2,
        (false, _, _) => 3,
    };
    let mut routes = broker.routes().filter(|route| route.expires.is_none_or(|expires| expires > now)
        && route.service_name.as_ref().is_none_or(|service| service == &sender.remote_service)
        && route.broker_instance.is_none_or(|instance| sender.remote_broker.is_none_or(|target| *instance.as_bytes() == target)))
        .collect::<Vec<_>>();
    routes.sort_unstable_by_key(|route| (rank(route), route.id));
    let mut routes = routes.into_iter();
    let Some(chosen) = routes.next() else { return Err("Nenhuma rota ativa para o serviço de destino."); };
    if routes.take_while(|route| rank(route) == rank(&chosen)).any(|route| {
        (route.address, route.broker_instance, route.mirror_address) != (chosen.address.clone(), chosen.broker_instance, chosen.mirror_address.clone())
    }) { return Err("Rotas igualmente específicas levam a destinos diferentes."); }
    Ok(chosen)
}

fn local_destination(engine: &Engine, db: &str, state: &BrokerDatabase, sender: &Endpoint,
    instance: Option<Guid>) -> Result<cassql_catalog::DatabaseMeta, &'static str> {
    let cat = engine.catalog.lock().unwrap();
    let has_service = |broker: &BrokerMeta| broker.services.iter().any(|service| service.name == sender.remote_service);
    if sender.local_only || instance == Some(*state.meta.guid.as_bytes())
        || instance.is_none() && (sender.state == "CO" || has_service(&state.meta)) {
        return cat.get_database(db).cloned().ok_or("O banco de origem não foi encontrado.");
    }
    let mut candidates = cat.list_databases().into_iter().filter(|database| !database.name.eq_ignore_ascii_case(db)
        && database.broker.as_ref().is_some_and(|broker| match instance {
            Some(guid) => *broker.guid.as_bytes() == guid,
            None => has_service(broker),
        }));
    let Some(target) = candidates.next() else { return Err("O serviço ou a instância Broker de destino não foi encontrado."); };
    if candidates.next().is_some() { return Err("Destino ambíguo; informe BROKER_INSTANCE para o serviço de destino."); }
    if target.state != DatabaseState::Online { return Err("O banco de destino não está online."); }
    if target.is_read_only { return Err("O banco de destino está em somente leitura."); }
    if !target.user_access.eq_ignore_ascii_case("MULTI_USER") { return Err("O banco de destino não está em MULTI_USER."); }
    if !target.broker.as_ref().is_some_and(|broker| broker.enabled) { return Err("O Service Broker está desligado no banco de destino."); }
    if !target.broker.as_deref().is_some_and(has_service) && sender.state == "SO" {
        return Err("O serviço de destino não foi encontrado na instância Broker indicada.");
    }
    Ok(target)
}

fn dialog_peer(engine: &Engine, session: &SessionState, state: &BrokerDatabase, side: &Endpoint) -> CasResult<Option<Endpoint>> {
    if side.remote_transport { return Ok(None); }
    let key = if let Some(guid) = side.remote_broker.filter(|guid| *guid != *state.meta.guid.as_bytes()) {
        let cat = engine.catalog.lock().unwrap();
        let mut databases = cat.list_databases().into_iter().filter(|db| db.broker.as_ref().is_some_and(|broker| *broker.guid.as_bytes() == guid));
        let db = databases.next();
        if databases.next().is_some() { return Ok(None); }
        let Some(key) = db.and_then(|db| cat.get_internal_table(&db.name, ENDPOINTS)).map(|table| table.storage_key.clone()) else { return Ok(None) };
        key
    } else { state.endpoints.clone() };
    match endpoint_by_handle(engine, session, &key, side.peer) {
        Ok(peer) => Ok(peer.filter(|peer| peer.peer == side.handle && peer.id == side.id)),
        Err(CasError::Sql { number: 208 | STALE_TABLE, .. }) | Err(CasError::NotFound(_)) if key != state.endpoints => Ok(None),
        Err(error) => Err(error),
    }
}

fn send(engine: &Engine, session: &mut SessionState, handles: &[Expr], kind: Option<&str>, body: Option<&Expr>) -> CasResult<()> {
    let mut unique = BTreeSet::new();
    for expression in handles {
        let handle = eval_guid(engine, session, expression, 8418)?;
        if !unique.insert(handle) { return Err(error(8451, "A conversa aparece mais de uma vez em SEND.")); }
    }
    let body = message_body(engine, session, body)?;
    let db = session.current_db.clone();
    with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, &db)?;
        let name = kind.unwrap_or(BROKER_DEFAULT);
        let kind = message_type(&state.meta, name).ok_or_else(|| error(8428, format!("Tipo de mensagem '{name}' não encontrado.")))?;
        for handle in unique {
            let (mut side, (rid, before, old)) = lock_endpoint(engine, session, tid, &db, &state, handle)?;
            let from = service_by_id(&state, side.service)?;
            let queue = service_queue(engine, &db, from)?;
            check_receive_permission(engine, session, &queue)?;
            let peer = dialog_peer(engine, session, &state, &side)?;
            if !side.active() || peer.as_ref().is_some_and(|peer| !peer.active()) {
                return Err(error(8429, "A conversa não está em um estado válido para SEND."));
            }
            let contract = contract_by_id(&state, side.contract)?;
            let usage = contract.messages.iter().find(|item| item.message_type_id == kind.id)
                .ok_or_else(|| error(8431, format!("O tipo de mensagem '{name}' não pertence ao contrato.")))?;
            match (usage.sender, side.initiator) {
                (BrokerSender::Target, true) => return Err(error(8432, "O tipo de mensagem só pode ser enviado pelo destino.")),
                (BrokerSender::Initiator, false) => return Err(error(8434, "O tipo de mensagem só pode ser enviado pelo iniciador.")),
                _ => {}
            }
            let message = Message { kind: &kind, contract: &contract, body: body.clone(), sequence: side.sequence };
            let retention = queue.queue.as_ref().is_some_and(|opts| opts.retention);
            if retention && !queue_enabled_for_delivery(&queue) {
                return Err(error(9618, "A fila de origem está desligada e RETENTION está habilitada."));
            }
            deliver_message(engine, session, tid, &db, &state, &mut side, from, &message)?;
            if retention {
                lock_queue(engine, session, tid, &queue)?;
                store_message(engine, tid, &queue, &side, from, &message, 3)?;
            }
            side.sequence = side.sequence.checked_add(1).ok_or_else(|| error(8115, "Sequência de mensagens esgotada."))?;
            update_indexed_row(engine, tid, &state.endpoints, rid, &before, &old, &mut side.values())?;
        }
        Ok(())
    })
}

fn delete_messages(engine: &Engine, session: &SessionState, tid: TxnId, key: &str, handle: Guid, column: usize, sequence: usize) -> CasResult<()> {
    let handle = SqlValue::Guid(handle);
    let seen = confirmed(engine, session, key)?.into_iter().filter(|row| row.get(column) == Some(&handle))
        .map(|row| row[sequence].to_i64()).collect::<CasResult<BTreeSet<_>>>()?;
    for (rid, before, row) in physical_rows(engine, key, |row| row.get(column) == Some(&handle)
        && row[sequence].to_i64().is_ok_and(|sequence| seen.contains(&sequence)))? {
        delete_indexed_row(engine, tid, key, rid, before, &row)?;
    }
    Ok(())
}

fn end_conversation(engine: &Engine, session: &mut SessionState, handle: &Expr, end: &ConversationEnd) -> CasResult<()> {
    let handle = eval_guid(engine, session, handle, 8418)?;
    let warning = if let ConversationEnd::Error { code, description } = end {
        let code = eval(engine, session, code)?;
        let description = eval(engine, session, description)?;
        if code.is_null() || description.is_null() { return Err(error(8419, "Informe o código e a descrição do erro.")); }
        let code = i32::try_from(code.to_i64()?).ok().filter(|code| *code > 0)
            .ok_or_else(|| error(50000, "O código de erro do diálogo deve ser um inteiro positivo."))?;
        Some(error_body(code, &description.to_string_repr().chars().take(3000).collect::<String>()))
    } else { None };
    let cleanup = matches!(end, ConversationEnd::Cleanup);
    let db = session.current_db.clone();
    with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, &db)?;
        let (mut side, (rid, before, old)) = lock_endpoint(engine, session, tid, &db, &state, handle)?;
        check_conversation_owner(engine, session, &db, &side, cleanup)?;
        if matches!(side.state.as_str(), "DO" | "EO") && !cleanup { return Err(error(8427, "A conversa já foi encerrada neste lado.")); }
        lock_ending_route(engine, tid, &db, &side)?;
        let from = service_by_id(&state, side.service).ok();
        if let Some(from) = from {
            let queue = service_queue(engine, &db, from)?;
            lock_queue(engine, session, tid, &queue)?;
            delete_messages(engine, session, tid, &queue.storage_key, handle, QUEUE_HANDLE, 2)?;
        }
        if cleanup || warning.is_some() {
            delete_messages(engine, session, tid, &state.transmission, handle, 0, 6)?;
        }
        note_maintenance_write(engine, tid);
        if cleanup { return delete_indexed_row(engine, tid, &state.endpoints, rid, before, &old); }
        let peer = dialog_peer(engine, session, &state, &side)?;
        if side.active() && (side.sequence > 0 || peer.is_some() || side.remote_transport && !side.initiator) {
            if let (Some(from), Ok(contract)) = (from, contract_by_id(&state, side.contract)) {
                let kind = system_message(if warning.is_some() { BROKER_ERROR } else { BROKER_END_DIALOG });
                let message = Message { kind: &kind, contract: &contract, body: warning.unwrap_or(SqlValue::Null), sequence: side.sequence };
                if message.kind.name != BROKER_ERROR || peer.is_some() || side.remote_transport {
                    deliver_message(engine, session, tid, &db, &state, &mut side, from, &message)?;
                }
            }
        }
        side.state = if matches!(end, ConversationEnd::Error { .. }) { "EO".into() } else { "DO".into() };
        side.timer = SqlValue::Null;
        update_indexed_row(engine, tid, &state.endpoints, rid, &before, &old, &mut side.values())
    })
}

fn utc_ticks() -> i64 { cassql_core::det::now_utc().timestamp_micros() * 10 }

fn ticks(value: &SqlValue) -> Option<i64> {
    if let SqlValue::DateTime(instant) = value { Some(*instant) } else { None }
}

fn begin_timer(engine: &Engine, session: &mut SessionState, handle: &Expr, timeout: &Expr) -> CasResult<()> {
    let handle = eval_guid(engine, session, handle, 8418)?;
    let timeout = eval(engine, session, timeout)?;
    if timeout.is_null() { return Err(error(8406, "O prazo do temporizador não pode ser NULL.")); }
    let seconds = timeout.to_i64()?;
    if !(0..=i64::from(i32::MAX)).contains(&seconds) { return Err(error(8411, "Prazo do temporizador fora do intervalo permitido.")); }
    let db = session.current_db.clone();
    with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, &db)?;
        let (mut side, (rid, before, old)) = lock_endpoint(engine, session, tid, &db, &state, handle)?;
        check_timer_permission(engine, session, &db, service_by_id(&state, side.service)?)?;
        if !side.active() { return Err(error(8458, "A conversa não aceita temporizador neste estado.")); }
        let deadline = utc_ticks() + seconds * 10_000_000;
        if ticks(&side.lifetime).is_some_and(|lifetime| deadline > lifetime) {
            return Err(error(8410, "O temporizador não pode ultrapassar o prazo da conversa."));
        }
        side.timer = SqlValue::DateTime(deadline);
        note_maintenance_write(engine, tid);
        update_indexed_row(engine, tid, &state.endpoints, rid, &before, &old, &mut side.values())
    })
}

#[derive(Default)]
pub(super) struct Runtime {
    received: HashMap<TxnId, HashSet<String>>,
    receive_savepoints: HashMap<TxnId, Vec<(String, HashSet<String>)>>,
    poison: HashMap<String, u8>,
    sweeps: HashMap<String, Sweep>,
    enqueued: HashSet<TxnId>,
    maintenance_writes: HashSet<TxnId>,
    readers: HashMap<u16, Reader>,
    monitors: HashMap<String, Monitor>,
    suspended: HashMap<String, usize>,
    waiting: HashMap<u16, String>,
    visibility: u64,
    connections: BTreeMap<Uuid, (bool, i64)>,
    receipt_cleanup: HashMap<String, (i64, Guid)>,
}

pub struct NetworkConnection<'a> { engine: &'a Engine, id: Uuid }

pub fn note_network_connection(engine: &Engine, inbound: bool) -> NetworkConnection<'_> {
    let id = Uuid::new_v4();
    engine.broker_runtime.lock().unwrap().connections.insert(id, (inbound, utc_ticks()));
    NetworkConnection { engine, id }
}

impl Drop for NetworkConnection<'_> {
    fn drop(&mut self) { self.engine.broker_runtime.lock().unwrap().connections.remove(&self.id); }
}

#[derive(Clone, Copy)]
struct Sweep {
    endpoints: u64,
    transmission: u64,
    visibility: u64,
    next: i64,
}

fn note_receive(engine: &Engine, session: &SessionState, tid: TxnId, key: &str) {
    let mut runtime = engine.broker_runtime.lock().unwrap();
    runtime.received.entry(tid).or_default().insert(key.into());
    if let Some(reader) = runtime.readers.get_mut(&session.session_id).filter(|reader| reader.key == key) { reader.received = true; }
}

pub(super) fn save_receive_state(engine: &Engine, tid: TxnId, name: &str) {
    let mut runtime = engine.broker_runtime.lock().unwrap();
    let received = runtime.received.get(&tid).cloned().unwrap_or_default();
    runtime.receive_savepoints.entry(tid).or_default().push((name.into(), received));
}

pub(super) fn rollback_receive_state(engine: &Engine, tid: TxnId, name: &str) {
    let mut runtime = engine.broker_runtime.lock().unwrap();
    let Some(marks) = runtime.receive_savepoints.get_mut(&tid) else { return };
    let Some(at) = marks.iter().rposition(|(saved, _)| saved.eq_ignore_ascii_case(name)) else { return };
    let saved = marks[at].1.clone();
    marks.truncate(at + 1);
    runtime.received.insert(tid, saved);
}

pub(super) fn take_received(engine: &Engine, tid: TxnId) -> Vec<String> {
    let queues = engine.broker_runtime.lock().unwrap().received.remove(&tid).unwrap_or_default();
    queues.into_iter().collect::<BTreeSet<_>>().into_iter().collect()
}

pub(super) fn count_receive(cat: &mut CatalogManager, key: &str, committed: bool) -> CasResult<()> {
    let Some(mut table) = cat.find_table_by_storage_key(key).cloned() else { return Ok(()); };
    let Some(queue) = table.queue.as_mut() else { return Ok(()); };
    let count = (!committed && queue.poison_message_handling).then(|| queue.raft_rollbacks.unwrap_or(0).saturating_add(1));
    if queue.raft_rollbacks == count { return Ok(()); }
    queue.raft_rollbacks = count;
    cat.replace_table(table)
}

pub(super) fn finish_transaction(engine: &Engine, cat: &mut CatalogManager, tid: TxnId, committed: bool) -> CasResult<()> {
    let mut runtime = engine.broker_runtime.lock().unwrap();
    let enqueued = runtime.enqueued.remove(&tid);
    let changed = runtime.maintenance_writes.remove(&tid);
    runtime.receive_savepoints.remove(&tid);
    if committed && (enqueued || changed) {
        runtime.visibility = runtime.visibility.wrapping_add(1);
    }
    if committed && (enqueued || changed) {
        engine.broker_wake.send_modify(|count| *count = count.wrapping_add(1));
    }
    if let Some(queues) = runtime.received.remove(&tid) {
        if let Some(leader) = crate::change_set::leader() {
            if !committed { leader.poisoned(queues.into_iter().collect::<BTreeSet<_>>().into_iter().collect()); }
            return Ok(());
        }
        if cassql_core::det::is_active() {
            drop(runtime);
            return queues.into_iter().collect::<BTreeSet<_>>().iter().try_for_each(|key| count_receive(cat, key, committed));
        }
        for key in queues {
            if committed { runtime.poison.remove(&key); }
            else {
                let count = runtime.poison.entry(key).or_default();
                *count = count.saturating_add(1);
            }
        }
    }
    Ok(())
}

fn note_maintenance_write(engine: &Engine, tid: TxnId) {
    engine.broker_runtime.lock().unwrap().maintenance_writes.insert(tid);
}

#[derive(Debug, Clone)]
pub struct ActivationIdentity {
    pub(crate) database: String,
    pub(crate) user: String,
    principal_id: i32,
}

impl ActivationIdentity {
    pub(crate) fn caller(&self) -> Caller {
        Caller { login: String::new(), as_user: Some(self.user.clone()), as_db: Some(self.database.clone()), as_principal_id: Some(self.principal_id) }
    }
}

struct Reader {
    key: String,
    database: String,
    database_id: i32,
    queue_id: i32,
    procedure: String,
    principal_id: i32,
    received: bool,
}

#[derive(Default)]
struct Monitor {
    failures: u32,
    next: Option<Instant>,
    last_start: Option<Instant>,
    activated: Option<i64>,
    last_empty: Option<i64>,
    ready: bool,
}

pub const MAX_ACTIVATION_READERS: usize = 64;

pub fn subscribe_activation(engine: &Engine) -> tokio::sync::watch::Receiver<u64> { engine.broker_wake.subscribe() }

fn activated_queue(engine: &Engine, session: &SessionState, queue: &TableMeta) -> CasResult<bool> {
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let locked = |group| lm.has_group_lock_activity(&queue.database, group);
    if let Ok(state) = broker_database_metadata(engine, &queue.database) {
        let mut cat = engine.catalog.lock().unwrap();
        if let Ok(Some(view)) = ready_view(engine, session, cat.storage(), &queue.storage_key, &state.endpoints) {
            let mut ready = false;
            view.candidates(ReadyFilter::All, |group| { ready = !locked(group); Ok(ready) })?;
            return Ok(ready);
        }
    }
    let messages = confirmed(engine, session, &queue.storage_key)?;
    let ready: HashSet<_> = messages.iter().filter_map(|row| ReadyMessage::decode(row))
        .filter(|row| !locked(row.group)).map(|row| (row.handle, row.group)).collect();
    if ready.is_empty() { return Ok(false); }
    let state = broker_database_metadata(engine, &queue.database)?;
    Ok(endpoints(engine, session, &state.endpoints)?.iter()
        .any(|side| ready.contains(&(side.handle, side.group)) && selectable_endpoint(side)))
}

/// Decide quais leitores iniciar sem aguardar travas de grupo. Cada leitor detém o motor só durante a execução.
pub fn schedule_activation(engine: &Arc<Engine>, stop: &tokio::sync::watch::Receiver<bool>) {
    if *stop.borrow() || reject_cluster().is_err() { return; }
    let candidates = {
        let cat = engine.catalog.lock().unwrap();
        let mut queues = Vec::new();
        for db in cat.list_databases().into_iter().filter(|db| db.state == DatabaseState::Online && !db.is_read_only
            && db.broker.as_ref().is_some_and(|broker| broker.enabled)) {
            queues.extend(cat.all_tables_in_db(&db.name).filter_map(|table| {
                let activation = table.queue.as_ref().filter(|opts| opts.enabled)?.activation.as_ref()?;
                (activation.enabled && activation.max_queue_readers > 0).then(|| (db.database_id, table.clone(), activation.clone()))
            }));
        }
        queues
    };
    let mut probe = SessionState { lock_timeout: 0, ..Default::default() };
    for (db_id, queue, activation) in candidates {
        if *stop.borrow() { break; }
        let key = &queue.storage_key;
        let now = Instant::now();
        let runtime = engine.broker_runtime.lock().unwrap();
        if runtime.readers.len() >= MAX_ACTIVATION_READERS { break; }
        if runtime.suspended.contains_key(&queue.database.to_lowercase()) { continue; }
        let count = runtime.readers.values().filter(|reader| reader.key == *key).count();
        let throttled = runtime.monitors.get(key).is_some_and(|monitor| monitor.next.is_some_and(|next| next > now)
            || (count > 0 && monitor.last_start.is_some_and(|last| now.duration_since(last) < Duration::from_secs(1))));
        if throttled || count >= usize::from(activation.max_queue_readers) { continue; }
        drop(runtime);
        probe.current_db.clone_from(&queue.database);
        let ready = match activated_queue(engine, &probe, &queue) {
            Ok(ready) => ready,
            Err(error) => { tracing::warn!(queue = %key, %error, "Falha ao inspecionar fila de ativação"); continue; }
        };
        let mut session = ready.then(|| engine.new_session());
        let mut runtime = engine.broker_runtime.lock().unwrap();
        let monitor = runtime.monitors.entry(key.clone()).or_default();
        monitor.ready = ready;
        if !ready { continue; }
        if runtime.suspended.contains_key(&queue.database.to_lowercase()) || *stop.borrow()
            || runtime.readers.len() >= MAX_ACTIVATION_READERS
            || runtime.readers.values().filter(|reader| reader.key == *key).count() >= usize::from(activation.max_queue_readers) {
            drop(runtime);
            if let Some(session) = &mut session { engine.close_session(session); }
            continue;
        }
        let mut session = session.expect("sessão da fila pronta");
        session.app_name = "casSQL Service Broker".into();
        session.current_db.clone_from(&queue.database);
        session.login_name.clear();
        engine.diag.update_session_database(i32::from(session.session_id), &queue.database);
        let procedure = format!("{}.{}", activation.procedure_schema, activation.procedure_name);
        let monitor = runtime.monitors.get_mut(key).unwrap();
        monitor.last_start = Some(now);
        monitor.activated = Some(utc_ticks());
        runtime.readers.insert(session.session_id, Reader {
            key: key.clone(), database: queue.database.clone(), database_id: db_id, queue_id: queue.object_id,
            procedure, principal_id: activation.principal_id, received: false,
        });
        drop(runtime);
        let engine = Arc::clone(engine);
        let stop = stop.clone();
        tokio::task::spawn_blocking(move || run_activation(&engine, session, queue, activation, &stop));
    }
}

fn run_activation(engine: &Engine, mut session: SessionState, queue: TableMeta, activation: QueueActivationMeta,
    stop: &tokio::sync::watch::Receiver<bool>) {
    let spid = session.session_id;
    let procedure = format!("{}.{}", activation.procedure_schema, activation.procedure_name);
    let mut request = None;
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> CasResult<ExecResult> {
        if *stop.borrow() { return Err(error(596, "Servidor em encerramento.")); }
        ensure_not_interrupted(engine, &session)?;
        let target = activation.procedure_database.as_deref().unwrap_or(&queue.database);
        let proc = {
            let cat = engine.catalog.lock().unwrap();
            if !cat.get_database(&queue.database).is_some_and(|db| db.state == DatabaseState::Online && !db.is_read_only
                && db.broker.as_ref().is_some_and(|broker| broker.enabled)) {
                return Err(error(9617, "O Service Broker do banco está indisponível para ativação."));
            }
            let current = cat.find_table_by_storage_key(&queue.storage_key).and_then(|table| table.queue.as_ref())
                .filter(|opts| opts.enabled).and_then(|opts| opts.activation.as_ref());
            if current != Some(&activation) { return Err(error(9617, "A ativação da fila foi alterada.")); }
            cat.get_procedure_in_db(target, &activation.procedure_schema, &activation.procedure_name).cloned()
                .ok_or_else(|| error(2812, "Procedure de ativação não encontrada."))?
        };
        let identity = ActivationIdentity { database: queue.database.clone(), user: activation.execute_as.clone(), principal_id: activation.principal_id };
        engine.auth.authorize_object(&identity.caller(), target, &proc.schema, &proc.name, Permission::Execute, &[])?;
        let request_id = engine.next_request_id.fetch_add(1, Ordering::Relaxed);
        engine.diag.register_request(RequestInfo {
            session_id: i32::from(spid), request_id, command: "BROKER ACTIVATION".into(), sql_text: String::new(),
            status: "running".into(), start_time: Utc::now(), wait_type: None, blocking_session_id: None,
            database_name: queue.database.clone(),
        });
        request = Some(request_id);
        sec::in_broker_activation(engine, &mut session, identity, |session| {
            sec::in_module(engine, session, target, &proc.definition_sql, |session| procedural::exec_user_procedure(engine, session, &proc, &[]))
        })
    }))
    .unwrap_or_else(|_| {
        if engine.catalog.is_poisoned() || engine.wal.is_poisoned() || engine.txn.is_poisoned() {
            tracing::error!(spid, "Pânico durante ativação do Service Broker com estado global comprometido; encerrando o servidor para recuperar pelo log");
            std::process::abort();
        }
        Err(error(50000, "Falha interna na execução da procedure de ativação."))
    });
    if let Some(request_id) = request { engine.diag.unregister_request(i32::from(spid), request_id); }
    let status = match run {
        Ok(out) => {
            let code = out.events.iter().find_map(|event| match event { ExecEvent::Error(err) => Some(err.number), _ => None });
            if !out.info_messages.is_empty() || !out.result_sets.is_empty() {
                tracing::info!(queue = %queue.name, %procedure, messages = out.info_messages.len(), result_sets = out.result_sets.len(), "Saída da ativação do Service Broker");
            }
            code
        }
        Err(CasError::Sql { number, .. }) => Some(number),
        Err(_) => Some(50000),
    };
    let unclosed = session.current_txn.is_some();
    let status = status.or(unclosed.then_some(8415));
    if let Some(number) = status { tracing::warn!(queue = %queue.name, %procedure, number, "Falha na ativação do Service Broker"); }
    engine.close_session_with(&mut session, || {
        let mut runtime = engine.broker_runtime.lock().unwrap();
        if let Some(reader) = runtime.readers.remove(&spid) {
            let monitor = runtime.monitors.entry(reader.key).or_default();
            if status.is_none() && reader.received {
                monitor.failures = 0;
                monitor.next = None;
            } else {
                let seconds = (1u64 << monitor.failures.min(6)).min(60);
                monitor.failures = monitor.failures.saturating_add(1);
                monitor.next = Some(Instant::now() + Duration::from_secs(seconds));
            }
        }
    });
}

pub fn stop_activation(engine: &Engine) {
    let runtime = engine.broker_runtime.lock().unwrap();
    for &spid in runtime.readers.keys() { engine.diag.kill_session(i32::from(spid)); }
}

pub(super) struct ActivationPause<'a> { engine: &'a Engine, database: String }

impl Drop for ActivationPause<'_> {
    fn drop(&mut self) {
        let mut runtime = self.engine.broker_runtime.lock().unwrap();
        if let Some(count) = runtime.suspended.get_mut(&self.database) {
            *count -= 1;
            if *count == 0 { runtime.suspended.remove(&self.database); }
        }
    }
}

pub(super) fn pause_activation<'a>(engine: &'a Engine, session: &SessionState, database: &str) -> CasResult<ActivationPause<'a>> {
    let database = database.to_ascii_lowercase();
    if session.broker_identity.as_ref().is_some_and(|identity| identity.database.eq_ignore_ascii_case(&database)) {
        return Err(error(3101, "Uma procedure de ativação não pode interromper sua própria fila."));
    }
    *engine.broker_runtime.lock().unwrap().suspended.entry(database.clone()).or_default() += 1;
    let guard = ActivationPause { engine, database };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        ensure_not_interrupted(engine, session)?;
        let runtime = engine.broker_runtime.lock().unwrap();
        let mut readers = runtime.readers.iter().filter(|(_, reader)| reader.database.eq_ignore_ascii_case(&guard.database)).peekable();
        if readers.peek().is_none() { break; }
        for (&spid, _) in readers { engine.diag.kill_session(i32::from(spid)); }
        drop(runtime);
        if Instant::now() >= deadline { return Err(error(3101, "Os leitores de ativação não encerraram no prazo.")); }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(guard)
}

pub(super) fn database_option(engine: &Engine, session: &mut SessionState, db: &str, words: &[&str]) -> CasResult<bool> {
    if words.first() != Some(&"SET") { return Ok(false); }
    let Some(name) = words.get(1) else { return Ok(false) };
    if *name == "HONOR_BROKER_PRIORITY" {
        reject_cluster()?;
        return Err(error(40517, "HONOR_BROKER_PRIORITY não é suportado."));
    }
    let Some(option) = BrokerDatabaseOption::parse(name) else { return Ok(false) };
    reject_cluster()?;
    if session.current_txn.is_some() { return Err(error(226, "ALTER DATABASE não é permitido em uma transação de usuário.")); }
    let _pause = (!cassql_core::det::is_raft_sql_v2()).then(|| pause_activation(engine, session, db)).transpose()?;
    with_dml_txn(engine, session, |tid, session| {
        let names = [("\u{1}broker".into(), String::new(), String::new()), broker_ddl_name(db)];
        let _locks = lock_objects(engine, session, &names, |_| Vec::new())?;
        check_writable(engine, session, db)?;
        let (meta, tables) = {
            let cat = engine.catalog.lock().unwrap();
            let database = cat.get_database(db).ok_or_else(|| error(911, format!("Banco '{db}' não encontrado.")))?;
            let mut meta = database.broker.as_deref().cloned().unwrap_or_default();
            meta.enabled = option != BrokerDatabaseOption::Disable;
            if option == BrokerDatabaseOption::New || meta.guid.is_nil() { meta.guid = cassql_core::det::uuid_v4(); }
            if meta.enabled { cat.check_broker_guid(db, meta.guid)?; }
            let mut tables = cat.all_tables_in_db(db).filter(|table| table.queue.is_some() || (table.internal && matches!(table.name.as_str(), ENDPOINTS | TRANSMISSION | transport::RECEIPTS)))
                .cloned().collect::<Vec<_>>();
            if cassql_core::det::is_raft_sql_v2() { tables.sort_by_key(|table| table.object_id); }
            (meta, tables)
        };
        if option == BrokerDatabaseOption::New {
            for table in &tables {
                lock_queue(engine, session, tid, table)?;
                for (rid, before, old) in physical_rows(engine, &table.storage_key, |_| true)? {
                    ensure_not_interrupted(engine, session)?;
                    delete_indexed_row(engine, tid, &table.storage_key, rid, before, &old)?;
                }
            }
        } else if option == BrokerDatabaseOption::ErrorConversations {
            if let Some(endpoints) = tables.iter().find(|table| table.internal && table.name == ENDPOINTS) {
                let mut state = broker_database_metadata(engine, db)?;
                state.meta.enabled = true;
                let kind = system_message(BROKER_ERROR);
                for (rid, before, old) in physical_rows(engine, &endpoints.storage_key, |_| true)? {
                    ensure_not_interrupted(engine, session)?;
                    let mut side = Endpoint::decode(&old)?;
                    if !selectable_endpoint(&side) { continue; }
                    delete_messages(engine, session, tid, &state.transmission, side.handle, 0, 6)?;
                    if let (Ok(service), Ok(contract)) = (service_by_id(&state, side.service), contract_by_id(&state, side.contract)) {
                        let message = Message { kind: &kind, contract: &contract, body: error_body(-9719, "A conversa foi encerrada pela opção do banco."), sequence: ERROR_SEQUENCE };
                        system_to_local(engine, session, tid, db, &state, &side, service, &message)?;
                    }
                    side.state = "ER".into();
                    side.timer = SqlValue::Null;
                    update_indexed_row(engine, tid, &state.endpoints, rid, &before, &old, &mut side.values())?;
                }
            }
        }
        let mut cat = engine.catalog.lock().unwrap();
        if meta.enabled { cat.check_broker_guid(db, meta.guid)?; }
        persist_broker(engine, tid, &mut cat, db, meta)
    })?;
    engine.broker_wake.send_modify(|count| *count = count.wrapping_add(1));
    Ok(true)
}

pub(super) fn activation_view(engine: &Engine, session: &SessionState, view: &str) -> Option<ResultSet> {
    let tasks = view.eq_ignore_ascii_case("dm_broker_activated_tasks");
    let connections = view.eq_ignore_ascii_case("dm_broker_connections");
    if !tasks && !connections && !view.eq_ignore_ascii_case("dm_broker_queue_monitors") { return None; }
    let can_see = sec::sees_all_sessions(engine, session) || engine.auth.has_server_permission(&sec::caller(engine, session), Permission::ViewServerPerformanceState);
    let runtime = engine.broker_runtime.lock().unwrap();
    let (definitions, rows): (&[(&str, SqlType)], Vec<Vec<SqlValue>>) = if connections {
        (&[("connection_id", SqlType::UniqueIdentifier), ("state", SqlType::SmallInt), ("state_desc", SqlType::NVarChar { max: Some(60) }),
            ("connect_time", SqlType::DateTime), ("authentication_method", SqlType::NVarChar { max: Some(128) }), ("is_accept", SqlType::Bit)],
            runtime.connections.iter().filter(|_| can_see).map(|(id, (inbound, time))| vec![SqlValue::Guid(*id.as_bytes()), SqlValue::I16(4),
                SqlValue::String("LOGGED_IN".into()), SqlValue::DateTime(*time), SqlValue::String("CERTIFICATE".into()), SqlValue::Bool(*inbound)]).collect())
    } else if tasks {
        (&[("spid", SqlType::Int), ("database_id", SqlType::SmallInt), ("queue_id", SqlType::Int),
            ("procedure_name", SqlType::NVarChar { max: Some(325) }), ("execute_as", SqlType::Int)],
         runtime.readers.iter().filter(|_| can_see).map(|(spid, reader)| vec![
             SqlValue::I32(i32::from(*spid)), SqlValue::I16(reader.database_id as i16), SqlValue::I32(reader.queue_id),
             SqlValue::String(reader.procedure.clone()), SqlValue::I32(reader.principal_id),
         ]).collect())
    } else {
        let snapshots = runtime.monitors.iter().map(|(key, monitor)| (key.clone(), monitor.ready, monitor.activated, monitor.last_empty,
            runtime.readers.values().any(|reader| reader.key == *key && reader.received),
            runtime.waiting.values().filter(|waiting| *waiting == key).count())).collect::<Vec<_>>();
        drop(runtime);
        let cat = engine.catalog.lock().unwrap();
        (&[("database_id", SqlType::Int), ("queue_id", SqlType::Int), ("state", SqlType::NVarChar { max: Some(32) }),
            ("last_empty_rowset_time", SqlType::DateTime), ("last_activated_time", SqlType::DateTime), ("tasks_waiting", SqlType::Int)],
         snapshots.into_iter().filter(|_| can_see).filter_map(|(key, ready, activated, empty, receiving, waiting)| {
             let table = cat.find_table_by_storage_key(&key)?;
             let database = cat.get_database(&table.database)?;
             let state = if receiving { "RECEIVES_OCCURRING" } else if ready { "NOTIFIED" } else { "INACTIVE" };
             Some(vec![SqlValue::I32(database.database_id), SqlValue::I32(table.object_id), SqlValue::String(state.into()),
                 empty.map_or(SqlValue::Null, SqlValue::DateTime), activated.map_or(SqlValue::Null, SqlValue::DateTime), SqlValue::I32(waiting as i32)])
         }).collect())
    };
    Some(ResultSet { columns: definitions.iter().map(|(name, ty)| TypedColumn { name: (*name).into(), sql_type: ty.clone(), nullable: true }).collect(), rows })
}

fn poison_queues(engine: &Engine, session: &mut SessionState) {
    let keys: Vec<_> = engine.broker_runtime.lock().unwrap().poison.iter().filter(|(_, count)| **count >= 5)
        .map(|(key, _)| key.clone()).collect();
    for key in keys {
        let result = with_dml_txn(engine, session, |tid, session| {
            let table = engine.catalog.lock().unwrap().find_table_by_storage_key(&key).cloned();
            let Some(table) = table else { return Ok(false) };
            let names = [broker_ddl_name(&table.database), (table.database.clone(), table.schema.clone(), table.name.clone())];
            let _locks = lock_objects(engine, session, &names, |_| vec![key.clone()])?;
            let mut cat = engine.catalog.lock().unwrap();
            let Some(mut table) = cat.find_table_by_storage_key(&key).cloned() else { return Ok(false) };
            let Some(queue) = table.queue.as_mut().filter(|opts| opts.enabled && opts.poison_message_handling) else { return Ok(false) };
            if engine.broker_runtime.lock().unwrap().poison.get(&key).is_none_or(|count| *count < 5) { return Ok(false); }
            queue.enabled = false;
            record_snapshot(engine, tid, cat.ddl_capture(&table.database, &table.schema, &table.name), None, &cat)?;
            cat.replace_table(table)?;
            Ok(true)
        });
        match result {
            Ok(disabled) => {
                engine.broker_runtime.lock().unwrap().poison.remove(&key);
                if disabled { tracing::warn!(queue = %key, "Fila do Service Broker desativada após cinco rollbacks"); }
            }
            Err(CasError::Sql { number: 1222 | STALE_TABLE, .. }) => {}
            Err(error) => tracing::warn!(queue = %key, %error, "Falha ao desativar fila do Service Broker"),
        }
    }
}

fn pending_for(engine: &Engine, session: &SessionState, key: &str, handle: Guid) -> CasResult<Vec<StoredRow>> {
    let mut rows = transport::physical_transmission(engine, key, handle)?;
    rows.sort_unstable_by_key(|(_, _, row)| row.get(6).and_then(|value| value.to_i64().ok()).unwrap_or_default());
    ensure_not_interrupted(engine, session)?;
    Ok(rows)
}

fn pending_reason(engine: &Engine, session: &SessionState, key: &str, handle: Guid) -> CasResult<Option<String>> {
    Ok(confirmed(engine, session, key)?.into_iter().filter(|row| row.first() == Some(&SqlValue::Guid(handle)))
        .max_by_key(|row| row.get(6).and_then(|value| value.to_i64().ok()).unwrap_or_default())
        .and_then(|row| row.get(11).map(SqlValue::to_string_repr)))
}

pub(super) fn transmission_status(engine: &Engine, session: &SessionState, handle: &SqlValue) -> CasResult<SqlValue> {
    reject_cluster()?;
    let handle = as_guid(&cassql_types::cast(handle, &SqlType::UniqueIdentifier)?);
    let key = engine.catalog.lock().unwrap().get_internal_table(&session.current_db, TRANSMISSION).map(|table| table.storage_key.clone());
    if let (Some(handle), Some(key)) = (handle, key) {
        if let Some(reason) = pending_reason(engine, session, &key, handle)? {
            let allowed = database_owner(engine, session, &session.current_db) || {
                let meta = broker_database_metadata(engine, &session.current_db)?;
                let side = endpoint_by_handle(engine, session, &meta.endpoints, handle)?;
                side.and_then(|side| service_by_id(&meta, side.service).ok())
                    .and_then(|service| service_queue(engine, &session.current_db, service).ok())
                    .is_some_and(|queue| check_receive_permission(engine, session, &queue).is_ok())
            };
            if allowed { return Ok(SqlValue::String(reason)); }
        }
    }
    Ok(SqlValue::String(String::new()))
}

#[allow(clippy::too_many_arguments)]
fn system_to_local(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, state: &BrokerDatabase, side: &Endpoint,
    service: &BrokerServiceMeta, message: &Message<'_>) -> CasResult<()> {
    let queue = service_queue(engine, db, service)?;
    if state.meta.enabled && queue_enabled_for_delivery(&queue) {
        lock_queue(engine, session, tid, &queue)?;
        return enqueue(engine, tid, &queue, side, service, message);
    }
    let mut local = side.clone();
    local.remote_service.clone_from(&service.name);
    local.remote_broker = None;
    defer_message(engine, tid, state, &local, service, message, "A fila local ou o Service Broker está desligado.")
}

fn clean_endpoint(engine: &Engine, session: &SessionState, tid: TxnId, state: &BrokerDatabase, side: &Endpoint, row: StoredRow) -> CasResult<()> {
    if let Ok(service) = service_by_id(state, side.service) {
        let queue = service_queue(engine, &session.current_db, service)?;
        lock_queue(engine, session, tid, &queue)?;
        delete_messages(engine, session, tid, &queue.storage_key, side.handle, QUEUE_HANDLE, 2)?;
    }
    let (rid, before, old) = row;
    delete_indexed_row(engine, tid, &state.endpoints, rid, before, &old)
}

fn clean_orphan_messages(engine: &Engine, session: &mut SessionState, db: &str, sides: &[Endpoint], stopped: &impl Fn() -> bool) -> CasResult<bool> {
    let queues = engine.catalog.lock().unwrap().all_tables_in_db(db).filter(|table| table.queue.is_some()).cloned().collect::<Vec<_>>();
    let handles: HashSet<_> = sides.iter().map(|side| side.handle).collect();
    let mut retry = false;
    for queue in queues {
        if stopped() { return Ok(true); }
        // Inclui mensagens retidas e procura chaves sem endpoint: o índice de prontas não cobre este conjunto.
        let rows = confirmed(engine, session, &queue.storage_key)?;
        let orphans: BTreeSet<_> = rows.iter().filter_map(|row| Some((as_guid(row.get(QUEUE_HANDLE)?)?, as_guid(row.get(QUEUE_GROUP)?)?)))
            .filter(|(handle, _)| !handles.contains(handle)).collect();
        for (handle, group) in orphans {
            if stopped() { return Ok(true); }
            let result = with_dml_txn(engine, session, |tid, session| {
                let state = broker_database(engine, session, tid, db)?;
                lock_wait(engine, session, tid, group_resource(db, group), LockMode::Exclusive)?;
                lock_wait(engine, session, tid, route_resource(db, handle), LockMode::Exclusive)?;
                if endpoint_by_handle(engine, session, &state.endpoints, handle)?.is_some() { return Ok(()); }
                lock_queue(engine, session, tid, &queue)?;
                delete_messages(engine, session, tid, &queue.storage_key, handle, QUEUE_HANDLE, 2)
            });
            match result {
                Ok(()) => {}
                Err(CasError::Sql { number: 1222 | STALE_TABLE, .. }) => retry = true,
                Err(error) => { retry = true; tracing::warn!(queue = %queue.name, %error, "Falha ao limpar mensagem sem conversa"); }
            }
        }
    }
    Ok(retry)
}

fn maintain_endpoint(engine: &Engine, session: &mut SessionState, db: &str, handle: Guid) -> CasResult<bool> {
    with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, db)?;
        let (mut side, row) = match lock_endpoint(engine, session, tid, db, &state, handle) {
            Ok(found) => found,
            Err(CasError::Sql { number: 8426, .. }) => return Ok(false),
            Err(error) => return Err(error),
        };
        let now = utc_ticks();
        let mut pending = pending_for(engine, session, &state.transmission, handle)?;
        let closed = !selectable_endpoint(&side);
        let past_lifetime = ticks(&side.lifetime).is_some_and(|when| when <= now);
        let expired = side.active() && past_lifetime;
        if closed {
            lock_wait(engine, session, tid, route_resource(db, side.handle), LockMode::Exclusive)?;
            if let Ok(service) = service_by_id(&state, side.service) {
                let queue = service_queue(engine, db, service)?;
                lock_queue(engine, session, tid, &queue)?;
                delete_messages(engine, session, tid, &queue.storage_key, side.handle, QUEUE_HANDLE, 2)?;
            }
            if past_lifetime {
                for (rid, before, values) in pending.drain(..) {
                    delete_indexed_row(engine, tid, &state.transmission, rid, before, &values)?;
                }
            }
        }
        if closed && pending.is_empty() {
            let peer = dialog_peer(engine, session, &state, &side)?;
            if peer.is_none_or(|peer| !selectable_endpoint(&peer)) {
                clean_endpoint(engine, session, tid, &state, &side, row)?;
                return Ok(false);
            }
        }
        let Ok(service) = service_by_id(&state, side.service) else {
            if closed { clean_endpoint(engine, session, tid, &state, &side, row)?; }
            return Ok(false);
        };
        let mut changed = false;
        if expired || (side.active() && ticks(&side.timer).is_some_and(|when| when <= now)) {
            let contract = contract_by_id(&state, side.contract)?;
            let kind = system_message(if expired { BROKER_ERROR } else { BROKER_DIALOG_TIMER });
            if expired {
                for (rid, before, row) in pending.drain(..) { delete_indexed_row(engine, tid, &state.transmission, rid, before, &row)?; }
            }
            let sequence = if expired { ERROR_SEQUENCE } else { TIMER_SEQUENCE };
            let body = if expired { error_body(-8489, "O prazo da conversa expirou.") } else { SqlValue::Null };
            system_to_local(engine, session, tid, db, &state, &side, service, &Message { kind: &kind, contract: &contract, body, sequence })?;
            side.timer = SqlValue::Null;
            if expired { side.state = "ER".into(); }
            changed = true;
        }
        let mut retry = false;
        for (rid, before, old) in pending {
            let sequence = old[6].to_i64()?;
            let kind = message_type(&state.meta, &old[7].to_string_repr()).ok_or_else(|| error(8428, "Tipo da mensagem pendente não encontrado."))?;
            let contract = contract_by_id(&state, side.contract)?;
            let message = Message { kind: &kind, contract: &contract, body: old[10].clone(), sequence };
            let reason = if sequence < 0 {
                let queue = service_queue(engine, db, service)?;
                if state.meta.enabled && queue_enabled_for_delivery(&queue) {
                    lock_queue(engine, session, tid, &queue)?;
                    enqueue(engine, tid, &queue, &side, service, &message)?;
                    None
                } else { Some("A fila local ou o Service Broker está desligado.") }
            } else if side.state == "ER" {
                None
            } else if side.remote_transport {
                // A emissão em rede só usa o outbox confirmado, fora da transação de manutenção.
                retry = true;
                break;
            } else {
                let previous = (side.state.clone(), side.remote_broker, side.remote_transport, side.destination_bound);
                let reason = try_deliver(engine, session, tid, db, &state, &mut side, service, &message)?;
                changed |= previous != (side.state.clone(), side.remote_broker, side.remote_transport, side.destination_bound);
                reason
            };
            if let Some(reason) = reason {
                let reason = SqlValue::String(reason.into());
                for (rid, before, old) in pending_for(engine, session, &state.transmission, handle)? {
                    if old[11] == reason { continue; }
                    let mut values = old.clone();
                    values[11] = reason.clone();
                    update_indexed_row(engine, tid, &state.transmission, rid, &before, &old, &mut values)?;
                }
                retry = true;
                break;
            }
            delete_indexed_row(engine, tid, &state.transmission, rid, before, &old)?;
        }
        if changed { store_endpoint(engine, tid, &state.endpoints, row, &side)?; }
        Ok(retry)
    })
}

fn maintain_database(engine: &Engine, session: &mut SessionState, db: &str, stopped: &impl Fn() -> bool) -> CasResult<()> {
    let state = broker_database_metadata(engine, db)?;
    match transport::clean_receipts(engine, session, db, utc_ticks()) {
        Ok(()) | Err(CasError::Sql { number: 1222 | STALE_TABLE, .. }) => {}
        Err(error) => tracing::warn!(database = %db, %error, "Falha na limpeza de recibos do Service Broker"),
    }
    let version = |cat: &CatalogManager, key: &str| cat.storage_ref().table_version(key);
    let (ep_version, tx_version) = {
        let cat = engine.catalog.lock().unwrap();
        (version(&cat, &state.endpoints), version(&cat, &state.transmission))
    };
    let now = utc_ticks();
    let visibility = {
        let runtime = engine.broker_runtime.lock().unwrap();
        if runtime.sweeps.get(&state.endpoints).is_some_and(|last| last.endpoints == ep_version
            && last.transmission == tx_version && last.visibility == runtime.visibility && last.next > now) { return Ok(()); }
        runtime.visibility
    };
    let sides = endpoints(engine, session, &state.endpoints)?;
    let pending: BTreeSet<_> = confirmed(engine, session, &state.transmission)?.iter().filter_map(|row| row.first().and_then(as_guid)).collect();
    let by_handle: HashMap<_, _> = sides.iter().map(|side| (side.handle, side)).collect();
    let mut next = i64::MAX;
    let mut retry = clean_orphan_messages(engine, session, db, &sides, stopped)?;
    for side in &sides {
        if stopped() { return Ok(()); }
        let deadline = if side.active() { [ticks(&side.lifetime), ticks(&side.timer)].into_iter().flatten().min().unwrap_or(i64::MAX) } else { i64::MAX };
        let clean = !selectable_endpoint(side) && by_handle.get(&side.peer).is_none_or(|peer| !selectable_endpoint(peer));
        if deadline <= now || pending.contains(&side.handle) || clean || !selectable_endpoint(side) {
            match maintain_endpoint(engine, session, db, side.handle) {
                Ok(again) => retry |= again,
                Err(CasError::Sql { number: 1222 | STALE_TABLE, .. }) => retry = true,
                Err(error) => { retry = true; tracing::warn!(database = %db, conversation = %Uuid::from_bytes(side.handle), %error, "Falha na manutenção de conversa"); }
            }
        } else { next = next.min(deadline); }
    }
    for handle in pending.iter().filter(|handle| !by_handle.contains_key(*handle)) {
        if stopped() { return Ok(()); }
        let result = with_dml_txn(engine, session, |tid, session| {
            let state = broker_database(engine, session, tid, db)?;
            if endpoint_by_handle(engine, session, &state.endpoints, *handle)?.is_some() { return Ok(()); }
            delete_messages(engine, session, tid, &state.transmission, *handle, 0, 6)
        });
        if let Err(error) = result {
            retry = true;
            if !matches!(error, CasError::Sql { number: 1222 | STALE_TABLE, .. }) {
                tracing::warn!(database = %db, %error, "Falha ao limpar transmissão sem conversa");
            }
        }
    }
    if retry { next = next.min(now + 10_000_000); }
    engine.broker_runtime.lock().unwrap().sweeps.insert(state.endpoints, Sweep { endpoints: ep_version, transmission: tx_version, visibility, next });
    Ok(())
}

/// Uma passada em modo standalone. Travas disputadas ficam para a próxima volta.
pub fn tick(engine: &Engine) { tick_until(engine, || false); }

pub fn tick_until(engine: &Engine, stopped: impl Fn() -> bool) {
    if reject_cluster().is_err() { return; }
    let databases: Vec<_> = {
        let cat = engine.catalog.lock().unwrap();
        cat.list_databases().into_iter().filter(|db| !db.is_read_only && db.state == DatabaseState::Online
            && cat.get_internal_table(&db.name, ENDPOINTS).is_some()).map(|db| db.name).collect()
    };
    if databases.is_empty() && engine.broker_runtime.lock().unwrap().poison.is_empty() { return; }
    let mut session = engine.new_session();
    session.lock_timeout = 0;
    session.app_name = "casSQL Service Broker".into();
    poison_queues(engine, &mut session);
    for db in databases {
        if stopped() { break; }
        session.current_db.clone_from(&db);
        if let Err(error) = maintain_database(engine, &mut session, &db, &stopped) {
            tracing::warn!(database = %db, %error, "Falha na manutenção do Service Broker");
        }
    }
    engine.close_session(&mut session);
}

#[allow(clippy::type_complexity)]
pub(super) fn conversation_view(engine: &Engine, session: &SessionState, db: &str, view: &str) -> CasResult<Option<(Vec<String>, Vec<Vec<SqlValue>>)>> {
    let table = match view {
        "conversation_groups" | "conversation_endpoints" => ENDPOINTS,
        "transmission_queue" => TRANSMISSION,
        _ => return Ok(None),
    };
    let (key, services) = {
        let cat = engine.catalog.lock().unwrap();
        let key = cat.get_internal_table(db, table).map(|table| table.storage_key.clone());
        let services = cat.get_database(db).and_then(|database| database.broker.as_ref()).map(|broker| broker.services.clone()).unwrap_or_default();
        (key, services)
    };
    let mut rows = key.map(|key| confirmed(engine, session, &key)).transpose()?.unwrap_or_default();
    if !database_owner(engine, session, db) {
        let visible: BTreeSet<_> = services.iter().filter(|service| {
            service_queue(engine, db, service).is_ok_and(|queue| check_receive_permission(engine, session, &queue).is_ok())
        }).map(|service| service.id).collect();
        if table == TRANSMISSION {
            rows.retain(|row| services.iter().any(|service| visible.contains(&service.id) && row.get(3) == Some(&SqlValue::String(service.name.clone()))));
        } else {
            // Os dois lados são necessários para calcular o estado, mesmo quando só um é visível.
            let handles: BTreeSet<_> = rows.iter().filter(|row| row.get(4).and_then(|value| value.to_i64().ok()).is_some_and(|id| visible.contains(&(id as i32))))
                .filter_map(|row| row.first().and_then(as_guid)).collect();
            let (names, mut output) = cassql_catalog::system_views::broker_conversation_view(view, rows);
            if view == "conversation_endpoints" {
                output.retain(|row| row.first().and_then(as_guid).is_some_and(|handle| handles.contains(&handle)));
            } else {
                output.retain(|row| row.get(1).and_then(|value| value.to_i64().ok()).is_some_and(|id| visible.contains(&(id as i32))));
            }
            return Ok(Some((names, output)));
        }
    }
    Ok(Some(cassql_catalog::system_views::broker_conversation_view(view, rows)))
}

pub(super) fn view_column_type(view: &str, column: &str) -> Option<SqlType> {
    let ty = match (view.to_ascii_lowercase().as_str(), column) {
        ("conversation_endpoints" | "conversation_groups" | "transmission_queue", "conversation_handle" | "conversation_id" | "conversation_group_id"
            | "outbound_session_key_identifier" | "inbound_session_key_identifier") => SqlType::UniqueIdentifier,
        ("conversation_endpoints", "state") => SqlType::Char { len: 2 },
        ("conversation_endpoints", "is_initiator") | ("conversation_endpoints" | "transmission_queue", "priority") => SqlType::TinyInt,
        ("conversation_endpoints" | "transmission_queue" | "routes", "lifetime" | "dialog_timer" | "security_timestamp" | "enqueue_time") => SqlType::DateTime,
        ("routes", "remote_service_name" | "address" | "mirror_address") | ("remote_service_bindings", "remote_service_name") => SqlType::NVarChar { max: Some(256) },
        ("routes", "broker_instance") => SqlType::NVarChar { max: Some(128) },
        ("remote_service_bindings", "is_anonymous_on") => SqlType::Bit,
        ("conversation_endpoints" | "transmission_queue", "message_sequence_number" | "send_sequence" | "end_dialog_sequence" | "receive_sequence" | "system_sequence"
            | "first_out_of_order_sequence" | "last_out_of_order_sequence") => SqlType::BigInt,
        ("conversation_endpoints", "last_send_tran_id") => SqlType::Binary { len: 6 },
        ("transmission_queue", "message_body") => SqlType::VarBinary { max: None },
        ("service_queues", "max_readers") => SqlType::SmallInt,
        ("service_queues", "activation_procedure") => SqlType::NVarChar { max: Some(776) },
        _ => return None,
    };
    Some(ty)
}

pub(super) fn function_error() -> CasError {
    error(443, "Comandos do Service Broker não são permitidos em funções.")
}

pub(super) fn check_function_body(body: &[Statement]) -> CasResult<()> {
    for statement in body {
        match statement {
            Statement::Broker(_) => return Err(function_error()),
            Statement::Block(body) => check_function_body(body)?,
            Statement::TryCatch { try_body, catch_body } => {
                check_function_body(try_body)?;
                check_function_body(catch_body)?;
            }
            Statement::If { then_branch, else_branch, .. } => {
                check_function_body(std::slice::from_ref(then_branch.as_ref()))?;
                if let Some(branch) = else_branch { check_function_body(std::slice::from_ref(branch.as_ref()))?; }
            }
            Statement::While { body, .. } => check_function_body(std::slice::from_ref(body.as_ref()))?,
            _ => {}
        }
    }
    Ok(())
}

struct ReceiveQueue {
    address: (String, String, String),
    queue: TableMeta,
}

impl ReceiveQueue {
    fn open(engine: &Engine, session: &SessionState, name: &ObjectName) -> CasResult<Self> {
        let address = queue_address(engine, session, name)?;
        let queue = Self::lookup(engine, &address)?;
        check_receive_permission(engine, session, &queue)?;
        Ok(Self { address, queue })
    }

    fn lookup(engine: &Engine, (db, schema, name): &(String, String, String)) -> CasResult<TableMeta> {
        let cat = engine.catalog.lock().unwrap();
        let table = queue_table(&cat, db, schema, name)?;
        if table.queue.as_ref().is_some_and(|queue| !queue.enabled) {
            return Err(error(9617, format!("A fila '{schema}.{name}' está desativada.")));
        }
        Ok(table.clone())
    }

    fn check(&self, engine: &Engine, session: &SessionState) -> CasResult<u64> {
        let queue = Self::lookup(engine, &self.address)?;
        if queue.storage_key != self.queue.storage_key {
            return Err(error(208, format!("A fila '{}.{}' foi substituída durante a espera.", queue.schema, queue.name)));
        }
        check_receive_permission(engine, session, &queue)?;
        check_writable(engine, session, &queue.database)?;
        Ok(engine.catalog.lock().unwrap().storage_ref().table_version(&queue.storage_key))
    }
}

#[derive(Clone, Copy)]
enum ReadyFilter { All, Conversation(Guid), Group(Guid) }

impl ReadyFilter {
    fn select(self, group: Guid, handle: Guid) -> bool {
        match self { Self::All => true, Self::Conversation(found) => found == handle, Self::Group(found) => found == group }
    }

    fn check(self, queue: &TableMeta, state: Option<&BrokerDatabase>, sides: &[Endpoint]) -> CasResult<()> {
        if matches!(self, Self::All) { return Ok(()); }
        let valid = state.is_some_and(|state| sides.iter().any(|side| self.select(side.group, side.handle)
            && state.meta.services.iter().any(|service| service.id == side.service && service.queue_id == queue.object_id)));
        if valid { return Ok(()); }
        match self {
            Self::Conversation(handle) => Err(conversation_missing(handle)),
            Self::Group(group) => Err(error(8436, format!("Grupo '{}' não encontrado nesta fila.", Uuid::from_bytes(group)))),
            Self::All => unreachable!(),
        }
    }
}

type MessageRank = (std::cmp::Reverse<i8>, i64);

#[derive(Clone, Copy, PartialEq, Eq)]
struct ReadyMessage {
    group: Guid,
    handle: Guid,
    sequence: i64,
    order: i64,
    priority: i8,
}

impl ReadyMessage {
    fn decode(row: &[SqlValue]) -> Option<Self> {
        match row {
            [SqlValue::I8(READY), SqlValue::I8(priority), SqlValue::I64(order), SqlValue::Guid(group), SqlValue::Guid(handle), SqlValue::I64(sequence), ..] =>
                Some(Self { group: *group, handle: *handle, sequence: *sequence, order: *order, priority: *priority }),
            _ => None,
        }
    }

    fn rank(self) -> MessageRank { (std::cmp::Reverse(self.priority), self.order) }
}

#[derive(Default)]
struct QueueIndex {
    physical: HashSet<RowId>,
    by_rid: BTreeMap<RowId, ReadyMessage>,
    groups: BTreeSet<(Guid, MessageRank, RowId)>,
    handles: BTreeSet<(Guid, Guid, MessageRank, RowId)>,
    group_heads: BTreeSet<(MessageRank, Guid)>,
    enqueue_order: BTreeSet<(Guid, Guid, i64, MessageRank, RowId)>,
}

const FIRST_RANK: MessageRank = (std::cmp::Reverse(i8::MAX), i64::MIN);
const FIRST_ROW: RowId = RowId::new(0, 0);

impl QueueIndex {
    fn group_rows(&self, group: Guid) -> impl Iterator<Item = (MessageRank, RowId)> + '_ {
        self.groups.range((group, FIRST_RANK, FIRST_ROW)..).take_while(move |row| row.0 == group).map(|&(_, rank, rid)| (rank, rid))
    }

    fn handle_rows(&self, group: Guid, handle: Guid) -> impl Iterator<Item = (MessageRank, RowId)> + '_ {
        self.handles.range((group, handle, FIRST_RANK, FIRST_ROW)..)
            .take_while(move |row| (row.0, row.1) == (group, handle)).map(|&(_, _, rank, rid)| (rank, rid))
    }

    fn remove_head(&mut self, group: Guid) {
        let first = self.group_rows(group).next();
        if let Some((rank, _)) = first { self.group_heads.remove(&(rank, group)); }
    }

    fn add_head(&mut self, group: Guid) {
        let first = self.group_rows(group).next();
        if let Some((rank, _)) = first { self.group_heads.insert((rank, group)); }
    }
}

impl cassql_storage::HeapIndex for QueueIndex {
    fn insert(&mut self, rid: RowId, values: &[SqlValue]) -> bool {
        self.physical.insert(rid);
        let Some(message) = ReadyMessage::decode(values) else { return true };
        let rank = message.rank();
        self.remove_head(message.group);
        self.by_rid.insert(rid, message);
        self.groups.insert((message.group, rank, rid));
        self.handles.insert((message.group, message.handle, rank, rid));
        self.enqueue_order.insert((message.group, message.handle, message.order, rank, rid));
        self.add_head(message.group);
        true
    }

    fn remove(&mut self, rid: RowId) {
        self.physical.remove(&rid);
        let Some(message) = self.by_rid.remove(&rid) else { return };
        let rank = message.rank();
        self.remove_head(message.group);
        self.groups.remove(&(message.group, rank, rid));
        self.handles.remove(&(message.group, message.handle, rank, rid));
        self.enqueue_order.remove(&(message.group, message.handle, message.order, rank, rid));
        self.add_head(message.group);
    }
}

struct ReadyView<'a> {
    storage: &'a cassql_storage::StorageManager,
    index: &'a QueueIndex,
    pending: PendingRows,
    old: BTreeMap<Guid, Vec<ReadyMessage>>,
    old_keys: HashSet<(Guid, Guid, i64, i64)>,
    endpoints: EndpointView<'a>,
}

struct EndpointView<'a> {
    index: &'a EndpointIndex,
    pending: PendingRows,
    old: Vec<Endpoint>,
    active_old: HashSet<(Guid, Guid)>,
}

impl EndpointView<'_> {
    fn active(&self, group: Guid, handle: Guid) -> bool {
        EndpointKey::Handle(handle).rows(self.index).any(|rid| !self.pending.before.contains_key(&rid)
            && self.index.keys[&rid] == (handle, group, true))
            || self.active_old.contains(&(group, handle))
    }

    fn members(&self, group: Guid, filter: ReadyFilter) -> impl Iterator<Item = Guid> + '_ {
        let key = match filter { ReadyFilter::Conversation(handle) => EndpointKey::Handle(handle), _ => EndpointKey::Group(group) };
        key.rows(self.index).filter_map(move |rid| {
            let (handle, actual_group, active) = self.index.keys[&rid];
            (actual_group == group && active && !self.pending.before.contains_key(&rid)).then_some(handle)
        }).chain(self.old.iter().filter_map(move |side| {
            (side.group == group && selectable_endpoint(side) && filter.select(group, side.handle)).then_some(side.handle)
        }))
    }
}

impl ReadyView<'_> {
    fn visible(&self, rid: RowId) -> bool { !self.pending.before.contains_key(&rid) }

    fn group_rank(&self, group: Guid, filter: ReadyFilter) -> Option<MessageRank> {
        let first_in = |handle| self.index.handle_rows(group, handle).find(|&(_, rid)| self.visible(rid)).map(|(rank, _)| rank);
        let physical = match self.index.group_rows(group).next() {
            Some((rank, rid)) if self.visible(rid) && filter.select(group, self.index.by_rid[&rid].handle)
                && self.endpoints.active(group, self.index.by_rid[&rid].handle) => Some(rank),
            _ => match filter {
                ReadyFilter::Conversation(handle) => self.endpoints.active(group, handle).then(|| first_in(handle)).flatten(),
                _ => self.endpoints.members(group, filter).filter_map(first_in).min(),
            },
        };
        physical.into_iter().chain(self.old.get(&group).into_iter().flatten().filter(|row| filter.select(row.group, row.handle)
            && self.endpoints.active(row.group, row.handle)).map(|row| row.rank())).min()
    }

    fn candidates(&self, filter: ReadyFilter, mut visit: impl FnMut(Guid) -> CasResult<bool>) -> CasResult<()> {
        if let ReadyFilter::Group(group) = filter {
            if self.group_rank(group, filter).is_some() { visit(group)?; }
            return Ok(());
        }
        if let ReadyFilter::Conversation(handle) = filter {
            let mut groups = EndpointKey::Handle(handle).rows(self.endpoints.index).filter(|rid| !self.endpoints.pending.before.contains_key(rid))
                .map(|rid| self.endpoints.index.keys[&rid].1).chain(self.endpoints.old.iter().filter(|side| side.handle == handle).map(|side| side.group))
                .filter_map(|group| Some((self.group_rank(group, filter)?, group))).collect::<BTreeSet<_>>();
            while let Some((_, group)) = groups.pop_first() {
                if visit(group)? { break; }
            }
            return Ok(());
        }
        // Uma imagem anterior ou cabeça não elegível pode mudar o posto do grupo. Reinsira só esse grupo no ponto certo.
        let mut moved = self.old.keys().copied().collect::<BTreeSet<_>>();
        let mut reordered = moved.iter().filter_map(|&group| Some((self.group_rank(group, filter)?, group))).collect::<BTreeSet<_>>();
        let mut heads = self.index.group_heads.iter().peekable();
        loop {
            while heads.peek().is_some_and(|&&(_, group)| moved.contains(&group)) { heads.next(); }
            if reordered.first().is_some_and(|head| heads.peek().is_none_or(|next| head <= *next)) {
                let (_, group) = reordered.pop_first().expect("grupo reordenado");
                if visit(group)? { break; }
            } else if let Some(&(rank, group)) = heads.next() {
                let Some(actual) = self.group_rank(group, filter) else { continue };
                if actual == rank {
                    if visit(group)? { break; }
                } else {
                    moved.insert(group);
                    reordered.insert((actual, group));
                }
            } else { break; }
        }
        Ok(())
    }

    fn physical(&self, rid: RowId, row: ReadyMessage) -> bool {
        self.visible(rid) || self.old_keys.contains(&(row.group, row.handle, row.sequence, row.order))
    }

    fn rows(&self, group: Guid, filter: ReadyFilter, limit: usize) -> Vec<RowId> {
        let mut conversations = self.endpoints.members(group, filter).filter_map(|handle| {
            let rank = self.index.handle_rows(group, handle).find(|&(_, rid)| self.physical(rid, self.index.by_rid[&rid]))?.0;
            Some((rank, handle))
        }).collect::<BTreeSet<_>>();
        let mut rids = Vec::new();
        while let Some((_, handle)) = conversations.pop_first() {
            rids.extend(self.index.enqueue_order.range((group, handle, i64::MIN, FIRST_RANK, FIRST_ROW)..)
                .take_while(|row| (row.0, row.1) == (group, handle)).filter_map(|&(_, _, _, _, rid)| {
                    self.physical(rid, self.index.by_rid[&rid]).then_some(rid)
                }).take(limit - rids.len()));
            if rids.len() == limit { break; }
        }
        rids
    }
}

fn ready_view<'a>(engine: &Engine, session: &SessionState, storage: &'a mut cassql_storage::StorageManager, queue: &str,
    endpoints: &str) -> CasResult<Option<ReadyView<'a>>> {
    if storage.heap_index::<QueueIndex>(queue).is_none() || storage.heap_index::<EndpointIndex>(endpoints).is_none() { return Ok(None); }
    let (mut pending, mut endpoint_pending) = (PendingRows::default(), PendingRows::default());
    engine.txn.lock().unwrap().visit_other_table_undo(session.current_txn, &[queue, endpoints], |table, entry| {
        if table == queue { pending.record(entry); } else { endpoint_pending.record(entry); }
    });
    if pending.rewritten || endpoint_pending.rewritten { return Ok(None); }
    let index = storage.cached_heap_index::<QueueIndex>(queue).expect("índice da fila aberto");
    let endpoint_index = storage.cached_heap_index::<EndpointIndex>(endpoints).expect("índice de conversas aberto");
    let mut old: BTreeMap<Guid, Vec<ReadyMessage>> = BTreeMap::new();
    let mut old_keys = HashSet::new();
    for raw in pending.images(|rid| index.physical.contains(&rid)) {
        if let Some(row) = ReadyMessage::decode(&serde_json::from_slice::<Vec<SqlValue>>(raw)?) {
            old.entry(row.group).or_default().push(row);
            old_keys.insert((row.group, row.handle, row.sequence, row.order));
        }
    }
    let old_endpoints = endpoint_pending.images(|rid| endpoint_index.keys.contains_key(&rid))
        .map(|raw| Endpoint::decode(&serde_json::from_slice::<Vec<SqlValue>>(raw)?))
        .collect::<CasResult<Vec<_>>>()?;
    let active_old = old_endpoints.iter().filter(|side| selectable_endpoint(side)).map(|side| (side.group, side.handle)).collect();
    let endpoints = EndpointView { index: endpoint_index,
        pending: endpoint_pending, old: old_endpoints, active_old };
    Ok(Some(ReadyView { storage, index, pending, old, old_keys, endpoints }))
}

fn receive_state(engine: &Engine, db: &str) -> CasResult<Option<BrokerDatabase>> {
    match broker_database_metadata(engine, db) {
        Ok(state) => Ok(Some(state)),
        Err(CasError::Sql { number: 8442, .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

fn selectable_endpoint(side: &Endpoint) -> bool { !matches!(side.state.as_str(), "DO" | "EO") }

fn ready_group(engine: &Engine, session: &SessionState, tid: TxnId, queue: &TableMeta, filter: ReadyFilter, limit: usize) -> CasResult<Option<ReadyBatch>> {
    let db = &queue.database;
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let db_lock = database_resource(db);
    // Uma tentativa vazia não deixa o WAITFOR impedir ALTER/DROP com uma transação explícita aberta.
    let mut temporary = ProbeLocks { manager: &lm, tid, release: Vec::new() };
    if !temporary.try_lock(db_lock, LockMode::Shared)? { return Ok(None); }
    let table_lock = LockResource::Table(queue.storage_key.clone());
    if !temporary.try_lock(table_lock, LockMode::IntentExclusive)? { return Ok(None); }
    {
        let cat = engine.catalog.lock().unwrap();
        let current = queue_table(&cat, db, &queue.schema, &queue.name)?;
        if current.storage_key != queue.storage_key { return Err(error(208, "A fila foi substituída durante RECEIVE.")); }
        if current.queue.as_ref().is_some_and(|opts| !opts.enabled) { return Err(error(9617, "A fila está desativada.")); }
    }
    check_receive_permission(engine, session, queue)?;
    let state = receive_state(engine, db)?;
    if let Some(state) = &state {
        let key = match filter {
            ReadyFilter::Conversation(handle) => Some(EndpointKey::Handle(handle)),
            ReadyFilter::Group(group) => Some(EndpointKey::Group(group)),
            ReadyFilter::All => None,
        };
        if let Some(key) = key {
            filter.check(queue, Some(state), &key.confirmed(engine, session, &state.endpoints)?)?;
        }
        if limit == 0 { return Ok(None); }
        if let Some(found) = ready_group_indexed(engine, session, &temporary, queue, state, filter, limit)? {
            if found.is_some() { temporary.release.clear(); }
            return Ok(found);
        }
    }
    let found = ready_group_scan(engine, session, &temporary, queue, state.as_ref(), filter, limit)?;
    if found.is_some() { temporary.release.clear(); }
    Ok(found)
}

fn ready_group_indexed(engine: &Engine, session: &SessionState, locks: &ProbeLocks<'_>, queue: &TableMeta,
    state: &BrokerDatabase, filter: ReadyFilter, limit: usize) -> CasResult<Option<Option<ReadyBatch>>> {
    // A trava do catálogo congela heap e undo entre a seleção e a releitura. A trava do grupo nunca espera.
    let mut cat = engine.catalog.lock().unwrap();
    let storage = cat.storage();
    let Ok(Some(view)) = ready_view(engine, session, storage, &queue.storage_key, &state.endpoints) else { return Ok(None) };
    let mut selected = None;
    view.candidates(filter, |group| {
        ensure_not_interrupted(engine, session)?;
        let mut group_lock = ProbeLocks { manager: locks.manager, tid: locks.tid, release: Vec::new() };
        if !group_lock.try_lock(group_resource(&queue.database, group), LockMode::Exclusive)? { return Ok(false); }
        let rids = view.rows(group, filter, limit);
        if rids.is_empty() { return Ok(false); }
        selected = Some((group, group_lock, rids));
        Ok(true)
    })?;
    let Some((group, mut lock, rids)) = selected else { return Ok(Some(None)) };
    let mut rows = Vec::new();
    for rid in rids {
        let Ok(Some(raw)) = view.storage.get_row(rid) else { return Ok(None) };
        let Ok(values) = serde_json::from_slice::<Vec<SqlValue>>(&raw) else { return Ok(None) };
        if ReadyMessage::decode(&values).as_ref() != view.index.by_rid.get(&rid) { return Ok(None); }
        rows.push((rid, raw, values));
    }
    lock.release.clear();
    Ok(Some(Some((group, rows))))
}

type ReadyBatch = (Guid, Vec<StoredRow>);

// Preserva a espera por DDL e o erro de leitura do heap; também é a referência dos testes.
fn ready_group_scan(engine: &Engine, session: &SessionState, locks: &ProbeLocks<'_>, queue: &TableMeta,
    state: Option<&BrokerDatabase>, filter: ReadyFilter, limit: usize) -> CasResult<Option<ReadyBatch>> {
    let sides = state.map(|state| endpoints(engine, session, &state.endpoints)).transpose()?.unwrap_or_default();
    filter.check(queue, state, &sides)?;
    if limit == 0 { return Ok(None); }
    let Some(state) = state else { return Ok(None) };
    let active: HashSet<_> = sides.iter().filter(|side| selectable_endpoint(side)).map(|side| (side.handle, side.group)).collect();
    let messages: Vec<_> = confirmed(engine, session, &queue.storage_key)?.iter().filter_map(|row| ReadyMessage::decode(row))
        .filter(|row| active.contains(&(row.handle, row.group)) && filter.select(row.group, row.handle)).collect();
    let mut groups = BTreeMap::new();
    for row in &messages {
        let rank = (std::cmp::Reverse(row.priority), row.order);
        groups.entry(row.group).and_modify(|current| *current = std::cmp::min(*current, rank)).or_insert(rank);
    }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_unstable_by_key(|&(group, rank)| (rank, group));
    for (group, _) in groups {
        ensure_not_interrupted(engine, session)?;
        let mut group_lock = ProbeLocks { manager: locks.manager, tid: locks.tid, release: Vec::new() };
        if !group_lock.try_lock(group_resource(&queue.database, group), LockMode::Exclusive)? { continue; }
        let members: HashSet<_> = endpoints(engine, session, &state.endpoints)?.into_iter()
            .filter(|side| side.group == group && selectable_endpoint(side)).map(|side| side.handle).collect();
        let keys: HashSet<_> = messages.iter().filter(|row| row.group == group && members.contains(&row.handle))
            .map(|row| (row.handle, row.sequence, row.order)).collect();
        let mut rows = physical_rows(engine, &queue.storage_key, |row| ReadyMessage::decode(row).is_some_and(|row|
            row.group == group && keys.contains(&(row.handle, row.sequence, row.order))))?;
        if rows.is_empty() { continue; }
        let mut live_conversations = BTreeMap::new();
        for row in rows.iter().filter_map(|(_, _, values)| ReadyMessage::decode(values)) {
            let rank = (std::cmp::Reverse(row.priority), row.order);
            live_conversations.entry(row.handle).and_modify(|current| *current = std::cmp::min(*current, rank)).or_insert(rank);
        }
        rows.sort_unstable_by_key(|(_, _, values)| {
            let row = ReadyMessage::decode(values).expect("mensagem pronta");
            (live_conversations[&row.handle], row.order)
        });
        rows.truncate(limit);
        group_lock.release.clear();
        return Ok(Some((group, rows)));
    }
    Ok(None)
}

struct ProbeLocks<'a> {
    manager: &'a cassql_txn::LockManager,
    tid: TxnId,
    release: Vec<LockResource>,
}

impl ProbeLocks<'_> {
    fn try_lock(&mut self, resource: LockResource, mode: LockMode) -> CasResult<bool> {
        match self.manager.acquire(self.tid, resource.clone(), mode, 0) {
            Ok(_) => { self.release.push(resource); Ok(true) }
            Err(CasError::Sql { number: 1222, .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Drop for ProbeLocks<'_> {
    fn drop(&mut self) {
        for resource in self.release.iter().rev() { self.manager.release(self.tid, resource); }
    }
}

struct WaitRequest<'a> {
    engine: &'a Engine,
    session: i32,
    request: Option<u64>,
}

impl WaitRequest<'_> {
    fn set(&self, wait: bool) {
        if let Some(request) = self.request {
            self.engine.diag.update_request_wait(self.session, request, wait.then(|| "BROKER_RECEIVE_WAITFOR".into()), None);
        }
    }
}

impl Drop for WaitRequest<'_> {
    fn drop(&mut self) {
        self.set(false);
        self.engine.broker_runtime.lock().unwrap().waiting.remove(&(self.session as u16));
    }
}

fn wait_for<T>(engine: &Engine, session: &mut SessionState, queue: &ReceiveQueue, wait: Option<Option<Duration>>,
    mut attempt: impl FnMut(&mut SessionState) -> CasResult<Option<T>>) -> CasResult<Option<T>> {
    if cassql_core::det::is_active() {
        queue.check(engine, session)?;
        return attempt(session);
    }
    let deadline = wait.flatten().and_then(|timeout| Instant::now().checked_add(timeout));
    let mut next_scan = Instant::now();
    let mut previous = None;
    let spid = i32::from(session.session_id);
    let mut diagnostic = None;
    loop {
        ensure_not_interrupted(engine, session)?;
        let version = queue.check(engine, session)?;
        // O INSERT muda a versão antes do COMMIT: vencido o prazo, há uma última tentativa.
        let expired = deadline.is_some_and(|end| Instant::now() >= end);
        if expired || previous != Some(version) || Instant::now() >= next_scan {
            if let Some(value) = attempt(session)? { return Ok(Some(value)); }
            previous = Some(version);
            next_scan = Instant::now() + Duration::from_secs(1);
        }
        if wait.is_none() || expired { return Ok(None); }
        if diagnostic.is_none() {
            let request = engine.diag.list_requests().into_iter().filter(|request| request.session_id == spid).map(|request| request.request_id).max();
            engine.broker_runtime.lock().unwrap().waiting.insert(session.session_id, queue.queue.storage_key.clone());
            let guard = WaitRequest { engine, session: spid, request };
            guard.set(true);
            diagnostic = Some(guard);
        }
        let slice = Duration::from_millis(50);
        crate::change_set::sleep(deadline.map_or(slice, |end| slice.min(end.saturating_duration_since(Instant::now()))));
    }
}

fn queue_columns_for_result(queue: &TableMeta) -> (Vec<TypedColumn>, Vec<ColumnBinding>) {
    let typed = queue.columns.iter().map(|column| TypedColumn {
        name: column.name.clone(), sql_type: parse_sql_type_str(&column.type_name), nullable: column.nullable,
    }).collect();
    let bindings = queue.columns.iter().map(|column| ColumnBinding {
        table_alias: Some(queue.name.clone()), column_name: column.name.clone(), unicode: crate::eval::unicode_type(&column.type_name), exact: crate::eval::exact_type(&column.type_name), clr_type: None,
    }).collect();
    (typed, bindings)
}

enum Projection<'a> { Column(usize), Expression(&'a Expr) }

fn receive_projection<'a>(engine: &Engine, session: &SessionState, queue: &TableMeta, items: &'a [SelectItem],
    typed: &[TypedColumn], bindings: &[ColumnBinding]) -> CasResult<(Vec<TypedColumn>, Vec<Projection<'a>>)> {
    let mut columns = Vec::new();
    let mut projection = Vec::new();
    for item in items {
        let (expression, alias) = match item {
            SelectItem::Wildcard => {
                columns.extend_from_slice(typed);
                projection.extend((0..typed.len()).map(Projection::Column));
                continue;
            }
            SelectItem::QualifiedWildcard(parts) => {
                if !parts.last().is_some_and(|name| name.eq_ignore_ascii_case(&queue.name)) {
                    return Err(error(4104, format!("A expressão '{}.*' não identifica a fila.", parts.join("."))));
                }
                columns.extend_from_slice(typed);
                projection.extend((0..typed.len()).map(Projection::Column));
                continue;
            }
            SelectItem::Expr { expr, alias } => (expr, alias.clone()),
            SelectItem::VarAssign { expr, variable, .. } => {
                variable_type(session, variable)?;
                (expr, Some(variable.clone()))
            }
        };
        sec::check_expr_subqueries(engine, session, expression)?;
        let sql_type = query::infer_known_col_type(expression, bindings, typed).or_else(|| match expression {
            Expr::Variable(name) => procedural::exact_var_type(&session.variables, name),
            _ => None,
        });
        if sql_type.is_none() && matches!(expression, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
            return Err(error(207, format!("Coluna de fila inválida: '{}'.", query::infer_expr_column_name(expression))));
        }
        columns.push(TypedColumn { name: alias.unwrap_or_else(|| query::infer_expr_column_name(expression)),
            sql_type: sql_type.unwrap_or(SqlType::NVarChar { max: None }), nullable: true });
        projection.push(Projection::Expression(expression));
    }
    Ok((columns, projection))
}

fn store_received(engine: &Engine, session: &mut SessionState, table: &str, rows: &[Vec<SqlValue>]) -> CasResult<()> {
    let (meta, mut staged) = session.temp_tables.get(table).cloned().ok_or_else(|| error(1087, format!("Declare a variável de tabela '{table}'.")))?;
    for row in rows {
        let values = row.iter().cloned().map(Some).collect::<Vec<_>>();
        let built = build_row_for_insert(engine, session, &meta, &[], &values, true, false)?;
        validate_temp_row(engine, session, &meta, &staged, &built)?;
        staged.push(built);
    }
    session.temp_tables.insert(table.into(), (meta, staged));
    Ok(())
}

fn receive(engine: &Engine, session: &mut SessionState, command: &BrokerStmt, wait: Option<Option<Duration>>, out: &mut ExecResult) -> CasResult<()> {
    let BrokerStmt::Receive { top, columns, queue, into, filter } = command else { unreachable!() };
    let assigns = columns.iter().filter(|item| matches!(item, SelectItem::VarAssign { .. })).count();
    if assigns > 0 && assigns != columns.len() { return Err(error(8447, "RECEIVE não pode misturar atribuições e colunas de resultado.")); }
    if assigns > 0 && into.is_some() { return Err(error(8450, "RECEIVE INTO não aceita atribuições a variáveis.")); }
    let queue = ReceiveQueue::open(engine, session, queue)?;
    let filter = match filter {
        None => ReadyFilter::All,
        Some(ReceiveFilter::Conversation(expr)) => ReadyFilter::Conversation(eval_guid(engine, session, expr, 8418)?),
        Some(ReceiveFilter::Group(expr)) => ReadyFilter::Group(eval_guid(engine, session, expr, 8420)?),
    };
    let top = top.as_ref().map(|expression| eval(engine, session, expression).and_then(|value| value.to_i64())).transpose()?;
    let limit = rowcount_limit(session, top.map(|n| n.max(0) as usize)).unwrap_or(usize::MAX);
    let (typed, bindings) = queue_columns_for_result(&queue.queue);
    let (mut result_columns, projection) = receive_projection(engine, session, &queue.queue, columns, &typed, &bindings)?;
    let into = into.as_ref().map(|name| name.to_ascii_lowercase());
    if let Some(target) = &into {
        let (meta, _) = session.temp_tables.get(target).ok_or_else(|| error(1087, format!("Declare a variável de tabela '{target}'.")))?;
        if meta.columns.iter().filter(|column| !column.is_identity && column.computed_expr.is_none()).count() != projection.len() {
            return Err(error(213, "O número de colunas de RECEIVE não corresponde à variável de tabela."));
        }
    }
    let vars = (assigns > 0).then(|| session.variables.clone());
    let destination = into.as_ref().and_then(|name| session.temp_tables.get(name)).cloned();
    let marked = session.current_txn.map(|tid| (tid, engine.broker_runtime.lock().unwrap().received.get(&tid).cloned()));
    let result = wait_for(engine, session, &queue, if limit == 0 { None } else { wait }, |session| {
        with_dml_txn(engine, session, |tid, session| {
            let Some((_, pending)) = ready_group(engine, session, tid, &queue.queue, filter, limit)? else { return Ok(None) };
            let retention = engine.catalog.lock().unwrap().find_table_by_storage_key(&queue.queue.storage_key)
                .and_then(|table| table.queue.as_ref()).is_some_and(|opts| opts.retention);
            let mut rows = Vec::new();
            let ctes = CteMap::new();
            for (rid, before, values) in pending {
                ensure_not_interrupted(engine, session)?;
                let context = RowContext { columns: bindings.clone(), values, outer: None };
                let mut projected = Vec::new();
                for (index, item) in projection.iter().enumerate() {
                    let value = match item {
                        Projection::Column(col) => context.values[*col].clone(),
                        Projection::Expression(expr) => eval_expr(engine, session, expr, &context, &ctes, None)?,
                    };
                    if assigns > 0 {
                        let SelectItem::VarAssign { variable, op, .. } = &columns[index] else { unreachable!() };
                        let ty = variable_type(session, variable)?;
                        let key = variable.to_ascii_lowercase();
                        let next = apply_assign_op(&session.variables[&key], *op, &value, || (Some(ty.clone()), None))?;
                        session.variables.insert(key, implicit_convert(&next, &ty)?);
                    } else {
                        projected.push(value);
                    }
                }
                if retention {
                    let mut retained = context.values.clone();
                    retained[0] = SqlValue::I8(0);
                    update_indexed_row(engine, tid, &queue.queue.storage_key, rid, &before, &context.values, &mut retained)?;
                } else {
                    delete_indexed_row(engine, tid, &queue.queue.storage_key, rid, before, &context.values)?;
                }
                rows.push(projected);
            }
            if let Some(target) = &into { store_received(engine, session, target, &rows)?; }
            note_receive(engine, session, tid, &queue.queue.storage_key);
            Ok(Some(rows))
        })
    });
    if result.is_err() {
        if let Some((tid, previous)) = marked.filter(|(tid, _)| session.current_txn == Some(*tid)) {
            let mut runtime = engine.broker_runtime.lock().unwrap();
            match previous {
                Some(queues) => { runtime.received.insert(tid, queues); }
                None => { runtime.received.remove(&tid); }
            }
        }
        if let Some(vars) = vars { session.variables = vars; }
        if let (Some(name), Some(previous)) = (into, destination) { session.temp_tables.insert(name, previous); }
        return result.map(|_| ());
    }
    let rows = result?.unwrap_or_default();
    if rows.is_empty() {
        let mut runtime = engine.broker_runtime.lock().unwrap();
        if let Some(monitor) = runtime.monitors.get_mut(&queue.queue.storage_key) { monitor.last_empty = Some(utc_ticks()); }
    }
    session.last_rowcount = rows.len() as i64;
    if assigns == 0 && into.is_none() {
        for (index, column) in result_columns.iter_mut().enumerate() {
            if matches!(column.sql_type, SqlType::NVarChar { max: None }) {
                column.sql_type = query::infer_column_type_from_rows(&rows, index, column.sql_type.clone());
            }
        }
        out.push_result_set(ResultSet { columns: result_columns, rows });
    } else {
        out.rows_affected += rows.len();
        out.push_count(session, rows.len());
    }
    Ok(())
}

fn get_conversation_group(engine: &Engine, session: &mut SessionState, variable: &str, queue: &ObjectName, wait: Option<Option<Duration>>) -> CasResult<()> {
    check_guid_variable(session, variable)?;
    let queue = ReceiveQueue::open(engine, session, queue)?;
    let group = wait_for(engine, session, &queue, wait, |session| with_dml_txn(engine, session, |tid, session| {
        Ok(ready_group(engine, session, tid, &queue.queue, ReadyFilter::All, 1)?.map(|(group, _)| group))
    }))?;
    session.variables.insert(variable.to_ascii_lowercase(), guid_value(group));
    session.last_rowcount = i64::from(group.is_some());
    Ok(())
}

fn move_conversation(engine: &Engine, session: &mut SessionState, handle: &Expr, destination: &Expr) -> CasResult<()> {
    let handle = eval_guid(engine, session, handle, 8418)?;
    let destination = eval_guid(engine, session, destination, 8420)?;
    let db = session.current_db.clone();
    with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, &db)?;
        loop {
            ensure_not_interrupted(engine, session)?;
            let side = endpoint_by_handle(engine, session, &state.endpoints, handle)?
                .ok_or_else(|| conversation_missing(handle))?;
            let groups = BTreeSet::from([side.group, destination]);
            for &group in &groups { lock_wait(engine, session, tid, group_resource(&db, group), LockMode::Exclusive)?; }
            let (rid, before, old) = physical_endpoint(engine, &state.endpoints, handle)?.ok_or_else(|| conversation_missing(handle))?;
            let mut current = Endpoint::decode(&old)?;
            if current.group != side.group {
                let lm = engine.txn.lock().unwrap().lock_manager().clone();
                for group in groups { lm.release(tid, &group_resource(&db, group)); }
                continue;
            }
            if !selectable_endpoint(&current) { return Err(error(8438, "A conversa não está em estado válido para MOVE CONVERSATION.")); }
            let queue = service_queue(engine, &db, service_by_id(&state, current.service)?)?;
            check_conversation_owner(engine, session, &db, &current, false)?;
            if destination == current.group { return Ok(()); }
            for side in EndpointKey::Group(destination).confirmed(engine, session, &state.endpoints)? {
                if service_by_id(&state, side.service)?.queue_id != queue.object_id {
                    return Err(error(8439, "O grupo de destino pertence a outra fila."));
                }
                check_conversation_owner(engine, session, &db, &side, false)?;
            }
            // O emissor mantém a rota até o COMMIT. Não espere por ele com os dois grupos presos:
            // ele pode precisar de um desses grupos no próximo comando da mesma transação.
            let lm = engine.txn.lock().unwrap().lock_manager().clone();
            let mut route = ProbeLocks { manager: &lm, tid, release: Vec::new() };
            let resource = route_resource(&db, handle);
            if !route.try_lock(resource.clone(), LockMode::Exclusive)? {
                for group in groups { lm.release(tid, &group_resource(&db, group)); }
                lock_wait(engine, session, tid, resource.clone(), LockMode::Exclusive)?;
                lm.release(tid, &resource);
                continue;
            }
            route.release.clear();
            lock_queue(engine, session, tid, &queue)?;
            for (rid, before, old) in physical_rows(engine, &queue.storage_key, |row| row.get(QUEUE_HANDLE) == Some(&SqlValue::Guid(handle)))? {
                ensure_not_interrupted(engine, session)?;
                let mut moved = old.clone();
                moved[QUEUE_GROUP] = SqlValue::Guid(destination);
                update_indexed_row(engine, tid, &queue.storage_key, rid, &before, &old, &mut moved)?;
            }
            current.group = destination;
            update_indexed_row(engine, tid, &state.endpoints, rid, &before, &old, &mut current.values())?;
            return Ok(());
        }
    })
}

fn execute_waitfor(engine: &Engine, session: &mut SessionState, command: &BrokerStmt, timeout: Option<&Expr>, out: &mut ExecResult) -> CasResult<()> {
    let duration = if let Some(expression) = timeout {
        let value = eval(engine, session, expression)?;
        let ms = value.to_i64()?;
        match ms {
            -1 => None,
            0..=2_147_483_647 => Some(Duration::from_millis(ms as u64)),
            _ => return Err(error(148, "TIMEOUT fora do intervalo permitido para WAITFOR.")),
        }
    } else { None };
    match command {
        BrokerStmt::Receive { .. } => receive(engine, session, command, Some(duration), out),
        BrokerStmt::GetConversationGroup { group, queue } => get_conversation_group(engine, session, group, queue, Some(duration)),
        _ => Err(error(102, "WAITFOR requer RECEIVE ou GET CONVERSATION GROUP.")),
    }
}

pub(super) fn execute(engine: &Engine, session: &mut SessionState, command: &BrokerStmt, out: &mut ExecResult) -> CasResult<()> {
    match command {
        BrokerStmt::Endpoint { name, change } => endpoint_ddl(engine, session, name, change),
        BrokerStmt::Route { .. } | BrokerStmt::RemoteBinding { .. }
        | BrokerStmt::CreateMessageType { .. } | BrokerStmt::AlterMessageType { .. } | BrokerStmt::DropMessageType { .. }
        | BrokerStmt::CreateContract { .. } | BrokerStmt::DropContract { .. } | BrokerStmt::CreateQueue { .. }
        | BrokerStmt::AlterQueue { .. } | BrokerStmt::DropQueue { .. } | BrokerStmt::CreateService { .. }
        | BrokerStmt::AlterService { .. } | BrokerStmt::DropService { .. } => execute_ddl(engine, session, command),
        BrokerStmt::BeginDialog { .. } => begin_dialog(engine, session, command),
        BrokerStmt::Send { handles, message_type, body } => send(engine, session, handles, message_type.as_deref(), body.as_ref()),
        BrokerStmt::EndConversation { handle, end } => end_conversation(engine, session, handle, end),
        BrokerStmt::Receive { .. } => receive(engine, session, command, None, out),
        BrokerStmt::GetConversationGroup { group, queue } => get_conversation_group(engine, session, group, queue, None),
        BrokerStmt::MoveConversation { handle, group } => move_conversation(engine, session, handle, group),
        BrokerStmt::WaitFor { statement, timeout } => execute_waitfor(engine, session, statement, timeout.as_ref(), out),
        BrokerStmt::BeginConversationTimer { handle, timeout } => begin_timer(engine, session, handle, timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comparar(engine: &Engine, session: &mut SessionState, queue: &TableMeta, filter: ReadyFilter, limit: usize) {
        let state = broker_database_metadata(engine, &queue.database).unwrap();
        let manager = engine.txn.lock().unwrap().lock_manager().clone();
        let info = |batch: Option<ReadyBatch>| batch.map(|(group, rows)| {
            (group, rows.into_iter().map(|(_, _, values)| values).collect::<Vec<_>>())
        });
        with_dml_txn(engine, session, |tid, session| {
            let mut locks = ProbeLocks { manager: &manager, tid, release: Vec::new() };
            if !locks.try_lock(database_resource(&queue.database), LockMode::Shared)? { return Ok(()); }
            let scan = ready_group_scan(engine, session, &locks, queue, Some(&state), filter, limit)?;
            // A comparação não consome mensagens nem muda as travas que a sessão já tinha.
            if let Some((group, _)) = &scan { manager.release(tid, &group_resource(&queue.database, *group)); }
            let indexed = ready_group_indexed(engine, session, &locks, queue, &state, filter, limit)?.expect("índice disponível");
            if let Some((group, _)) = &indexed { manager.release(tid, &group_resource(&queue.database, *group)); }
            assert_eq!(info(indexed), info(scan));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn selecao_indexada_equivale_a_varredura_em_duas_sessoes() {
        let dir = std::env::temp_dir().join(format!("cassql_broker_comparacao_{}", Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let mut sessions = [engine.new_session(), engine.new_session()];
        let run = |session: &mut SessionState, sql| engine.execute_in_session_strict(session, sql).unwrap();
        run(&mut sessions[0], "CREATE DATABASE d");
        for session in &mut sessions { run(session, "USE d"); }
        run(&mut sessions[0], "CREATE QUEUE q1; CREATE SERVICE s1 ON QUEUE q1 ([DEFAULT]); CREATE QUEUE q2 WITH RETENTION = ON; CREATE SERVICE s2 ON QUEUE q2 ([DEFAULT]);");
        let queue = queue_table(&engine.catalog.lock().unwrap(), "d", "dbo", "q2").unwrap().clone();
        let mut seed = 31u64;
        let mut saved = [false; 2];
        for _ in 0..180 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let index = ((seed >> 32) & 1) as usize;
            let session = &mut sessions[index];
            if session.current_txn.is_none() {
                run(session, "BEGIN TRAN");
                saved[index] = false;
            }
            match (seed >> 40) % 8 {
                0..=2 => {
                    run(session, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0x01); SEND ON CONVERSATION @h (0x02);");
                }
                3 => { run(session, "RECEIVE TOP (1) message_body FROM q2"); }
                4 => { run(session, "SAVE TRAN ponto"); saved[index] = true; }
                5 if saved[index] => { run(session, "ROLLBACK TRAN ponto"); }
                6 => { run(session, "ROLLBACK"); }
                _ => { run(session, "COMMIT"); }
            }
            for session in &mut sessions {
                comparar(&engine, session, &queue, ReadyFilter::All, 1 + ((seed >> 48) % 3) as usize);
            }
        }
        for session in &mut sessions { engine.close_session(session); }
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn receive_ordena_por_prioridade_e_depois_por_sequencia_na_conversa() {
        let dir = std::env::temp_dir().join(format!("cassql_broker_prioridade_{}", Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let mut session = engine.new_session();
        engine.execute_in_session_strict(&mut session, "CREATE DATABASE d; USE d; CREATE QUEUE q1; CREATE SERVICE s1 ON QUEUE q1 ([DEFAULT]); CREATE QUEUE q2; CREATE SERVICE s2 ON QUEUE q2 ([DEFAULT]);").unwrap();
        for _ in 0..2 {
            engine.execute_in_session_strict(&mut session, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0x01); SEND ON CONVERSATION @h (0x02);").unwrap();
        }
        let queue = queue_table(&engine.catalog.lock().unwrap(), "d", "dbo", "q2").unwrap().clone();
        // Prioridade por mensagem ainda não tem DDL. Altere uma mensagem real no heap pelo DML do Broker.
        with_dml_txn(&engine, &mut session, |tid, _| {
            let (rid, before, old) = physical_rows(&engine, &queue.storage_key, |row| row[2] == SqlValue::I64(4))?.pop().unwrap();
            let mut values = old.clone();
            values[1] = SqlValue::I8(9);
            update_indexed_row(&engine, tid, &queue.storage_key, rid, &before, &old, &mut values)
        }).unwrap();
        comparar(&engine, &mut session, &queue, ReadyFilter::All, 2);
        let result = engine.execute_in_session_strict(&mut session, "RECEIVE TOP (2) queuing_order, message_sequence_number FROM q2").unwrap();
        assert_eq!(result.rows, [["3", "0"], ["4", "1"]]);
        engine.close_session(&mut session);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
