//! Protocolo de mensagens entre servidores casSQL. A camada TLS autentica os GUIDs do envelope.

use super::*;

const LIMIT: usize = 1024 * 1024;
const BODY_LIMIT: usize = 240 * 1024;
const READY_REMOTE: &str = "Mensagem aguardando confirmação do servidor casSQL de destino.";
pub(super) use cassql_catalog::BROKER_RECEIPTS_TABLE as RECEIPTS;
const RECEIPT_AGE: i64 = 7 * 24 * 60 * 60 * 10_000_000;

fn refusal(code: i32) -> (bool, &'static str) {
    match code {
        8408 => (true, "O serviço de destino não aceita o contrato."),
        9615 => (true, "O corpo da mensagem falhou na validação no destino."),
        8430 => (true, "O corpo da mensagem não está vazio, como exige o destino."),
        229 => (false, "A função public não tem SEND no serviço de destino."),
        916 => (false, "A função public não tem CONNECT no banco de destino."),
        1222 | 1205 => (false, "O destino está ocupado."),
        3906 => (false, "O destino está em somente leitura."),
        8423 => (false, "O serviço de destino não existe."),
        8426 => (true, "A conversa não existe mais no destino."),
        8428 => (false, "O tipo de mensagem não existe no destino."),
        8431 => (false, "O contrato de destino recusou o tipo ou remetente."),
        8442 | 9617 => (false, "O banco, Broker, rota de entrada ou fila de destino está indisponível."),
        8461 => (false, "O destino recusou o envelope, a identidade ou a sequência."),
        8489 => (false, "O prazo do diálogo expirou no destino."),
        40517 => (false, "O endpoint do destino está indisponível."),
        _ => (false, "O servidor casSQL de destino não confirmou a entrega."),
    }
}

// Índices físicos: somente chave e RowId. O undo é aplicado na leitura confirmada.
#[derive(Default)]
struct TransmissionIndex {
    by_row: HashMap<RowId, (Guid, i64)>,
    by_handle: BTreeSet<(Guid, i64, RowId)>,
}

impl TransmissionIndex {
    fn key(values: &[SqlValue]) -> Option<(Guid, i64)> {
        let [SqlValue::Guid(handle), _, _, _, _, _, SqlValue::I64(sequence), ..] = values else { return None };
        Some((*handle, *sequence))
    }

    fn rows(&self, handle: Guid, minimum: i64) -> impl Iterator<Item = (i64, RowId)> + '_ {
        self.by_handle.range((handle, minimum, FIRST_ROW)..).take_while(move |row| row.0 == handle)
            .map(|&(_, sequence, rid)| (sequence, rid))
    }
}

impl cassql_storage::HeapIndex for TransmissionIndex {
    fn insert(&mut self, rid: RowId, values: &[SqlValue]) -> bool {
        let Some((handle, sequence)) = Self::key(values) else { return false };
        self.by_row.insert(rid, (handle, sequence));
        self.by_handle.insert((handle, sequence, rid));
        true
    }

    fn remove(&mut self, rid: RowId) {
        if let Some((handle, sequence)) = self.by_row.remove(&rid) { self.by_handle.remove(&(handle, sequence, rid)); }
    }
}

fn stored_row(storage: &cassql_storage::StorageManager, rid: RowId) -> CasResult<StoredRow> {
    let raw = storage.get_row(rid)?.ok_or_else(|| CasError::Storage("Linha do índice do Broker não encontrada.".into()))?;
    let values = serde_json::from_slice(&raw)?;
    Ok((rid, raw, values))
}

pub(super) fn physical_transmission(engine: &Engine, key: &str, handle: Guid) -> CasResult<Vec<StoredRow>> {
    {
        let mut cat = engine.catalog.lock().unwrap();
        if let Some(index) = cat.storage().heap_index::<TransmissionIndex>(key) {
            let rids: Vec<_> = index.rows(handle, i64::MIN).map(|(_, rid)| rid).collect();
            return rids.into_iter().map(|rid| stored_row(cat.storage_ref(), rid)).collect();
        }
    }
    physical_rows(engine, key, |row| row.first() == Some(&SqlValue::Guid(handle)))
}

fn sent_row(engine: &Engine, table: &str, sent: &RemoteSend, kind: &str) -> CasResult<Option<StoredRow>> {
    let matches = |values: &[SqlValue]| TransmissionIndex::key(values) == Some((sent.handle, sent.sequence))
        && matches!(values.get(7), Some(SqlValue::String(found)) if found == kind);
    {
        let mut cat = engine.catalog.lock().unwrap();
        if cat.storage().heap_index::<TransmissionIndex>(table).is_some() {
            let storage = cat.storage_ref();
            let index = storage.cached_heap_index::<TransmissionIndex>(table).expect("índice aberto");
            for (_, rid) in index.rows(sent.handle, sent.sequence).take_while(|&(sequence, _)| sequence == sent.sequence) {
                let row = stored_row(storage, rid)?;
                if matches(&row.2) { return Ok(Some(row)); }
            }
            return Ok(None);
        }
    }
    Ok(physical_rows(engine, table, matches)?.into_iter().next())
}

fn transmission_heads(engine: &Engine, state: &BrokerDatabase, eligible: &impl Fn(Uuid, Guid) -> bool,
    mut visit: impl FnMut(Endpoint, Vec<SqlValue>) -> CasResult<bool>) -> CasResult<()> {
    let mut cat = engine.catalog.lock().unwrap();
    let indexed = cat.storage().heap_index::<EndpointIndex>(&state.endpoints).is_some();
    let mut endpoints = PendingRows::default();
    engine.txn.lock().unwrap().visit_other_table_undo(None, &[&state.endpoints], |_, entry| endpoints.record(entry));
    if endpoints.rewritten { return Ok(()); }
    if indexed {
        let storage = cat.storage_ref();
        let endpoint_index = storage.cached_heap_index::<EndpointIndex>(&state.endpoints).expect("índice aberto");
        let network = endpoint_index.network.iter().copied().chain(endpoints.images(|rid| endpoint_index.keys.contains_key(&rid))
            .map(|raw| Endpoint::decode(&serde_json::from_slice::<Vec<SqlValue>>(raw)?))
            .collect::<CasResult<Vec<_>>>()?.into_iter().filter(|side| side.remote_transport).map(|side| side.handle))
            .filter(|&handle| eligible(state.meta.guid, handle)).collect::<BTreeSet<_>>();
        if network.is_empty() { return Ok(()); }
        if cat.storage().heap_index::<TransmissionIndex>(&state.transmission).is_some() {
            let mut pending = PendingRows::default();
            engine.txn.lock().unwrap().visit_other_table_undo(None, &[&state.transmission], |_, entry| pending.record(entry));
            if pending.rewritten { return Ok(()); }
            let storage = cat.storage_ref();
            let index = storage.cached_heap_index::<TransmissionIndex>(&state.transmission).expect("índice aberto");
            let mut before = BTreeMap::new();
            for raw in pending.images(|rid| index.by_row.contains_key(&rid)) {
                let row: Vec<SqlValue> = serde_json::from_slice(raw)?;
                let Some((handle, sequence)) = TransmissionIndex::key(&row) else { continue };
                if sequence < 0 || !network.contains(&handle) { continue; }
                if before.get(&handle).is_none_or(|(at, _)| sequence < *at) { before.insert(handle, (sequence, row)); }
            }
            for handle in network {
                let physical = index.rows(handle, 0).find(|&(_, rid)| !pending.before.contains_key(&rid));
                let old = before.remove(&handle);
                if physical.is_none() && old.is_none() { continue; }
                let Some(side) = EndpointKey::Handle(handle).read_confirmed_index(storage, &state.endpoints, &endpoints)?.into_iter().next() else { continue };
                if !side.remote_transport { continue; }
                let row = match (physical, old) {
                    (Some((sequence, rid)), old) if old.as_ref().is_none_or(|(at, _)| sequence < *at) => Some(stored_row(storage, rid)?.2),
                    (_, old) => old.map(|(_, row)| row),
                };
                if let Some(row) = row {
                    if visit(side, row)? { break; }
                }
            }
            return Ok(());
        }
    }
    drop(cat);
    let mut first = BTreeMap::new();
    for row in confirmed(engine, &SessionState::default(), &state.transmission)? {
        let Some((handle, sequence)) = TransmissionIndex::key(&row) else { continue };
        if sequence < 0 || !eligible(state.meta.guid, handle) { continue; }
        if first.get(&handle).is_none_or(|(at, _)| sequence < *at) { first.insert(handle, (sequence, row)); }
    }
    for (handle, (_, row)) in first {
        if let Some(side) = endpoint_by_handle(engine, &SessionState::default(), &state.endpoints, handle)? {
            if visit(side, row)? { break; }
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    dialog: Uuid,
    sender: Uuid,
    receiver: Uuid,
    initiator: bool,
    from_service: String,
    to_service: String,
    contract: String,
    kind: String,
    sequence: i64,
    lifetime: i64,
    body: Option<Vec<u8>>,
}

impl Frame {
    fn terminal(&self) -> bool { matches!(self.kind.as_str(), BROKER_END_DIALOG | BROKER_ERROR) }

    fn validate(&self) -> CasResult<()> {
        if self.dialog.is_nil() || self.sender.is_nil() || self.receiver.is_nil() || self.sender == self.receiver
            || !(0..i64::MAX).contains(&self.sequence) || self.lifetime <= 0
            || self.body.as_ref().is_some_and(|body| body.len() > BODY_LIMIT)
            || matches!(self.kind.as_str(), BROKER_DIALOG_TIMER)
            || self.kind == BROKER_END_DIALOG && self.body.is_some() {
            return Err(error(8461, "Envelope inválido do Service Broker."));
        }
        for name in [&self.from_service, &self.to_service, &self.contract, &self.kind] { broker_name(name, 256)?; }
        Ok(())
    }
}

pub struct RemoteSend {
    pub from: Uuid,
    pub to: Uuid,
    pub address: String,
    pub mirror: Option<String>,
    pub frame: Vec<u8>,
    handle: Guid,
    sequence: i64,
}

impl RemoteSend {
    pub fn retry_key(&self) -> (Uuid, [u8; 16]) { (self.from, self.handle) }
}

pub(super) fn prepare_remote(side: &mut Endpoint, route: &BrokerRouteMeta, message: &Message<'_>) -> &'static str {
    if !tcp_address(&route.address) { return "A rota TRANSPORT não é suportada pelo protocolo casSQL."; }
    if side.encryption_required { return "Diálogo entre servidores exige ENCRYPTION = OFF; o transporte continua protegido por TLS mútuo."; }
    let Some(instance) = side.remote_broker.or_else(|| route.broker_instance.map(|id| *id.as_bytes())) else {
        return "Rota de rede exige BROKER_INSTANCE explícito.";
    };
    if (side.state == "CO" || side.destination_bound) && !side.remote_transport { return "Diálogo local não pode mudar para transporte de rede."; }
    side.remote_broker = Some(instance);
    side.remote_transport = true;
    if matches!(&message.body, SqlValue::Bytes(body) if body.len() > BODY_LIMIT) { return "Mensagem excede 240 KiB no transporte do Broker."; }
    READY_REMOTE
}

fn route_allows(entry: &BrokerRouteMeta, target: Uuid, service: &str) -> bool {
    entry.address == "LOCAL" && entry.broker_instance.is_none_or(|broker| broker == target)
        && entry.service_name.as_deref().is_none_or(|name| name == service)
        && entry.expires.is_none_or(|expires| expires > utc_ticks())
}

fn open_endpoint(engine: &Engine, tid: TxnId, certificate: &str) -> CasResult<()> {
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    lm.acquire(tid, network_endpoint_resource(), LockMode::Shared, 0)?;
    if !network_endpoint(engine).is_some_and(|endpoint| endpoint.state == cassql_catalog::BrokerEndpointState::Started
        && endpoint.certificate == certificate) {
        return Err(error(40517, "Endpoint do Service Broker indisponível."));
    }
    Ok(())
}

/// Copia somente mensagens confirmadas, uma por conversa. Nenhuma trava fica presa durante a conexão.
pub fn outgoing_remote(engine: &Engine, certificate: &str) -> CasResult<Vec<RemoteSend>> {
    outgoing_remote_where(engine, certificate, usize::MAX, |_, _| true)
}

pub fn outgoing_remote_where(engine: &Engine, certificate: &str, limit: usize,
    eligible: impl Fn(Uuid, [u8; 16]) -> bool) -> CasResult<Vec<RemoteSend>> {
    if reject_cluster().is_err() || !network_endpoint(engine).is_some_and(|endpoint| endpoint.state == cassql_catalog::BrokerEndpointState::Started
        && endpoint.certificate == certificate) { return Ok(Vec::new()); }
    let databases = engine.catalog.lock().unwrap().list_databases();
    let mut requests = Vec::new();
    for db in databases.into_iter().filter(|db| !db.is_system && db.state == DatabaseState::Online && !db.is_read_only && db.user_access == "MULTI_USER"
        && db.broker.as_ref().is_some_and(|broker| broker.enabled)) {
        let Ok(state) = broker_database_metadata(engine, &db.name) else { continue };
        if requests.len() >= limit { break; }
        let found = transmission_heads(engine, &state, &eligible, |side, row| {
            let Some((handle, sequence)) = TransmissionIndex::key(&row) else { return Ok(false) };
            if !side.remote_transport || side.encryption_required || side.state == "ER"
                || state.meta.remote_bindings.iter().any(|binding| binding.service_name == side.remote_service) { return Ok(false); }
            let Some(to) = side.remote_broker else { return Ok(false) };
            let Ok(route) = resolve_route(&state.meta, &side) else { return Ok(false) };
            if !tcp_address(&route.address) { return Ok(false); }
            // Nunca aceite o endereço de um endpoint criado pelo próprio serviço ou vindo no envelope.
            let frame = Frame { dialog: Uuid::from_bytes(side.id), sender: Uuid::from_bytes(handle), receiver: Uuid::from_bytes(side.peer),
                initiator: side.initiator, from_service: row[3].to_string_repr(), to_service: row[1].to_string_repr(), contract: row[4].to_string_repr(),
                kind: row[7].to_string_repr(), sequence, lifetime: ticks(&side.lifetime).unwrap_or_default(), body: match &row[10] {
                    SqlValue::Bytes(body) => Some(body.clone()), SqlValue::Null => None, _ => return Ok(false),
                } };
            if frame.validate().is_err() || frame.lifetime <= utc_ticks() { return Ok(false); }
            let frame = serde_json::to_vec(&frame)?;
            if frame.len() > LIMIT { return Ok(false); }
            requests.push(RemoteSend { from: state.meta.guid, to: Uuid::from_bytes(to), address: route.address, mirror: route.mirror_address,
                frame, handle, sequence });
            Ok(requests.len() >= limit)
        });
        match found {
            Ok(()) | Err(CasError::NotFound(_) | CasError::Sql { number: 208 | STALE_TABLE, .. }) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(requests)
}

fn receipt_table(engine: &Engine, session: &SessionState, tid: TxnId, db: &str) -> CasResult<String> {
    if let Some(key) = engine.catalog.lock().unwrap().get_internal_table(db, RECEIPTS).map(|table| table.storage_key.clone()) { return Ok(key); }
    let lm = engine.txn.lock().unwrap().lock_manager().clone();
    let resource = LockResource::Object(format!("{db}.sys.{RECEIPTS}").to_lowercase());
    lm.acquire(tid, resource, LockMode::Exclusive, 0)?;
    ensure_not_interrupted(engine, session)?;
    let mut cat = engine.catalog.lock().unwrap();
    if let Some(table) = cat.get_internal_table(db, RECEIPTS) { return Ok(table.storage_key.clone()); }
    record_snapshot(engine, tid, cat.ddl_capture(db, "sys", RECEIPTS), None, &cat)?;
    Ok(cat.create_internal_table(db, RECEIPTS, columns(&[("sender_broker", "uniqueidentifier", false),
        ("dialog", "uniqueidentifier", false), ("sender_handle", "uniqueidentifier", false), ("receiver_handle", "uniqueidentifier", false),
        ("sequence", "bigint", false), ("terminal", "bit", false), ("refusal", "int", true), ("changed_at", "datetime", false),
        ("initiator", "bit", false), ("terminal_frame", "bit", false)]), |key| log_new_storage(engine, tid, key))?.storage_key)
}

#[derive(Default)]
struct ReceiptIndex {
    by_row: HashMap<RowId, (Guid, Option<i64>)>,
    by_handle: BTreeSet<(Guid, RowId)>,
    cleanup: BTreeSet<(i64, Guid)>,
}

fn receipt_cleanup_at(values: &[SqlValue]) -> Option<i64> {
    let eligible = values.get(4).and_then(|value| value.to_i64().ok()).is_some_and(|sequence| sequence > 0)
        || values.get(8) == Some(&SqlValue::Bool(false)) || values.get(9) == Some(&SqlValue::Bool(true));
    if !eligible { return None; }
    values.get(7).and_then(ticks)?.checked_add(RECEIPT_AGE)
}

impl cassql_storage::HeapIndex for ReceiptIndex {
    fn insert(&mut self, rid: RowId, values: &[SqlValue]) -> bool {
        let Some(handle) = values.get(3).and_then(as_guid) else { return false };
        let at = receipt_cleanup_at(values);
        self.by_row.insert(rid, (handle, at));
        self.by_handle.insert((handle, rid));
        if let Some(at) = at { self.cleanup.insert((at, handle)); }
        true
    }

    fn remove(&mut self, rid: RowId) {
        if let Some((handle, at)) = self.by_row.remove(&rid) {
            self.by_handle.remove(&(handle, rid));
            if let Some(at) = at { self.cleanup.remove(&(at, handle)); }
        }
    }
}

pub(super) fn clean_receipts(engine: &Engine, session: &mut SessionState, db: &str, now: i64) -> CasResult<()> {
    use std::ops::Bound::{Excluded, Unbounded};
    let (table, candidates) = {
        let mut cat = engine.catalog.lock().unwrap();
        let Some(table) = cat.get_internal_table(db, RECEIPTS).map(|table| table.storage_key.clone()) else { return Ok(()) };
        let cursor = engine.broker_runtime.lock().unwrap().receipt_cleanup.get(&table).copied();
        let Some(index) = cat.storage().heap_index::<ReceiptIndex>(&table) else { return Ok(()) };
        let mut due: Vec<_> = index.cleanup.range((cursor.map_or(Unbounded, Excluded), Unbounded))
            .take_while(|(at, _)| *at < now).take(64).copied().collect();
        if due.is_empty() && cursor.is_some() {
            due.extend(index.cleanup.iter().take_while(|(at, _)| *at < now).take(64).copied());
        }
        (table, due)
    };
    let Some(&last) = candidates.last() else { return Ok(()) };
    with_dml_txn(engine, session, |tid, session| {
        let state = broker_database(engine, session, tid, db)?;
        if !engine.catalog.lock().unwrap().get_internal_table(db, RECEIPTS).is_some_and(|current| current.storage_key == table) {
            return Ok(());
        }
        lock_wait(engine, session, tid, LockResource::Table(table.clone()), LockMode::IntentExclusive)?;
        let lm = engine.txn.lock().unwrap().lock_manager().clone();
        for (_, handle) in candidates {
            let mut probe = ProbeLocks { manager: &lm, tid, release: Vec::new() };
            if !probe.try_lock(route_resource(db, handle), LockMode::Exclusive)? { continue; }
            if physical_endpoint(engine, &state.endpoints, handle)?.is_some() { continue; }
            let Some((rid, raw, values)) = find_receipt(engine, &table, handle)? else { continue };
            if receipt_cleanup_at(&values).is_none_or(|at| at >= now) { continue; }
            delete_indexed_row(engine, tid, &table, rid, raw, &values)?;
            probe.release.clear();
        }
        Ok(())
    })?;
    engine.broker_runtime.lock().unwrap().receipt_cleanup.insert(table, last);
    Ok(())
}

fn find_receipt(engine: &Engine, table: &str, handle: Guid) -> CasResult<Option<StoredRow>> {
    {
        let mut cat = engine.catalog.lock().unwrap();
        if let Some(index) = cat.storage().heap_index::<ReceiptIndex>(table) {
            let rid = index.by_handle.range((handle, FIRST_ROW)..).next().filter(|(found, _)| *found == handle).map(|&(_, rid)| rid);
            return rid.map(|rid| stored_row(cat.storage_ref(), rid)).transpose();
        }
    }
    Ok(physical_rows(engine, table, |values| values.get(3).and_then(as_guid) == Some(handle))?.pop())
}

/// Executa a entrega autenticada. A resposta é produzida somente depois do COMMIT durável.
pub fn incoming_remote(engine: &Engine, certificate: &str, from: Uuid, to: Uuid, bytes: &[u8]) -> CasResult<()> {
    reject_cluster()?;
    if from.is_nil() || to.is_nil() || from == to || !(1..=LIMIT).contains(&bytes.len()) { return Err(error(8461, "Frame do Broker inválido.")); }
    let frame: Frame = serde_json::from_slice(bytes).map_err(|_| error(8461, "Frame do Broker inválido."))?;
    frame.validate()?;
    let terminal = frame.terminal();
    let target = {
        let mut databases = engine.catalog.lock().unwrap().list_databases().into_iter().filter(|db| db.broker.as_ref().is_some_and(|broker| broker.guid == to));
        let db = databases.next().filter(|_| databases.next().is_none()).ok_or_else(|| error(8442, "Instância de destino não encontrada ou ambígua."))?;
        if db.is_system || db.state != DatabaseState::Online || db.is_read_only || db.user_access != "MULTI_USER" {
            return Err(error(9617, "Banco de destino indisponível para entrega de rede."));
        }
        db
    };
    let mut session = engine.new_session();
    session.current_db.clone_from(&target.name);
    session.lock_timeout = 0;
    let result = with_dml_txn(engine, &mut session, |tid, session| {
        open_endpoint(engine, tid, certificate)?;
        lock_wait(engine, session, tid, database_resource("msdb"), LockMode::Shared)?;
        let db = &target.name;
        let state = broker_database(engine, session, tid, db)?;
        let available = {
            let cat = engine.catalog.lock().unwrap();
            cat.get_database(db).is_some_and(|db| db.database_id == target.database_id && db.state == DatabaseState::Online
                && !db.is_read_only && db.user_access == "MULTI_USER")
                && !cat.list_databases().into_iter().any(|other| other.database_id != target.database_id
                    && other.broker.as_ref().is_some_and(|broker| broker.guid == to))
        };
        if !available || state.meta.guid != to || !state.meta.enabled { return Err(error(9617, "Broker de destino indisponível.")); }
        let incoming = engine.catalog.lock().unwrap().get_database("msdb").and_then(|db| db.broker.as_deref())
            .is_none_or(|broker| broker.routes().any(|route| route_allows(&route, to, &frame.to_service)));
        if !incoming { return Err(error(9617, "Nenhuma rota LOCAL em msdb permite o serviço de destino.")); }
        let handle = *frame.receiver.as_bytes();
        let peer_handle = *frame.sender.as_bytes();
        lock_wait(engine, session, tid, route_resource(db, handle), LockMode::Exclusive)?;
        let key = [SqlValue::Guid(*from.as_bytes()), SqlValue::Guid(*frame.dialog.as_bytes()), SqlValue::Guid(peer_handle), SqlValue::Guid(handle)];
        let existing_receipt = engine.catalog.lock().unwrap().get_internal_table(db, RECEIPTS).map(|table| table.storage_key.clone());
        if let Some(receipt) = &existing_receipt {
            lock_wait(engine, session, tid, LockResource::Table(receipt.clone()), LockMode::IntentExclusive)?;
        }
        let saved = existing_receipt.as_deref().map(|receipt| find_receipt(engine, receipt, handle)).transpose()?.flatten();
        let previous = saved.as_ref().map(|(_, _, values)| {
            if !values.starts_with(&key) { return Err(error(8461, "Identidade da conversa diverge do recibo persistido.")); }
            values[4].to_i64()
        }).transpose()?;
        let peer_row = physical_endpoint(engine, &state.endpoints, handle)?;
        let peer = peer_row.as_ref().map(|(_, _, values)| Endpoint::decode(values)).transpose()?;
        if let Some(side) = &peer {
            engine.txn.lock().unwrap().lock_manager().acquire(tid, group_resource(db, side.group), LockMode::Exclusive, 0)?;
        }
        if let Some(side) = &peer {
            if !side.remote_transport || side.encryption_required || side.id != *frame.dialog.as_bytes() || side.peer != peer_handle
                || side.remote_broker != Some(*from.as_bytes()) || side.initiator == frame.initiator || side.remote_service != frame.from_service
                || ticks(&side.lifetime) != Some(frame.lifetime)
                || state.meta.services.iter().any(|service| service.id == side.service && service.name != frame.to_service)
                || contract_by_id(&state, side.contract).is_ok_and(|contract| contract.name != frame.contract) {
                return Err(error(8461, "Envelope não corresponde ao diálogo de destino."));
            }
        }
        if previous.is_some_and(|sequence| frame.sequence <= sequence) {
            if let Some((_, _, values)) = &saved {
                if previous == Some(frame.sequence) {
                    if let Some(SqlValue::I32(code)) = values.get(6) { return Ok(Some(*code)); }
                }
            }
            return Ok(None);
        }
        // Enquanto retido, o recibo impede reabrir a ponta ao repetir a sequência zero.
        let now = utc_ticks();
        if frame.lifetime <= now { return Err(error(8489, "Prazo do diálogo de rede expirado.")); }
        if frame.lifetime > now + i64::from(i32::MAX) * 10_000_000 { return Err(error(8461, "Prazo do diálogo de rede inválido.")); }
        let discard = saved.as_ref().is_some_and(|(_, _, values)| values[5] == SqlValue::Bool(true))
            || peer.as_ref().map_or(saved.is_some() || !frame.initiator || terminal, |side| !side.active());
        if !discard || saved.is_none() && peer.is_none() {
            engine.auth.authorize_anonymous_broker_send(db, &frame.to_service)?;
        }
        if frame.initiator && frame.sequence > 0 && saved.is_none() && peer.is_none() {
            // Um Error pode saltar mensagens descartadas pelo END WITH ERROR. Preserve a barreira
            // contra replay da sequência zero, mas informe à origem que a ponta está ausente.
            if terminal {
                record_receipt(engine, session, tid, db, existing_receipt, saved, key, &frame, true, Some(8426))?;
                return Ok(Some(8426));
            }
            return Err(conversation_missing(handle));
        }
        if discard {
            return record_receipt(engine, session, tid, db, existing_receipt, saved, key, &frame, true, None).map(|()| None);
        }
        if frame.sequence != previous.map_or(0, |sequence| sequence + 1) && frame.kind != BROKER_ERROR {
            return Err(error(8461, "Mensagem fora de ordem."));
        }
        let service = state.meta.services.iter().find(|service| service.name == frame.to_service
            && peer.as_ref().is_none_or(|side| service.id == side.service)).ok_or_else(|| error(8423, "Serviço de destino não existe."))?;
        let contract = contract(&state.meta, &frame.contract).ok_or_else(|| error(8408, "O serviço de destino não aceita esse contrato."))?;
        if !peer.as_ref().map_or_else(|| service.contract_ids.contains(&contract.id), |side| side.contract == contract.id) {
            return Err(error(8408, "O serviço de destino não aceita esse contrato."));
        }
        let kind = message_type(&state.meta, &frame.kind).ok_or_else(|| error(8428, "Tipo de mensagem não encontrado."))?;
        if !terminal && !contract.messages.iter().any(|item| item.message_type_id == kind.id && match item.sender {
            BrokerSender::Any => true, BrokerSender::Initiator => frame.initiator, BrokerSender::Target => !frame.initiator,
        }) { return Err(error(8431, "Tipo ou remetente recusado pelo contrato de destino.")); }
        let body = frame.body.clone().map_or(SqlValue::Null, SqlValue::Bytes);
        let queue = service_queue(engine, db, service)?;
        if !queue_enabled_for_delivery(&queue) { return Err(error(9617, "Fila de destino desativada.")); }
        lock_queue(engine, session, tid, &queue)?;
        if !valid_message(&kind, &body) {
            let code = invalid_body_code(&kind);
            let (Some(side), Some(row)) = (peer, peer_row) else { return Err(error(code, "Corpo da mensagem inválido.")); };
            notify_invalid_body(engine, tid, &state, &queue, service, &contract, (side, row))?;
            record_receipt(engine, session, tid, db, existing_receipt, saved, key, &frame, true, Some(code))?;
            return Ok(Some(code));
        }
        let mut side = if let Some(side) = peer { side } else {
            let side = Endpoint { handle, peer: peer_handle, group: new_guid(), initiator: false, service: service.id,
                remote_service: frame.from_service.clone(), remote_broker: Some(*from.as_bytes()), contract: contract.id,
                lifetime: SqlValue::DateTime(frame.lifetime), sequence: 0, state: "CO".into(), timer: SqlValue::Null,
                id: *frame.dialog.as_bytes(), principal: service.principal_id, local_only: false, encryption_required: false,
                remote_transport: true, destination_bound: true };
            insert_indexed_row(engine, tid, &state.endpoints, &mut side.values())?;
            side
        };
        enqueue(engine, tid, &queue, &side, service, &Message { kind: &kind, contract: &contract, sequence: frame.sequence, body })?;
        if let Some(row) = peer_row.filter(|_| terminal) {
            receive_terminal(&mut side, &kind.name);
            store_endpoint(engine, tid, &state.endpoints, row, &side)?;
        }
        record_receipt(engine, session, tid, db, existing_receipt, saved, key, &frame, terminal, None).map(|()| None)
    });
    engine.close_session(&mut session);
    if let Some(code) = result? { return Err(error(code, refusal(code).1)); }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record_receipt(engine: &Engine, session: &SessionState, tid: TxnId, db: &str, table: Option<String>,
    saved: Option<StoredRow>, key: [SqlValue; 4], frame: &Frame, terminal: bool, refusal: Option<i32>) -> CasResult<()> {
    let receipt = match table {
        Some(key) => key,
        None => {
            let key = receipt_table(engine, session, tid, db)?;
            lock_wait(engine, session, tid, LockResource::Table(key.clone()), LockMode::IntentExclusive)?;
            key
        }
    };
    let mut values = Vec::from(key);
    let changed_at = saved.as_ref().and_then(|(_, _, row)| row.get(7)).and_then(ticks).unwrap_or(0).max(utc_ticks());
    values.extend([SqlValue::I64(frame.sequence), SqlValue::Bool(terminal), refusal.map_or(SqlValue::Null, SqlValue::I32),
        SqlValue::DateTime(changed_at), SqlValue::Bool(frame.initiator), SqlValue::Bool(frame.terminal())]);
    if let Some((rid, before, old)) = saved { update_indexed_row(engine, tid, &receipt, rid, &before, &old, &mut values) }
    else { insert_indexed_row(engine, tid, &receipt, &mut values) }
}

pub fn acknowledge_remote(engine: &Engine, sent: &RemoteSend, accepted: bool) -> CasResult<()> {
    acknowledge_remote_code(engine, sent, if accepted { 0 } else { -1 })
}

pub fn acknowledge_remote_code(engine: &Engine, sent: &RemoteSend, code: i32) -> CasResult<()> {
    let database = {
        let cat = engine.catalog.lock().unwrap();
        let mut databases = cat.list_databases().into_iter().filter(|db| db.broker.as_ref().is_some_and(|broker| broker.guid == sent.from));
        let Some(db) = databases.next().filter(|_| databases.next().is_none()) else { return Ok(()) };
        db.name
    };
    let mut session = engine.new_session();
    session.current_db.clone_from(&database);
    session.lock_timeout = 0;
    let result = with_dml_txn(engine, &mut session, |tid, session| {
        let state = broker_database(engine, session, tid, &database)?;
        if state.meta.guid != sent.from { return Ok(()); }
        let (mut side, stored) = match lock_endpoint(engine, session, tid, &database, &state, sent.handle) {
            Ok(found) => found,
            Err(CasError::Sql { number: 8426, .. }) => return Ok(()),
            Err(error) => return Err(error),
        };
        if !side.remote_transport || side.remote_broker != Some(*sent.to.as_bytes()) { return Ok(()); }
        let frame: Frame = serde_json::from_slice(&sent.frame)?;
        if side.id != *frame.dialog.as_bytes() || side.peer != *frame.receiver.as_bytes() { return Ok(()); }
        let Some((rid, before, old)) = sent_row(engine, &state.transmission, sent, &frame.kind)? else { return Ok(()) };
        if code == 0 {
            delete_indexed_row(engine, tid, &state.transmission, rid, before, &old)?;
            if !side.destination_bound || side.state == "SO" {
                side.destination_bound = true;
                if side.state == "SO" { side.state = "CO".into(); }
                store_endpoint(engine, tid, &state.endpoints, stored, &side)?;
            }
        } else {
            let (definitive, reason) = refusal(code);
            if definitive {
                for (rid, raw, values) in physical_transmission(engine, &state.transmission, sent.handle)? {
                    delete_indexed_row(engine, tid, &state.transmission, rid, raw, &values)?;
                }
                if selectable_endpoint(&side) && side.state != "ER" {
                    let service = service_by_id(&state, side.service)?;
                    let contract = contract_by_id(&state, side.contract)?;
                    reject_message(engine, session, tid, &state, &mut side, service, &contract, code, reason)?;
                    store_endpoint(engine, tid, &state.endpoints, stored, &side)?;
                }
            } else {
                let status = SqlValue::String(if code > 0 { format!("{code}: {reason}") } else { reason.into() });
                if old[11] == status { return Ok(()); }
                let mut values = old.clone();
                values[11] = status;
                update_indexed_row(engine, tid, &state.transmission, rid, &before, &old, &mut values)?;
            }
        }
        Ok(())
    });
    engine.close_session(&mut session);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limpeza_apaga_apenas_recibos_elegiveis_sem_ponta_apos_sete_dias() {
        let dir = std::env::temp_dir().join(format!("cassql_recibos_{}", Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let mut s = engine.new_session();
        engine.execute_in_session_strict(&mut s, "CREATE DATABASE d; USE d; CREATE QUEUE q; CREATE SERVICE svc ON QUEUE q ([DEFAULT])").unwrap();
        let now = utc_ticks();
        let seven_days = 7 * 24 * 60 * 60 * 10_000_000i64;
        let old = now - seven_days - 1;
        with_dml_txn(&engine, &mut s, |tid, s| {
            let key = receipt_table(&engine, s, tid, "d")?;
            for (id, sequence, time, initiator, terminal) in [(1, 1, now, true, false), (2, 1, old, true, false),
                (3, 0, old, true, false), (4, 0, old, false, false), (5, 0, old, true, true),
                (6, 1, now - seven_days, true, false)] {
                insert_indexed_row(&engine, tid, &key, &mut vec![SqlValue::Guid([11; 16]), SqlValue::Guid([12; 16]),
                    SqlValue::Guid([13; 16]), SqlValue::Guid([id; 16]), SqlValue::I64(sequence), SqlValue::Bool(terminal),
                    SqlValue::Null, SqlValue::DateTime(time), SqlValue::Bool(initiator), SqlValue::Bool(terminal)])?;
            }
            Ok(())
        }).unwrap();
        let receipts = engine.catalog.lock().unwrap().get_internal_table("d", RECEIPTS).unwrap().storage_key.clone();
        clean_receipts(&engine, &mut s, "d", old).unwrap();
        assert!(find_receipt(&engine, &receipts, [2; 16]).unwrap().is_some());
        clean_receipts(&engine, &mut s, "d", now).unwrap();
        for (id, keep) in [(1, true), (2, false), (3, true), (4, false), (5, false), (6, true)] {
            assert_eq!(find_receipt(&engine, &receipts, [id; 16]).unwrap().is_some(), keep);
        }
        engine.execute_in_session_strict(&mut s, "GRANT CONNECT TO public; GRANT SEND ON SERVICE::svc TO public").unwrap();
        engine.close_session(&mut s);
        let mut master = engine.new_session();
        engine.execute_in_session_strict(&mut master, "CREATE ENDPOINT e STATE = STARTED AS TCP (LISTENER_PORT = 4022) FOR SERVICE_BROKER (AUTHENTICATION = CERTIFICATE teste, ENCRYPTION = REQUIRED)").unwrap();
        let target = broker_database_metadata(&engine, "d").unwrap().meta.guid;
        let frame = Frame { dialog: Uuid::from_bytes([12; 16]), sender: Uuid::from_bytes([13; 16]), receiver: Uuid::from_bytes([2; 16]),
            initiator: true, from_service: "origem".into(), to_service: "svc".into(), contract: BROKER_DEFAULT.into(),
            kind: BROKER_DEFAULT.into(), sequence: 1, lifetime: now + seven_days, body: None };
        assert!(matches!(incoming_remote(&engine, "teste", Uuid::from_bytes([11; 16]), target, &serde_json::to_vec(&frame).unwrap()),
            Err(CasError::Sql { number: 8426, .. })));
        let replay = Frame { sequence: 0, ..frame };
        incoming_remote(&engine, "teste", Uuid::from_bytes([11; 16]), target, &serde_json::to_vec(&replay).unwrap()).unwrap();
        assert!(find_receipt(&engine, &receipts, [2; 16]).unwrap().is_some());
        engine.close_session(&mut master);
        drop(engine);
        let _ = std::fs::remove_dir_all(dir);
    }
}
