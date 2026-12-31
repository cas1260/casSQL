use super::*;
use super::sql_v4::{AgentEffect, Effects};
use cassql_catalog::{ConstraintKind, ReferentialAction};
use cassql_cluster::{SqlV4, SqlV4Body};
use cassql_exec::change_set;
use std::sync::atomic::{AtomicBool, Ordering};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Condvar, MutexGuard, Weak};

#[derive(Default)]
pub(super) struct Leader {
    local: Mutex<Local>,
    /// Último índice e ordinal usados em identidade Ledger. Trava própria: é tomada com o catálogo preso.
    ledger: Mutex<(u64, u16)>,
}

#[derive(Default)]
pub(super) struct Local {
    epoch: Option<LeaderEpoch>,
    transactions: HashMap<Uuid, Arc<Transaction>>,
    command: Option<(Uuid, LeaderEpoch)>,
    legacy: usize,
    invalidating: usize,
    /// Lotes em execução neste nó, com ou sem transação aberta.
    running: usize,
    image_until: Option<std::time::Instant>,
    image_retry_after: Option<std::time::Instant>,
}

pub(super) struct LegacyGuard<'a>(&'a Leader);

impl Drop for LegacyGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut local) = self.0.local.lock() { local.legacy -= 1; }
    }
}

/// Lote admitido: comando de estrutura e imagem esperam por ele, salvo enquanto o próprio lote espera um comando.
struct Execution { leader: Arc<Leader>, counted: Cell<bool> }

impl Execution {
    fn leave(&self) {
        if self.counted.replace(false) {
            if let Ok(mut local) = self.leader.local.lock() { local.running -= 1; }
        }
    }
}

impl Drop for Execution {
    fn drop(&mut self) { self.leave(); }
}

struct Transaction {
    engine: Arc<Engine>,
    epoch: LeaderEpoch,
    life: Weak<Uuid>,
    canceled: AtomicBool,
    decision: Mutex<Option<(Uuid, [u8; 32])>>,
    state: Mutex<TransactionState>,
    idle: Condvar,
    /// Preparou linhas do livro Ledger. Vale até a transação sair daqui, inclusive no 40511: outro preparo antes disso usaria a mesma posição.
    ledger: AtomicBool,
}

struct TransactionState {
    tid: Option<TxnId>,
    policy: u64,
    /// Gastos nos lotes anteriores desta transação.
    counters: BTreeMap<det::CounterKey, det::CounterChange>,
    /// Um lote usa a transação agora. Quem espera o log não conta: é o aplicador que a encerra.
    running: bool,
}

impl Transaction {
    /// O próximo lote da conexão assume a transação aberta.
    fn resume(&self, tid: Option<TxnId>) -> CasResult<()> {
        let mut state = self.state.lock().map_err(|_| unclean())?;
        if self.decision.lock().map_err(|_| unclean())?.is_some() { return Err(indeterminate()); }
        if self.canceled.load(Ordering::Acquire) || state.running || tid.is_none() || state.tid != tid { return Err(stale_transaction()); }
        state.running = true;
        Ok(())
    }

    fn release(&self) {
        if let Ok(mut state) = self.state.lock() { state.running = false; }
        self.idle.notify_all();
    }

    /// Fim do lote que deixou a transação aberta. `false`: ela foi cancelada enquanto o lote rodava, e quem chama a desfaz.
    fn park(&self) -> CasResult<bool> {
        let mut state = self.state.lock().map_err(|_| unclean())?;
        if self.canceled.load(Ordering::Acquire) { return Ok(false); }
        state.running = false;
        drop(state);
        self.idle.notify_all();
        Ok(true)
    }

    /// Espera o lote chegar a um ponto seguro. Quem cancela sinaliza antes.
    fn rollback(&self) -> CasResult<()> {
        let mut state = self.state.lock().map_err(|_| unclean())?;
        while state.running { state = self.idle.wait(state).map_err(|_| unclean())?; }
        self.rollback_locked(&mut state)
    }

    /// Desfaz a transação de uma conexão que acabou. `false`: o COMMIT já foi ao log, e só ele decide; desfazer aqui deixaria outra
    /// transação mudar as mesmas linhas antes de a entrada ser aplicada.
    fn discard(&self) -> CasResult<bool> {
        let mut state = self.state.lock().map_err(|_| unclean())?;
        while state.running { state = self.idle.wait(state).map_err(|_| unclean())?; }
        if self.decision.lock().map_err(|_| unclean())?.is_some() { return Ok(false); }
        self.rollback_locked(&mut state).map(|()| true)
    }

    /// Cancela sem esperar: `false` se um lote ainda roda, e ele desfaz ao terminar, ou se o COMMIT já foi ao log.
    fn discard_idle(&self) -> CasResult<bool> {
        let mut state = self.state.lock().map_err(|_| unclean())?;
        self.canceled.store(true, Ordering::Release);
        if state.running || self.decision.lock().map_err(|_| unclean())?.is_some() { return Ok(false); }
        self.rollback_locked(&mut state).map(|()| true)
    }

    fn rollback_locked(&self, state: &mut TransactionState) -> CasResult<()> {
        if let Some(tid) = state.tid {
            if change_set::is_open(&self.engine, tid) { change_set::rollback_local(&self.engine, tid)?; }
            state.tid = None;
        }
        *self.decision.lock().map_err(|_| unclean())? = None;
        Ok(())
    }
}

/// Um lote em execução na thread bloqueante. É por aqui que o motor abre e confirma transações.
struct Runner {
    owner: Backend,
    handle: tokio::runtime::Handle,
    epoch: LeaderEpoch,
    connection: Uuid,
    life: Weak<Uuid>,
    current: RefCell<Option<Arc<Transaction>>>,
    /// Contadores de transações que terminaram sem confirmar.
    spent: RefCell<Vec<det::CounterChange>>,
    /// O lote é só um ROLLBACK: mudança de permissão e falha ao levar contadores não o impedem.
    rollback: bool,
    execution: Execution,
    /// Passo do Agent que o próximo COMMIT conclui.
    effect: RefCell<Option<AgentEffect>>,
    /// Filas lidas por transações que a sessão desfez neste lote.
    poisoned: RefCell<Vec<String>>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        if let Some(work) = self.current.get_mut().take() { work.release(); }
    }
}

impl Runner {
    /// Encerra sem confirmar a transação corrente; os contadores dela ainda vão ao log.
    fn abandon(&self, work: &Arc<Transaction>) -> CasResult<()> {
        self.current.take();
        work.release();
        self.spent.borrow_mut().extend(std::mem::take(&mut work.state.lock().map_err(|_| unclean())?.counters).into_values());
        work.rollback()?;
        self.owner.machine.v4_leader.remove(self.connection, work)
    }

    /// Leva ao log as voltas de fila das transações que a sessão já desfez neste lote, antes do que vem depois delas.
    /// Sem isso, o que vem depois não começa. Recusada, a volta fica para o fim do lote; com destino incerto, não é reenviada.
    fn publish_poisoned(&self) -> CasResult<()> {
        let queues = self.poisoned.take();
        if queues.is_empty() { return Ok(()); }
        let effects = Effects { queues: queues.clone(), ..Default::default() };
        let policy = self.owner.node.sql_policy_index();
        let result = self.handle.block_on(self.owner.propose_effect(self.epoch, policy, Vec::new(), effects));
        if result.as_ref().is_err_and(|error| !matches!(error, CasError::Sql { number: 40511, .. })) { self.poisoned.replace(queues); }
        result
    }

    /// Uma transação Ledger por vez, do preparo ao desfecho: a posição no livro depende da anterior.
    fn reserve_ledger(&self, work: &Arc<Transaction>) -> CasResult<()> {
        let deadline = std::time::Instant::now() + PROPOSE_TIMEOUT;
        loop {
            change_set::Leader::check(self)?;
            {
                let local = self.owner.machine.v4_leader.local.lock().map_err(|_| unclean())?;
                if !local.transactions.values().any(|other| !Arc::ptr_eq(other, work) && other.ledger.load(Ordering::Acquire)) {
                    work.ledger.store(true, Ordering::Release);
                    return Ok(());
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(CasError::Sql { number: 40510, message: "Outra transação Ledger ainda aguarda o log. Nada foi gravado; repita.".into() });
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Envia o conjunto e espera a aplicação local, que confirma a transação.
    fn propose(&self, work: &Arc<Transaction>, session: &SessionState, tid: TxnId, counters: Vec<det::CounterChange>) -> CasResult<()> {
        let machine = &self.owner.machine;
        if change_set::touches_ledger(&work.engine, tid) {
            self.reserve_ledger(work)?;
            change_set::prepare_ledger(&work.engine, session, tid)?;
        }
        let mut set = change_set::capture(&work.engine, tid, counters, machine.v4_capture_limit)?;
        set.merge_counters(change_set::gather_identity_resets(&work.engine, session)?);
        let effects = Effects { agent: self.effect.take(), queues: change_set::take_received(&work.engine, tid), ..Default::default() };
        if set.is_empty() && effects.is_empty() {
            // Sem linha nem contador não há o que replicar; o undo está vazio e só restam travas.
            work.release();
            work.rollback()?;
            return machine.v4_leader.remove(self.connection, work);
        }
        let id = Uuid::new_v4();
        let policy_index = work.state.lock().map_err(|_| unclean())?.policy;
        let entry = SqlV4::new(id, self.epoch, SqlV4Body::Finish { committed: true, changes_json: serde_json::to_string(&set)?,
            policy_index, resources: effects.resources()? })?;
        let (send, receive) = oneshot::channel();
        machine.pending.lock().unwrap().insert(id, send);
        let _reply = PendingReply { pending: &machine.pending, id };
        *work.decision.lock().map_err(|_| unclean())? = Some((id, entry.digest()));
        // O aplicador encerra a transação: esperar o log ainda em execução travaria o nó.
        work.release();
        self.handle.block_on(self.owner.send_v4(entry, receive)).map(|_| ())
    }

    /// Conclui o passo do Agent sem linhas; os contadores que ele gastou seguem junto.
    fn settle(&self, effect: AgentEffect) -> CasResult<ExecResult> {
        let current = self.current.borrow().clone();
        if let Some(work) = current { self.abandon(&work)?; }
        let mut counters = self.spent.take();
        counters.extend(det::take_raft_v4_counters());
        let policy = self.owner.node.sql_policy_index();
        self.handle.block_on(self.owner.propose_effect(self.epoch, policy, counters, Effects { agent: Some(effect), ..Default::default() })).map(|()| ExecResult::default())
    }

    /// Volta a contar como lote. Sem conseguir, `check` encerra o que faltava dele.
    fn resume(&self) {
        let deadline = std::time::Instant::now() + PROPOSE_TIMEOUT;
        while self.life.strong_count() != 0 && self.owner.node.leader_epoch() == Some(self.epoch) && std::time::Instant::now() < deadline {
            match self.owner.enter_v4(false) {
                Ok(Ok(())) => { self.execution.counted.set(true); return; }
                Ok(Err(_)) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => return,
            }
        }
    }

    /// Fim do lote: guarda a transação que ficou aberta ou a encerra, e leva ao log os contadores que nenhum COMMIT levou.
    fn finish(&self, session: &mut SessionState, mut result: CasResult<ExecResult>, mut spent: Vec<det::CounterChange>) -> CasResult<ExecResult> {
        let rollback = self.rollback;
        let current = self.current.borrow().clone();
        if let Some(work) = current {
            let tid = work.state.lock().map_err(|_| unclean())?.tid;
            let lost = matches!(result, Err(CasError::RaftV4PolicyChanged | CasError::Sql { number: 976 | 1205 | 40512, .. }));
            if !lost && tid.is_some() && session.current_txn == tid && tid.is_some_and(|tid| change_set::is_open(&work.engine, tid)) {
                save_counter_changes(&mut *work.state.lock().map_err(|_| unclean())?, std::mem::take(&mut spent));
                if work.park()? {
                    self.current.take();
                    return result;
                }
                // Um COMMIT anterior do mesmo lote vale: o cliente recebe o que veio antes do erro.
                if let Ok(out) = std::mem::replace(&mut result, Err(stale_transaction())) { session.partial_out = Some(out); }
            }
            self.abandon(&work)?;
        }
        if session.current_txn.is_some() { change_set::complete_local_session(session, false); }
        let mut counters = self.spent.take();
        counters.extend(spent);
        let effects = Effects { queues: self.poisoned.take(), ..Default::default() };
        if counters.is_empty() && effects.is_empty() { return result; }
        // O número entregue em autocommit não pode sair de novo em outro líder: sem essa prova, a instrução não deu certo.
        let promised = !counters.is_empty() && result.is_ok() && !rollback;
        if matches!(result, Err(CasError::Sql { number: 40511, .. })) || self.owner.node.leader_epoch() != Some(self.epoch) {
            return if promised { Err(stale_transaction()) } else { result };
        }
        let policy = self.owner.node.sql_policy_index();
        match self.handle.block_on(self.owner.propose_effect(self.epoch, policy, counters, effects)) {
            Err(error) if promised => Err(error),
            Err(error) => { tracing::warn!(%error, "Consumo de transação desfeita não replicado no SQL Raft V4"); result }
            Ok(()) => result,
        }
    }
}

impl change_set::Leader for Runner {
    fn begin(&self, engine: &Engine, open: &mut dyn FnMut() -> CasResult<TxnId>) -> CasResult<TxnId> {
        // Um ROLLBACK no mesmo lote já encerrou a anterior no motor.
        let ended = self.current.borrow().clone();
        if let Some(work) = ended { self.abandon(&work)?; }
        self.publish_poisoned()?;
        let machine = &self.owner.machine;
        let deadline = std::time::Instant::now() + PROPOSE_TIMEOUT;
        loop {
            self.check()?;
            // O lote já foi admitido; só entradas legadas ou a época anterior ainda podem estar no motor.
            let reason = 'wait: {
                let gate = machine.gate.lock().map_err(|_| unclean())?;
                let mut local = machine.v4_leader.local.lock().map_err(|_| unclean())?;
                if local.epoch != Some(self.epoch) { return Err(stale_transaction()); }
                if local.legacy != 0 || !gate.transactions.is_empty() { break 'wait AdmissionWait::Legacy; }
                if local.invalidating != 0 { break 'wait AdmissionWait::Epoch; }
                if local.transactions.contains_key(&self.connection) { return Err(indeterminate()); }
                self.owner.node.admit_new_sql_v4()?;
                let policy = self.owner.node.sql_policy_index();
                let tid = open()?;
                let work = Arc::new(Transaction { engine: machine.engine()?, epoch: self.epoch, life: self.life.clone(), canceled: false.into(),
                    decision: Mutex::default(), idle: Condvar::new(), ledger: false.into(),
                    state: Mutex::new(TransactionState { tid: Some(tid), policy, counters: BTreeMap::new(), running: true }) });
                debug_assert!(std::ptr::eq(engine, &*work.engine));
                local.transactions.insert(self.connection, work.clone());
                self.current.replace(Some(work));
                return Ok(tid);
            };
            if std::time::Instant::now() >= deadline { return Err(reason.expired()); }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn commit(&self, _engine: &Engine, session: &SessionState, tid: TxnId) -> CasResult<()> {
        let work = self.current.borrow().clone().ok_or_else(stale_transaction)?;
        let counters = {
            let mut state = work.state.lock().map_err(|_| unclean())?;
            save_counter_changes(&mut state, det::take_raft_v4_counters());
            state.counters.values().copied().collect()
        };
        match self.check().and_then(|()| self.propose(&work, session, tid, counters)) {
            Ok(()) => { self.current.take(); Ok(()) }
            Err(error @ CasError::Sql { number: 40511, .. }) => { self.current.take(); Err(error) }
            // A condenada continua aberta até o ROLLBACK, como no SQL Server.
            Err(error @ CasError::Sql { number: 3930, .. }) => Err(error),
            Err(error) => {
                self.abandon(&work)?;
                if session.current_txn.is_some() && matches!(error, CasError::Sql { number: 976, .. }) { return Err(stale_transaction()); }
                Err(error)
            }
        }
    }

    fn check_call(&self) -> CasResult<()> {
        change_set::Leader::check(self)?;
        if self.owner.machine.tds_admission.try_read().is_err() {
            return Err(CasError::Sql { number: 976,
                message: "Chamada C# interrompida pelo encerramento ou pela cópia de estado deste nó; a instrução não foi gravada.".into() });
        }
        Ok(())
    }

    fn poisoned(&self, queues: Vec<String>) { self.poisoned.borrow_mut().extend(queues); }

    fn idle(&self, duration: Duration) {
        if self.current.borrow().is_some() { return std::thread::sleep(duration); }
        self.execution.leave();
        std::thread::sleep(duration);
        self.resume();
    }

    fn ledger_transaction(&self) -> CasResult<u64> {
        let applied = self.owner.node.status().applied.ok_or_else(stale_transaction)?;
        self.owner.machine.v4_leader.next_ledger_transaction(applied)
    }

    fn define(&self, engine: &Engine, session: &SessionState, stmt: &Statement, sql: &str) -> CasResult<ExecResult> {
        // Um ROLLBACK no mesmo lote já encerrou a transação no motor; o comando espera que ela saia daqui.
        let ended = self.current.borrow().clone();
        if let Some(work) = ended { self.abandon(&work)?; }
        self.publish_poisoned()?;
        let candidate = definition(stmt, sql)?;
        // Quem não tem permissão não faz o cluster esperar as transações abertas.
        cassql_exec::sec::precheck_definition(engine, session, &candidate)?;
        let inspections = if cluster_clr::definition(&candidate) {
            let mut caller = SessionState { session_id: session.session_id, login_name: session.login_name.clone(),
                cluster_principal_id: session.cluster_principal_id, current_db: session.current_db.clone(), ..Default::default() };
            cassql_exec::clr_raft::prepare_ddl(engine, &mut caller, &candidate)?
        } else { Vec::new() };
        self.execution.leave();
        let result = self.handle.block_on(self.owner.command_owned(self.life.clone(), session, self.epoch, sql.to_owned(), &candidate, inspections));
        self.resume();
        result
    }

    fn check(&self) -> CasResult<()> {
        if !self.execution.counted.get() || self.life.strong_count() == 0 || self.owner.node.leader_epoch() != Some(self.epoch) { return Err(stale_transaction()); }
        if let Some(work) = self.current.borrow().as_ref() {
            if work.canceled.load(Ordering::Acquire) { return Err(stale_transaction()); }
            if !self.rollback && work.state.lock().map_err(|_| unclean())?.policy != self.owner.node.sql_policy_index() { return Err(CasError::RaftV4PolicyChanged); }
        }
        Ok(())
    }
}

impl Leader {
    /// Quem emite no índice i só confirma depois de i, e outro líder só atende depois de aplicar essa entrada: não repete.
    /// Comandos usam a metade baixa dos ordinais do próprio índice.
    fn next_ledger_transaction(&self, applied: u64) -> CasResult<u64> {
        let mut last = self.ledger.lock().map_err(|_| unclean())?;
        *last = if applied > last.0 { (applied, 0) } else {
            (last.0, last.1.checked_add(1).filter(|&ordinal| ordinal < 0x8000).ok_or_else(|| CasError::Sql { number: 40510,
                message: "Transações Ledger demais aguardando o log. Nada foi gravado; repita.".into() })?)
        };
        Ok(det::RAFT_TXN_ID_BASE + (last.0 << 16) + 0x8000 + u64::from(last.1))
    }

    pub(super) fn snapshot_guard(&self) -> std::io::Result<Option<MutexGuard<'_, Local>>> {
        match self.local.try_lock() {
            Ok(mut local) if local.transactions.is_empty() && local.command.is_none() && local.legacy == 0 && local.invalidating == 0 && local.running == 0 => {
                local.image_until = None;
                Ok(Some(local))
            }
            Ok(mut local) => {
                let now = std::time::Instant::now();
                if local.image_retry_after.is_none_or(|after| now >= after) {
                    local.image_until = Some(now + Duration::from_millis(500));
                    local.image_retry_after = Some(now + Duration::from_secs(2));
                }
                Ok(None)
            }
            Err(std::sync::TryLockError::WouldBlock) => Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => Err(std::io::Error::other("admissão SQL Raft V4 indisponível")),
        }
    }

    // Primeiro sinalize todos. Um executor em espera de linha sai pelo callback de lock, sem esperar o aplicador.
    pub(super) fn observe_epoch(&self, epoch: LeaderEpoch) -> CasResult<()> {
        self.invalidate(Some(epoch), false)
    }

    pub(super) fn tracks_epoch(&self) -> bool {
        self.local.lock().is_ok_and(|local| local.epoch.is_some())
    }

    pub(super) fn clear_counter_epoch(&self, engine: &Engine, epoch: Option<LeaderEpoch>) -> CasResult<()> {
        let local = self.local.lock().map_err(|_| unclean())?;
        let changed = match (local.epoch, epoch) {
            (Some(current), Some(next)) => (current.term, current.node_id) < (next.term, next.node_id),
            (Some(_), None) => true,
            _ => false,
        };
        if changed && local.transactions.is_empty() {
            engine.catalog.lock().map_err(|_| unclean())?.clear_pending_raft_counters();
        }
        Ok(())
    }

    pub(super) fn sweep(&self, epoch: Option<LeaderEpoch>) -> CasResult<()> {
        self.invalidate(epoch, true)
    }

    /// Uma entrada de comando legada pode ter sido admitida antes da barreira V4.
    /// Cancela a especulação antes de executar nesse mesmo heap; desfechos posteriores são comparados com o índice novo.
    pub(super) fn before_legacy(&self) -> CasResult<LegacyGuard<'_>> {
        let mut local = self.local.lock().map_err(|_| unclean())?;
        local.legacy += 1;
        let guard = LegacyGuard(self);
        let transactions: Vec<_> = local.transactions.iter().map(|(&id, work)| {
            work.canceled.store(true, Ordering::Release);
            (id, work.clone())
        }).collect();
        drop(local);
        for (id, work) in transactions {
            work.rollback()?;
            self.remove(id, &work)?;
        }
        Ok(guard)
    }

    fn invalidate(&self, epoch: Option<LeaderEpoch>, abandoned: bool) -> CasResult<()> {
        let mut local = self.local.lock().map_err(|_| unclean())?;
        if let (Some(next), Some(current)) = (epoch, local.epoch) {
            // Aplicação atrasada do termo anterior não pode abortar sessões de uma época mais nova.
            if (next.term, next.node_id) < (current.term, current.node_id) { return Ok(()); }
        }
        if local.command.is_some_and(|(_, old)| Some(old) != epoch) { local.command = None; }
        if epoch.is_some() { local.epoch = epoch; }
        let invalid: Vec<_> = local.transactions.iter().filter_map(|(&id, work)| {
            let lost = Some(work.epoch) != epoch;
            let orphan = abandoned && work.life.strong_count() == 0 && work.decision.lock().is_ok_and(|decision| decision.is_none());
            (lost || orphan).then(|| { work.canceled.store(true, Ordering::Release); (id, work.clone()) })
        }).collect();
        local.invalidating += invalid.len();
        drop(local);
        for (id, work) in invalid {
            if Some(work.epoch) == epoch && !work.discard()? {
                self.local.lock().map_err(|_| unclean())?.invalidating -= 1;
                continue;
            }
            work.rollback()?;
            if Some(work.epoch) != epoch { work.engine.catalog.lock().map_err(|_| unclean())?.clear_pending_raft_counters(); }
            self.remove(id, &work)?;
            self.local.lock().map_err(|_| unclean())?.invalidating -= 1;
        }
        Ok(())
    }

    /// A conexão acabou ou foi reciclada. `false`: há um COMMIT dela ainda sem desfecho.
    pub(super) fn release(&self, connection: Uuid) -> CasResult<bool> {
        let Some(work) = self.local.lock().map_err(|_| unclean())?.transactions.get(&connection).cloned() else { return Ok(true); };
        work.canceled.store(true, Ordering::Release);
        if !work.discard()? { return Ok(false); }
        self.remove(connection, &work).map(|()| true)
    }

    /// A transação aberta da conexão ainda vale nesta época.
    pub(super) fn holds(&self, connection: Uuid, epoch: Option<LeaderEpoch>) -> CasResult<bool> {
        Ok(self.local.lock().map_err(|_| unclean())?.transactions.get(&connection)
            .is_some_and(|work| Some(work.epoch) == epoch && !work.canceled.load(Ordering::Acquire)))
    }

    fn remove(&self, connection: Uuid, work: &Arc<Transaction>) -> CasResult<()> {
        let mut local = self.local.lock().map_err(|_| unclean())?;
        if local.transactions.get(&connection).is_some_and(|current| Arc::ptr_eq(current, work)) {
            local.transactions.remove(&connection);
        }
        Ok(())
    }

    pub(super) fn resolve_local(&self, entry: &SqlV4, accepted: bool) -> CasResult<bool> {
        let work: Vec<_> = self.local.lock().map_err(|_| unclean())?.transactions.iter()
            .filter(|(_, work)| work.epoch == entry.epoch()).map(|(&id, work)| (id, work.clone())).collect();
        for (connection, work) in work {
            // Só espera a sessão cujo desfecho foi preparado. As demais podem aguardar uma trava desta transação.
            let Some((id, digest)) = *work.decision.lock().map_err(|_| unclean())? else { continue; };
            if id != entry.id() { continue; }
            if digest != entry.digest() { return Err(CasError::Storage("Desfecho Raft V4 diverge da proposta local.".into())); }
            let mut state = work.state.lock().map_err(|_| unclean())?;
            if *work.decision.lock().map_err(|_| unclean())? != Some((id, digest)) { continue; }
            let Some(tid) = state.tid else { continue; };
            if accepted {
                change_set::confirm_local(&work.engine, &SessionState::default(), tid)?;
                state.tid = None;
                *work.decision.lock().map_err(|_| unclean())? = None;
            } else {
                work.rollback_locked(&mut state)?;
            }
            drop(state);
            self.remove(connection, &work)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn command_applied(&self, id: Uuid) {
        if let Ok(mut local) = self.local.lock() {
            if local.command.is_some_and(|(command, _)| command == id) { local.command = None; }
        }
    }

    pub(super) fn busy(&self) -> CasResult<bool> {
        let local = self.local.lock().map_err(|_| unclean())?;
        Ok(!local.transactions.is_empty() || local.command.is_some() || local.running != 0)
    }

    pub(super) fn image_window_ready(&self) -> bool {
        self.local.try_lock().is_ok_and(|local| local.image_until.is_some_and(|until| std::time::Instant::now() < until)
            && local.transactions.is_empty() && local.command.is_none() && local.legacy == 0 && local.invalidating == 0 && local.running == 0)
    }
}

fn divide() -> CasError {
    CasError::Sql { number: 40510, message: "A gravação excedeu o limite do SQL Raft V4. Divida em transações menores.".into() }
}

fn use_smaller_scope() -> CasError {
    CasError::Sql { number: 40510, message: "Definição ou opção fora do que o SQL Raft V4 replica; nada foi gravado por ela.".into() }
}

fn oversized(error: &CasError) -> bool {
    matches!(error, CasError::RaftV4TooLarge)
}

fn has_newid(sql: &str) -> bool {
    cassql_sql_lexer::tokenize(sql).map_or(true, |tokens| tokens.iter().any(|token| {
        matches!(token, Token::Ident(name) | Token::QuotedIdent(name) if name.eq_ignore_ascii_case("newid"))
    }))
}

fn adds_identity(constraint: &ColumnConstraint) -> bool {
    match constraint {
        ColumnConstraint::Identity { .. } => true,
        ColumnConstraint::Named { constraint, .. } => adds_identity(constraint),
        _ => false,
    }
}

fn target_table(stmt: &Statement) -> Option<&ObjectName> {
    match stmt {
        Statement::Insert { table, .. } | Statement::Update { target: table, .. } | Statement::Delete { target: table, .. }
        | Statement::TruncateTable { table } => Some(table),
        _ => None,
    }
}

fn session_statement(stmt: &Statement) -> bool {
    let temp = |name: &ObjectName| name.parts.len() == 1 && name.name().starts_with(['#', '@']);
    match stmt {
        Statement::Query(_) | Statement::Declare { .. } | Statement::SetVariable { .. } => true,
        Statement::SetOption(SetOption::OnOff { option, .. }) => matches!(option.to_ascii_uppercase().as_str(), "XACT_ABORT" | "NOCOUNT"),
        Statement::SetOption(SetOption::IdentityInsert { table: name, .. }) => table(name),
        Statement::SetOption(SetOption::Other { option, .. }) => option.eq_ignore_ascii_case("LOCK_TIMEOUT"),
        Statement::CreateTable { name, .. } => temp(name),
        Statement::DropTable { names, .. } => names.iter().all(temp),
        _ => target_table(stmt).is_some_and(temp),
    }
}

pub(super) fn counter_command(stmt: &Statement) -> bool {
    match stmt {
        Statement::CreateSequence { name, .. } | Statement::AlterSequence { name, .. } => table(name),
        Statement::DropSequence { names, .. } => names.iter().all(table),
        Statement::Dbcc { command, args, options } => command.eq_ignore_ascii_case("CHECKIDENT") && options.is_empty()
            && matches!(args.as_slice(), [Expr::Literal(Literal::String(_) | Literal::NString(_)), Expr::Literal(Literal::String(_) | Literal::NString(_)) | Expr::Identifier(_), value]
                if constant(value, &HashSet::new())),
        _ => false,
    }
}

/// Chamadas de sistema que gravam em todos os nós.
pub(super) fn exec_command(stmt: &Statement) -> bool {
    agent_command(stmt) || cluster_resources::ledger_procedure(stmt) == Some(LedgerProcedure::Digest)
}

pub(super) fn agent_command(stmt: &Statement) -> bool {
    raft_agent_call(stmt).is_some_and(|(name, _)| name != "sp_help_jobhistory")
}

/// Definições que cada nó executa pelo próprio motor, com o mesmo texto, instante e identidade.
pub(super) fn catalog_command(stmt: &Statement) -> bool {
    counter_command(stmt) || change_set::module_definition(stmt) || cluster_resources::broker_definition(stmt) || cluster_clr::definition(stmt)
}

fn save_counter_changes(state: &mut TransactionState, changes: Vec<det::CounterChange>) {
    for change in changes {
        if state.counters.get(&change.key).is_none_or(|previous| change.is_newer_than(previous.order)) {
            state.counters.insert(change.key, change);
        }
    }
}

/// Gravação única em tabela permanente: uma só transação, que pode ser repetida se nada dela foi confirmado.
fn single_dml(sql: &str) -> bool {
    cassql_sql_parser::parse_sql(sql).is_ok_and(|batch| matches!(batch.as_slice(), [stmt] if target_table(stmt).is_some() && !session_statement(stmt)))
}

/// O que o cliente pediu: um lote de texto ou uma chamada RPC, com os tipos declarados no TDS.
#[derive(Clone)]
pub(super) enum Request {
    Batch(String),
    Rpc { name: String, params: Vec<(Option<String>, SqlValue, bool)>, types: Vec<cassql_types::SqlType> },
    /// Passo do Agent: uma transação, com o avanço do job na mesma entrada do log.
    Agent { job: Uuid, run: Uuid, step: u32 },
    /// Entrega, prazo, temporizador ou ativação do Broker.
    Broker(cassql_exec::broker_raft::Work),
}

impl Request {
    /// Uma só gravação em autocommit: se foi recusada, nada dela foi confirmado, e pode ser repetida.
    fn repeatable(&self) -> bool {
        match self {
            Self::Batch(sql) => single_dml(sql),
            Self::Rpc { name, params, .. } => name.rsplit('.').next().is_some_and(|name| name.eq_ignore_ascii_case("sp_executesql"))
                && matches!(cassql_exec::procedural::dynamic_statement(params), Some(SqlValue::String(sql)) if single_dml(sql)),
            // O próximo tick lê o cursor confirmado e decide.
            Self::Agent { .. } | Self::Broker(_) => false,
        }
    }

    fn rollback(&self) -> bool {
        let Self::Batch(sql) = self else { return false; };
        // O texto que o JDBC envia no rollback().
        let jdbc = sql.split_whitespace().map(str::to_ascii_uppercase).collect::<Vec<_>>().join(" ") == "IF @@TRANCOUNT > 0 ROLLBACK TRAN";
        jdbc || cassql_sql_parser::parse_sql(sql).is_ok_and(|batch| matches!(batch.as_slice(), [Statement::Rollback { .. }]))
    }

    fn run(&self, engine: &Engine, session: &mut SessionState, runner: &Runner) -> CasResult<ExecResult> {
        match *self {
            Self::Batch(ref sql) => engine.execute_in_session(session, sql),
            Self::Rpc { ref name, ref params, ref types } => engine.execute_typed_rpc(session, name, params, types),
            Self::Broker(ref work) => cassql_exec::broker_raft::apply_work(engine, session, work, cluster_resources::activation_body)
                .map(|()| ExecResult::default()),
            Self::Agent { job, run, step } => {
                let Some(work) = engine.agent.lock().map_err(|_| unclean())?.raft_job_step(job, run, step)? else { return Ok(ExecResult::default()); };
                let done = |status| AgentEffect::Step { job, run, step, status, seed: DetSeed::fresh() };
                let result = authorize_agent(engine, &work.owner, work.principal_id).and_then(|()| {
                    det::raft_sql_v3_scope(0, || validated_agent_step(engine, &work.command))?;
                    engine.execute_in_session_strict(session, "BEGIN TRANSACTION")?;
                    engine.execute_in_session_strict(session, &work.command)?;
                    runner.effect.replace(Some(done(JobRunStatus::Succeeded)));
                    engine.execute_in_session_strict(session, "COMMIT TRANSACTION")
                });
                runner.effect.take();
                match result {
                    // Desfecho do log ou falha deste nó: não é erro do passo.
                    Ok(_) | Err(CasError::RaftV4PolicyChanged | CasError::Io(_) | CasError::Storage(_) | CasError::Serde(_)
                        | CasError::Sql { number: 976 | 40511 | 40512, .. }) => result,
                    Err(_) => {
                        if session.current_txn.is_some() { engine.execute_in_session_strict(session, "ROLLBACK TRANSACTION")?; }
                        runner.settle(done(JobRunStatus::Failed))
                    }
                }
            }
        }
    }
}

/// Confere a definição que vai ao log como comando.
fn definition(stmt: &Statement, sql: &str) -> CasResult<Statement> {
    if catalog_command(stmt) { return Ok(stmt.clone()); }
    let candidate = validate_versioned_batch(sql, None, false, &mut SessionState::default(), false, true, true)?;
    if cluster_resources::table_ddl_v3(&candidate) || matches!(candidate, Statement::CreateDatabase { .. }) || security_statement(&candidate)
        || cluster_resources::database_v3(&candidate, sql) || exec_command(&candidate) { return Ok(candidate); }
    Err(use_smaller_scope())
}

struct CommandBarrier<'a> { leader: &'a Leader, id: Uuid, sent: bool }

impl Drop for CommandBarrier<'_> {
    fn drop(&mut self) {
        if !self.sent { self.leader.command_applied(self.id); }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdmissionWait { Command, Legacy, Epoch, Snapshot }

impl Local {
    fn waiting(&self) -> Option<AdmissionWait> {
        if self.command.is_some() { Some(AdmissionWait::Command) }
        else if self.legacy != 0 { Some(AdmissionWait::Legacy) }
        else if self.invalidating != 0 { Some(AdmissionWait::Epoch) }
        else if self.image_until.is_some_and(|until| std::time::Instant::now() < until) { Some(AdmissionWait::Snapshot) }
        else { None }
    }
}

impl AdmissionWait {
    fn expired(self) -> CasError {
        let cause = match self {
            Self::Command => "um comando Raft está em andamento",
            Self::Legacy => "há uma operação ou transação legada aberta",
            Self::Epoch => "o nó ainda está desfazendo a época anterior",
            Self::Snapshot => "a imagem local ou o encerramento pausou novas transações",
        };
        CasError::Sql { number: 40510, message: format!("Admissão SQL Raft V4 expirou: {cause}. Repita a instrução.") }
    }
}

fn referenced<'a>(cat: &'a cassql_catalog::CatalogManager, table: &'a cassql_catalog::TableMeta) -> impl Iterator<Item = &'a ConstraintKind> {
    cat.all_tables_in_db(&table.database).flat_map(|child| &child.constraints).filter_map(|constraint| {
        match &constraint.kind {
            kind @ ConstraintKind::ForeignKey { ref_schema, ref_table, .. }
                if ref_schema.eq_ignore_ascii_case(&table.schema) && ref_table.eq_ignore_ascii_case(&table.name) => Some(kind),
            _ => None,
        }
    })
}

pub(super) fn safe_fallback(engine: &Engine, database: &str, stmt: &Statement, sql: &str) -> CasResult<()> {
    let assignments = match stmt {
        Statement::Update { assignments, .. } => assignments.as_slice(),
        Statement::Delete { .. } => &[],
        _ => return Err(divide()),
    };
    if has_newid(sql) { return Err(divide()); }
    let name = target_table(stmt).ok_or_else(divide)?;
    if !table(name) { return Err(divide()); }
    let cat = engine.catalog.lock().map_err(|_| unclean())?;
    let table = cat.get_table_in_db(database, "dbo", name.name()).ok_or_else(divide)?;
    if table.ledger.is_some() || !cat.list_triggers_for_table(database, &table.schema, &table.name).is_empty()
        || table.indexes.iter().any(|index| index.is_unique && index.filter_expr.is_some())
        || table.columns.iter().any(|column| column.clr_type.is_some() || column.computed_expr.is_some())
        || referenced(&cat, table).any(|kind| matches!(kind, ConstraintKind::ForeignKey { on_delete, on_update, .. }
            if *on_delete != ReferentialAction::NoAction || *on_update != ReferentialAction::NoAction)) {
        return Err(divide());
    }
    let changed = |column: &str| assignments.iter().any(|item| item.target.name().eq_ignore_ascii_case(column));
    if table.indexes.iter().any(|index| index.columns.iter().any(|column| changed(&column.name)
        || table.columns.iter().any(|meta| meta.name.eq_ignore_ascii_case(&column.name) && meta.computed_expr.is_some()))
        || index.include_columns.iter().any(|name| changed(name)))
        || table.constraints.iter().any(|constraint| match &constraint.kind {
            ConstraintKind::PrimaryKey { columns, .. } | ConstraintKind::Unique { columns, .. } => columns.iter().any(|column| changed(column)),
            _ => false,
        }) || referenced(&cat, table).any(|kind| match kind {
            ConstraintKind::ForeignKey { ref_columns, .. } => ref_columns.iter().any(|column| changed(column)),
            _ => false,
        }) { return Err(divide()); }
    Ok(())
}

pub(super) fn validate_command(engine: &Engine, database: &str, stmt: &Statement, sql: &str) -> CasResult<()> {
    match stmt {
        Statement::Update { .. } | Statement::Delete { .. } => safe_fallback(engine, database, stmt, sql),
        Statement::AlterTable { name, actions } => {
            use cassql_sql_parser::AlterTableAction::AddColumn;
            // NEWID() dá um valor por linha: em tabela preenchida, cada nó o entregaria a uma linha diferente.
            let newid = has_newid(sql);
            let changes_order = actions.iter().any(|action| matches!(action, AddColumn { column, with_values }
                if column.constraints.iter().any(adds_identity)
                    || newid && (*with_values || column.constraints.contains(&ColumnConstraint::NotNull))));
            let cat = engine.catalog.lock().map_err(|_| unclean())?;
            let populated = if let Some(table) = cat.get_table_in_db(database, "dbo", name.name()).filter(|_| changes_order) {
                cat.storage_ref().table_has_rows(&table.storage_key)?
            } else { false };
            if populated {
                return Err(CasError::Sql { number: 40510, message: "DDL que gera valores em tabela preenchida depende da ordem física. Crie uma tabela vazia e migre os dados com INSERT.".into() });
            }
            Ok(())
        }
        Statement::Insert { .. } => Err(use_smaller_scope()),
        _ => Ok(()),
    }
}

impl Backend {
    fn v4_worker(&self) -> Self {
        Self { node: self.node.clone(), machine: self.machine.clone(), routing: None, sharding: None }
    }

    /// O nó vai parar: desfaz o que está aberto e pede que os lotes em execução parem. A sessão recebe 40512. Uma tarefa por
    /// transação: se a parada for recusada no meio, no máximo a que já começou termina, e a que ainda não começou desiste.
    pub(super) async fn release_open_v4(&self) -> CasResult<()> {
        let open: Vec<_> = self.machine.v4_leader.local.lock().map_err(|_| unclean())?.transactions.iter().map(|(&id, work)| (id, work.clone())).collect();
        // Some junto com esta espera, quando o prazo da parada vence.
        let attempt = Arc::new(());
        for (connection, work) in open {
            let (machine, waiting) = (self.machine.clone(), Arc::downgrade(&attempt));
            tokio::task::spawn_blocking(move || {
                if waiting.strong_count() == 0 { return Ok(()); }
                if work.discard_idle()? { machine.v4_leader.remove(connection, &work)?; }
                Ok::<_, CasError>(())
            }).await.map_err(|_| unclean())??;
        }
        Ok(())
    }

    pub(super) async fn execute_v4(&self, life: &Arc<Uuid>, session: &mut SessionState, sql: String) -> CasResult<ExecResult> {
        self.request_v4(life, session, Request::Batch(sql)).await
    }

    pub(super) async fn request_v4(&self, life: &Arc<Uuid>, session: &mut SessionState, request: Request) -> CasResult<ExecResult> {
        let result = self.retry_v4(life, session, request).await;
        // O descritor TDS só é comparado dentro da própria conexão.
        session.cluster_txn_index = session.current_txn.map(|tid| tid.0);
        result
    }

    async fn retry_v4(&self, life: &Arc<Uuid>, session: &mut SessionState, request: Request) -> CasResult<ExecResult> {
        let once = session.current_txn.is_some() || !request.repeatable();
        let mut attempt = 1;
        loop {
            let result = self.request_v4_once(life, session, &request).await;
            if !repeats(once, attempt, &result) { return result; }
            attempt += 1;
        }
    }

    async fn request_v4_once(&self, life: &Arc<Uuid>, session: &mut SessionState, request: &Request) -> CasResult<ExecResult> {
        let Some(epoch) = self.node.leader_epoch() else {
            if session.current_txn.is_some() {
                change_set::complete_local_session(session, false);
                let machine = self.machine.clone();
                tokio::task::spawn_blocking(move || machine.v4_leader.sweep(None)).await.map_err(|_| unclean())??;
                return Err(stale_transaction());
            }
            return Err(not_leader());
        };
        if !self.node.sql_v4_enabled() { return Err(CasError::Sql { number: 40510, message: format!(
            "Execute {} após atualizar os nós e fazer backup. Não há volta sem backup.", cassql_cluster::ENABLE_SQL_V4_COMMAND) }); }
        self.node.require_sql_v4_image()?;
        let read = self.node.authorize_read(PROPOSE_TIMEOUT).await;
        if self.node.leader_epoch() != Some(epoch) {
            if session.current_txn.is_some() {
                change_set::complete_local_session(session, false);
                return Err(stale_transaction());
            }
            return Err(not_leader());
        }
        read?;
        let principal = authenticated_id(session)?;
        let engine = self.machine.engine()?;
        engine.auth.authorize_cluster_login(&session.login_name, Some(principal))?;
        let machine = self.machine.clone();
        let active = engine.clone();
        tokio::task::spawn_blocking(move || {
            machine.v4_leader.clear_counter_epoch(&active, Some(epoch))?;
            machine.v4_leader.observe_epoch(epoch)
        }).await.map_err(|_| unclean())??;
        let existing = self.machine.v4_leader.local.lock().map_err(|_| unclean())?.transactions.get(life.as_ref()).cloned();
        let explicit = session.current_txn.is_some();
        if explicit && existing.as_ref().is_none_or(|work| work.epoch != epoch || work.canceled.load(Ordering::Acquire)) {
            change_set::complete_local_session(session, false);
            return Err(stale_transaction());
        }
        if !explicit && existing.is_some() { return Err(indeterminate()); }
        let result = self.run_v4(life, session, epoch, request.clone()).await;
        if !result.as_ref().is_err_and(oversized) { return result; }
        // O comando repete o texto em todos os nós: parâmetros de RPC não fazem parte dele.
        let Request::Batch(sql) = request else { return Err(divide()); };
        if explicit || session.implicit_transactions || !single_dml(sql) || session.row_limit != 0 || session.date_first != 7
            || !matches!(session.date_format.as_str(), "" | "mdy") { return Err(divide()); }
        let candidate = validate_versioned_batch(sql, None, false, &mut SessionState::default(), false, true, true)?;
        self.command_v4(life, session, epoch, sql.clone(), &candidate).await
    }
}

impl Backend {
    /// Conta mais um lote. Quem já tem transação aberta passa à frente do comando e da imagem, que esperam por ela.
    fn enter_v4(&self, explicit: bool) -> CasResult<Result<(), AdmissionWait>> {
        // O encerramento pausa a admissão e espera as transações abertas: elas ainda precisam do COMMIT.
        let admission = self.machine.tds_admission.try_read();
        if !explicit && admission.is_err() { return Ok(Err(AdmissionWait::Snapshot)); }
        let mut local = self.machine.v4_leader.local.lock().map_err(|_| unclean())?;
        if let Some(reason) = local.waiting().filter(|_| !explicit) { return Ok(Err(reason)); }
        local.running += 1;
        Ok(Ok(()))
    }

    async fn admit_v4(&self, epoch: LeaderEpoch, explicit: bool) -> CasResult<Execution> {
        let deadline = tokio::time::Instant::now() + PROPOSE_TIMEOUT;
        loop {
            if self.node.leader_epoch() != Some(epoch) { return Err(if explicit { stale_transaction() } else { not_leader() }); }
            let entered = self.enter_v4(explicit)?;
            let Err(reason) = entered else { return Ok(Execution { leader: self.machine.v4_leader.clone(), counted: Cell::new(true) }); };
            if tokio::time::Instant::now() >= deadline { return Err(reason.expired()); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Executa na sessão real da conexão, movida para a thread bloqueante e devolvida no fim.
    async fn run_v4(&self, life: &Arc<Uuid>, session: &mut SessionState, epoch: LeaderEpoch, request: Request) -> CasResult<ExecResult> {
        let execution = self.admit_v4(epoch, session.current_txn.is_some()).await?;
        // Se o chamador cair no meio, a limpeza da conexão ainda precisa saber de quem era a sessão.
        let left = SessionState { session_id: session.session_id, login_name: session.login_name.clone(), cluster_principal_id: session.cluster_principal_id,
            current_db: session.current_db.clone(), current_txn: session.current_txn, trancount: session.trancount, ..Default::default() };
        let mut owned = std::mem::replace(session, left);
        let (owner, handle, connection, life) = (self.v4_worker(), tokio::runtime::Handle::current(), **life, Arc::downgrade(life));
        let (latest, result) = tokio::task::spawn_blocking(move || {
            let result = owner.run_owned(&mut owned, (epoch, connection, life), handle, execution, &request);
            (owned, result)
        }).await.map_err(|_| indeterminate())?; // pânico: a sessão se perdeu e um COMMIT pode ter entrado
        *session = latest;
        result
    }

    fn run_owned(self, session: &mut SessionState, (epoch, connection, life): (LeaderEpoch, Uuid, Weak<Uuid>), handle: tokio::runtime::Handle,
        execution: Execution, request: &Request) -> CasResult<ExecResult> {
        let engine = self.machine.engine()?;
        // No Agent, identidade recusada é falha do passo, conferida por ele.
        if !matches!(request, Request::Agent { .. } | Request::Broker(_)) {
            session.user_databases_refused = availability::refusal(&engine, &self.node, session.read_intent)?;
            cassql_exec::procedural::authorize_raft_database(&engine, session, &session.current_db)?;
        }
        let current = self.machine.v4_leader.local.lock().map_err(|_| unclean())?.transactions.get(&connection).cloned();
        if session.current_txn.is_some() {
            if let Err(error) = current.as_ref().ok_or_else(stale_transaction).and_then(|work| work.resume(session.current_txn)) {
                change_set::complete_local_session(session, false);
                return Err(error);
            }
        }
        let current = current.filter(|_| session.current_txn.is_some());
        let runner = Rc::new(Runner { owner: self, handle, epoch, connection, life, current: RefCell::new(current), spent: RefCell::default(),
            rollback: request.rollback(), execution, effect: RefCell::default(), poisoned: RefCell::default() });
        let (result, spent) = change_set::lead(runner.clone(), || request.run(&engine, session, &runner));
        runner.finish(session, result, spent)
    }

    /// Início de agenda ou passo do Agent, sem cancelar as transações abertas dos clientes.
    pub(super) async fn agent_work_v4(&self, epoch: LeaderEpoch, work: RaftJobWork, seed: DetSeed) -> CasResult<()> {
        self.node.require_sql_v4_image()?;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        if self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        let RaftJobWork::Step { job, run, step } = work else {
            return self.propose_effect(epoch, self.node.sql_policy_index(), Vec::new(),
                Effects { agent: Some(AgentEffect::Start { id: Uuid::new_v4(), work, seed }), ..Default::default() }).await;
        };
        let (machine, engine) = (self.machine.clone(), self.machine.engine()?);
        tokio::task::spawn_blocking(move || machine.v4_leader.observe_epoch(epoch)).await.map_err(|_| unclean())??;
        let Some(owner) = engine.agent.lock().map_err(|_| unclean())?.raft_job_step(job, run, step)? else { return Ok(()); };
        let mut session = engine.new_session();
        (session.login_name, session.cluster_principal_id) = (owner.owner, Some(owner.principal_id));
        // ponytail: um job por vez, e a espera por trava para em 5 s; uma fila por job se um passo lento atrasar os outros.
        session.lock_timeout = 5_000;
        let life = Arc::new(Uuid::new_v4());
        let result = self.run_v4(&life, &mut session, epoch, Request::Agent { job, run, step }).await;
        session.current_txn = None;
        engine.close_session(&mut session);
        result.map(|_| ())
    }

    /// Manutenção do Broker sem cancelar as transações abertas dos clientes.
    pub(super) async fn broker_work_v4(&self, epoch: LeaderEpoch, work: cassql_exec::broker_raft::Work) -> CasResult<ExecResult> {
        use cassql_exec::broker_raft::Work;
        self.node.require_sql_v4_image()?;
        self.node.authorize_read(PROPOSE_TIMEOUT).await?;
        if self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        let (machine, engine, life) = (self.machine.clone(), self.machine.engine()?, Arc::new(Uuid::new_v4()));
        tokio::task::spawn_blocking(move || machine.v4_leader.observe_epoch(epoch)).await.map_err(|_| unclean())??;
        if matches!(work, Work::ReclaimPages | Work::DisablePoison { .. }) {
            if work == Work::ReclaimPages && self.machine.v4_leader.busy()? {
                return Err(CasError::Sql { number: 1222, message: "Recolhimento de páginas adiado por transação aberta.".into() });
            }
            let command = Command { id: Uuid::new_v4(), login: String::new(), principal_id: None, sql: String::new(), seed: DetSeed::fresh(),
                rpc: None, txn: None, agent: None, shard: None };
            let command = VersionedCommand { command, database: String::new(), broker: Some(work), inspections: Vec::new(), clr: None };
            let owner = self.v4_worker();
            return await_detached(async move { owner.isolated_v4(Arc::downgrade(&life), epoch, command, None).await }).await;
        }
        let mut session = engine.new_session();
        session.login_name = SessionState::default().login_name;
        session.lock_timeout = 0;
        let result = self.run_v4(&life, &mut session, epoch, Request::Broker(work)).await;
        session.current_txn = None;
        engine.close_session(&mut session);
        result
    }

    async fn send_v4(&self, entry: SqlV4, receive: oneshot::Receiver<(u64, Outcome, SessionChanges)>) -> CasResult<ExecResult> {
        let wait = self.node.enqueue_sql_v4(entry).await?;
        let index = tokio::time::timeout(PROPOSE_TIMEOUT, wait).await.map_err(|_| indeterminate())??;
        match receive.await {
            Ok((applied, (result, _), _)) if applied == index => result,
            _ => Err(indeterminate()),
        }
    }

    pub(super) async fn propose_effect(&self, epoch: LeaderEpoch, policy: u64, counters: Vec<det::CounterChange>, effects: Effects) -> CasResult<()> {
        let id = Uuid::new_v4();
        let changes = change_set::ChangeSet::counters_only(counters);
        let entry = SqlV4::new(id, epoch, SqlV4Body::Finish { committed: false, changes_json: serde_json::to_string(&changes)?,
            policy_index: policy, resources: effects.resources()? })?;
        let (send, receive) = oneshot::channel();
        self.machine.pending.lock().unwrap().insert(id, send);
        let _reply = PendingReply { pending: &self.machine.pending, id };
        self.send_v4(entry, receive).await.map(|_| ())
    }

    async fn command_v4(&self, life: &Arc<Uuid>, session: &SessionState, epoch: LeaderEpoch, sql: String, candidate: &Statement) -> CasResult<ExecResult> {
        let owner = self.v4_worker();
        let session = SessionState { login_name: session.login_name.clone(), cluster_principal_id: session.cluster_principal_id,
            current_db: session.current_db.clone(), ..Default::default() };
        let candidate = candidate.clone();
        let life = Arc::downgrade(life);
        await_detached(async move { owner.command_owned(life, &session, epoch, sql, &candidate, Vec::new()).await }).await
    }

    async fn command_owned(&self, life: Weak<Uuid>, session: &SessionState, epoch: LeaderEpoch, sql: String, candidate: &Statement,
        inspections: Vec<cassql_exec::clr_raft::Inspection>) -> CasResult<ExecResult> {
        let command = Command { id: Uuid::new_v4(), login: session.login_name.clone(), principal_id: Some(authenticated_id(session)?),
            sql, seed: DetSeed::fresh(), rpc: None, txn: None, agent: None, shard: None };
        let command = VersionedCommand { command, database: session.current_db.clone(), broker: None, inspections, clr: None };
        self.isolated_v4(life, epoch, command, Some(candidate)).await
    }

    /// Fecha a admissão de lotes novos até a barreira cair. Quem já tem transação aberta segue até terminar.
    async fn raise_barrier(&self, life: &Weak<Uuid>, epoch: LeaderEpoch, id: Uuid) -> CasResult<CommandBarrier<'_>> {
        let deadline = tokio::time::Instant::now() + PROPOSE_TIMEOUT;
        loop {
            if life.strong_count() == 0 || self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
            let reason = if let Ok(_admission) = self.machine.tds_admission.try_read() {
                let mut local = self.machine.v4_leader.local.lock().map_err(|_| unclean())?;
                if local.epoch != Some(epoch) { return Err(not_leader()); }
                if let Some(reason) = local.waiting() { reason }
                else {
                    self.node.admit_new_sql_v4()?;
                    local.command = Some((id, epoch));
                    return Ok(CommandBarrier { leader: &self.machine.v4_leader, id, sent: false });
                }
            } else { AdmissionWait::Snapshot };
            if tokio::time::Instant::now() >= deadline { return Err(reason.expired()); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn drain_v4(&self, life: &Weak<Uuid>, epoch: LeaderEpoch) -> CasResult<()> {
        tokio::time::timeout(PROPOSE_TIMEOUT, async {
            loop {
                if life.strong_count() == 0 || self.node.leader_epoch() != Some(epoch) { return Err(not_leader()); }
                let drained = {
                    let local = self.machine.v4_leader.local.lock().map_err(|_| unclean())?;
                    local.transactions.is_empty() && local.legacy == 0 && local.invalidating == 0 && local.running == 0
                };
                if drained && self.transactions_drained()? { return Ok(()); }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.map_err(|_| CasError::Sql { number: 40510, message: "Comando Raft aguarda transações abertas; encerre-as e repita.".into() })?
    }

    /// Entrega a liderança sem matar transação: se alguma não terminar no prazo, recusa e reabre a admissão.
    pub(super) async fn failover_v4(&self, to: u64, epoch: LeaderEpoch) -> CasResult<()> {
        let machine = self.machine.clone();
        tokio::task::spawn_blocking(move || machine.v4_leader.observe_epoch(epoch)).await.map_err(|_| unclean())??;
        let owner = Arc::new(Uuid::new_v4());
        let life = Arc::downgrade(&owner);
        let _barrier = self.raise_barrier(&life, epoch, *owner).await?;
        self.drain_v4(&life, epoch).await.map_err(|error| match error {
            CasError::Sql { number: 40510, .. } => CasError::Sql { number: 1222,
                message: "O failover esperou as transações abertas e desistiu; nada mudou. Encerre-as e repita.".into() },
            error => error,
        })?;
        self.node.transfer_leader(to, epoch, Duration::from_secs(5)).await
    }

    /// Entrada que exige o motor sem lotes nem transações, da admissão até ser aplicada.
    async fn isolated_v4(&self, life: Weak<Uuid>, epoch: LeaderEpoch, mut versioned: VersionedCommand, candidate: Option<&Statement>) -> CasResult<ExecResult> {
        let id = versioned.command.id;
        let mut barrier = self.raise_barrier(&life, epoch, id).await?;
        let outcome = async {
            self.drain_v4(&life, epoch).await?;
            if let Some(statement) = candidate.cloned() {
                let (machine, database, text) = (self.machine.clone(), versioned.database.clone(), versioned.command.sql.clone());
                tokio::task::spawn_blocking(move || {
                    let engine = machine.engine()?;
                    validate_command(&engine, &database, &statement, &text)
                }).await.map_err(|_| unclean())??;
            }
            if life.strong_count() == 0 { return Err(not_leader()); }
            // A espera pode ter sido longa: o instante gravado é o do envio.
            versioned.command.seed = DetSeed::fresh();
            let entry = SqlV4::new(id, epoch, SqlV4Body::Command { command_json: serde_json::to_string(&versioned)? })?;
            let (send, receive) = oneshot::channel();
            self.machine.pending.lock().unwrap().insert(id, send);
            let _reply = PendingReply { pending: &self.machine.pending, id };
            // Da entrega em diante, queda do chamador não reabre a admissão antes do aplicador.
            barrier.sent = true;
            self.send_v4(entry, receive).await
        }.await;
        if !matches!(outcome, Err(CasError::Sql { number: 40511, .. })) { barrier.sent = false; }
        outcome
    }
}

pub(super) async fn await_detached<T: Send + 'static>(operation: impl std::future::Future<Output = CasResult<T>> + Send + 'static) -> CasResult<T> {
    tokio::spawn(operation).await.map_err(|_| unclean())?
}

/// A política mudou antes de confirmar: em autocommit, nada foi gravado e a instrução pode ser autorizada de novo.
fn repeats<T>(once: bool, attempt: usize, result: &CasResult<T>) -> bool {
    !once && attempt < 3 && matches!(result, Err(CasError::RaftV4PolicyChanged))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::cluster_resources_tests::{leader, session, stop, Group};

    async fn setup() -> (Group, Vec<Option<Backend>>, usize) { setup_with(128).await }

    async fn setup_with(limit: usize) -> (Group, Vec<Option<Backend>>, usize) {
        let (group, listeners) = Group::new();
        let mut nodes = Vec::new();
        for (index, listener) in listeners.into_iter().enumerate() {
            let mut machine = group.machine(index);
            Arc::get_mut(&mut machine).unwrap().v4_capture_limit = limit;
            let node = group.start_applier(index, listener, machine.clone()).await;
            nodes.push(Some(Backend { node: Arc::new(node), machine, routing: None, sharding: None }));
        }
        let writer = leader(&nodes).await;
        let node = nodes[writer].as_ref().unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while node.node.snapshot_index().is_none() { tokio::time::sleep(Duration::from_millis(25)).await; }
        }).await.unwrap();
        let principal_id = session(node, "master").cluster_principal_id.unwrap();
        node.node.enable_sql_v4(ReplacementOperator { login: "sa".into(), principal_id }, PROPOSE_TIMEOUT).await.unwrap();
        (group, nodes, writer)
    }

    async fn run(node: &Backend, connection: &Arc<Uuid>, session: &mut SessionState, sql: &str) -> ExecResult {
        node.execute_v4(connection, session, sql.into()).await.unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    async fn stop_all(nodes: Vec<Option<Backend>>) {
        for node in nodes.into_iter().flatten() { stop(node).await; }
    }

    #[tokio::test]
    async fn cancelar_chamador_nao_cancela_entrega_ou_limpeza() {
        let (entered, started) = oneshot::channel();
        let (reject, rejected) = oneshot::channel();
        let (clean, cleaned) = oneshot::channel();
        let caller = tokio::spawn(await_detached(async move {
            entered.send(()).unwrap();
            rejected.await.unwrap();
            clean.send(()).unwrap();
            Err::<(), _>(not_leader())
        }));
        started.await.unwrap();
        caller.abort();
        reject.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), cleaned).await.unwrap().unwrap();
    }

    #[test]
    fn admissao_expirada_identifica_a_causa() {
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let mut local = Local { command: Some((Uuid::new_v4(), epoch)), ..Default::default() };
        assert_eq!(local.waiting(), Some(AdmissionWait::Command));
        local.command = None;
        local.legacy = 1;
        assert_eq!(local.waiting(), Some(AdmissionWait::Legacy));
        local.legacy = 0;
        local.invalidating = 1;
        assert!(matches!(local.waiting().unwrap().expired(), CasError::Sql { number: 40510, message } if message.contains("época anterior")));
    }

    #[test]
    fn imagem_adiada_abre_janela_curta_para_drenar() {
        let leader = Leader::default();
        leader.local.lock().unwrap().legacy = 1;
        assert!(leader.snapshot_guard().unwrap().is_none());
        {
            let mut local = leader.local.lock().unwrap();
            local.legacy = 0;
            assert_eq!(local.waiting(), Some(AdmissionWait::Snapshot));
        }
        assert!(leader.image_window_ready());
        drop(leader.snapshot_guard().unwrap().unwrap());
        assert!(leader.local.lock().unwrap().waiting().is_none());
    }

    #[test]
    fn politica_somente_repete_recusa_definitiva_em_autocommit() {
        let changed = Err::<(), _>(CasError::RaftV4PolicyChanged);
        assert!(repeats(false, 1, &changed) && repeats(false, 2, &changed));
        assert!(!repeats(false, 3, &changed), "três tentativas no total");
        assert!(!repeats(true, 1, &changed), "transação aberta não é refeita pelo servidor");
        assert!(!repeats(false, 1, &Ok(())));
        assert!(!repeats(false, 1, &Err::<(), _>(indeterminate())));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_lider_autocommit_e_explicita_sem_regravar() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let mut client = session(node, "master");
        let life = Arc::new(Uuid::new_v4());
        run(node, &life, &mut client, "CREATE TABLE t(id INT PRIMARY KEY, v INT)").await;
        run(node, &life, &mut client, "INSERT t VALUES (1,2),(2,3)").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        assert_eq!(run(node, &life, &mut client, "UPDATE t SET v=5 WHERE id=1").await.rows_affected, 1);
        assert_eq!(client.last_rowcount, 1);
        run(node, &life, &mut client, "DELETE t WHERE id=2").await;
        let engine = node.machine.engine().unwrap();
        let key = engine.catalog.lock().unwrap().storage_key_for("master", "dbo", "t").unwrap();
        let version = engine.catalog.lock().unwrap().storage_ref().table_version(&key);
        let mut read = session(node, "master");
        let before = node.batch(&Arc::new(Uuid::new_v4()), &mut read, "SELECT SUM(v) FROM t".into(), true).await.unwrap();
        assert_eq!(before.typed_rows[0][0].to_i64().unwrap(), 5);
        run(node, &life, &mut client, "COMMIT").await;
        // O commit de DELETE físico não reexecuta a instrução nem modifica a versão outra vez.
        assert_eq!(engine.catalog.lock().unwrap().storage_ref().table_version(&key), version);
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            let rows = det::local_query_scope(|| false, || engine.execute_in_session_strict(&mut session(replica, "master"), "SELECT id,v FROM t")).unwrap();
            assert_eq!(rows.typed_rows, vec![vec![SqlValue::I32(1), SqlValue::I32(5)]]);
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_lider_espera_lock_timeout_e_deadlock() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let (a, b) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut alice, mut bob) = (session(node, "master"), session(node, "master"));
        run(node, &a, &mut alice, "CREATE TABLE t(id INT PRIMARY KEY, v INT)").await;
        run(node, &a, &mut alice, "INSERT t VALUES(1,10),(2,20)").await;
        run(node, &a, &mut alice, "BEGIN TRANSACTION").await;
        run(node, &a, &mut alice, "UPDATE t SET v=11 WHERE id=1").await;
        bob.lock_timeout = 0;
        assert!(matches!(node.execute_v4(&b, &mut bob, "UPDATE t SET v=12 WHERE id=1".into()).await,
            Err(CasError::Sql { number: 1222, .. })));
        bob.lock_timeout = -1;
        let mut waits = Box::pin(node.execute_v4(&b, &mut bob, "UPDATE t SET v=12 WHERE id=1".into()));
        let early = tokio::time::timeout(Duration::from_millis(250), &mut waits).await;
        assert!(early.is_err(), "não esperou a trava: {early:?}");
        run(node, &a, &mut alice, "COMMIT").await;
        tokio::time::timeout(PROPOSE_TIMEOUT, waits).await.unwrap().unwrap();

        run(node, &a, &mut alice, "BEGIN TRANSACTION").await;
        run(node, &b, &mut bob, "BEGIN TRANSACTION").await;
        run(node, &a, &mut alice, "UPDATE t SET v=30 WHERE id=1").await;
        run(node, &b, &mut bob, "UPDATE t SET v=40 WHERE id=2").await;
        let (one, two) = tokio::time::timeout(PROPOSE_TIMEOUT, async { tokio::join!(
            node.execute_v4(&a, &mut alice, "UPDATE t SET v=31 WHERE id=2".into()),
            node.execute_v4(&b, &mut bob, "UPDATE t SET v=41 WHERE id=1".into()),
        ) }).await.unwrap();
        let deadlock = |result: &CasResult<ExecResult>| matches!(result, Err(CasError::Sql { number: 1205, .. }));
        assert!(deadlock(&one) && two.is_ok() || deadlock(&two) && one.is_ok());
        for (life, client) in [(&a, &mut alice), (&b, &mut bob)] {
            if client.current_txn.is_some() { run(node, life, client, "ROLLBACK").await; }
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_lider_fallback_excede_teto_sem_reaproveitar_a_tentativa() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let mut client = session(node, "master");
        let life = Arc::new(Uuid::new_v4());
        run(node, &life, &mut client, "CREATE TABLE t(id INT PRIMARY KEY, v INT)").await;
        for id in 1..=8 { run(node, &life, &mut client, &format!("INSERT t VALUES({id},10)")).await; }
        let previous = node.node.sql_policy_index();
        assert_eq!(run(node, &life, &mut client, "UPDATE t SET v=v+1").await.rows_affected, 8);
        assert!(node.node.sql_policy_index() > previous, "usou o comando ordenado");
        assert!(matches!(node.execute_v4(&life, &mut client, "UPDATE t SET id=id+100".into()).await,
            Err(CasError::Sql { number: 40510, .. })));
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            let rows = det::local_query_scope(|| false, || engine.execute_in_session_strict(&mut session(replica, "master"), "SELECT SUM(v), MAX(id) FROM t")).unwrap();
            assert_eq!(rows.typed_rows[0].iter().map(|value| value.to_i64().unwrap()).collect::<Vec<_>>(), [88, 8]);
        }
        stop_all(nodes).await;
    }

    #[test]
    fn v4_desfecho_confirmado_reaplica_depois_de_descartar_a_especulacao() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        let life = Arc::new(Uuid::new_v4());
        let mut client = SessionState::default();
        engine.execute_in_session_strict(&mut client, "CREATE TABLE t(id INT PRIMARY KEY)").unwrap();
        engine.execute_in_session_strict(&mut client, "BEGIN TRANSACTION; INSERT t VALUES(1)").unwrap();
        let changes = change_set::capture(&engine, client.current_txn.unwrap(), [], 4096).unwrap();
        let entry = SqlV4::new(Uuid::new_v4(), epoch, SqlV4Body::Finish {
            committed: true, changes_json: serde_json::to_string(&changes).unwrap(), policy_index: 4, resources: BTreeMap::new(),
        }).unwrap();
        let transaction = Arc::new(Transaction { engine: engine.clone(), epoch, life: Arc::downgrade(&life), canceled: false.into(),
            decision: Mutex::new(Some((entry.id(), entry.digest()))), idle: Condvar::new(), ledger: false.into(),
            state: Mutex::new(TransactionState { tid: client.current_txn, policy: 4, counters: BTreeMap::new(), running: false }) });
        machine.v4_leader.observe_epoch(epoch).unwrap();
        machine.v4_leader.local.lock().unwrap().transactions.insert(*life, transaction);
        machine.v4_leader.sweep(None).unwrap();
        let mut reader = SessionState::default();
        assert!(engine.execute_in_session_strict(&mut reader, "SELECT id FROM t").unwrap().typed_rows.is_empty());
        machine.apply_v4_body(5, &entry, 4).unwrap();
        assert_eq!(engine.execute_in_session_strict(&mut reader, "SELECT id FROM t").unwrap().typed_rows, vec![vec![SqlValue::I32(1)]]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_lote_com_controle_de_fluxo_e_definicao_deixa_os_nos_iguais() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "IF OBJECT_ID('t') IS NULL CREATE TABLE t(id INT PRIMARY KEY, v INT); \
            DECLARE @i INT = 1; WHILE @i <= 3 BEGIN INSERT t VALUES(@i, @i); SET @i += 1 END; \
            BEGIN TRY INSERT t VALUES(1, 0) END TRY BEGIN CATCH INSERT t VALUES(10, ERROR_NUMBER()) END CATCH; \
            BEGIN TRANSACTION; DELETE t WHERE id=2; ROLLBACK; CREATE INDEX ix ON t(v); \
            MERGE t USING (VALUES(3,30),(4,40)) s(id,v) ON t.id=s.id WHEN MATCHED THEN UPDATE SET v=s.v WHEN NOT MATCHED THEN INSERT VALUES(s.id,s.v);").await;
        assert!(client.current_txn.is_none() && client.trancount == 0);
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let rows = replica.machine.engine().unwrap().execute_in_session_strict(&mut session(replica, "master"), "SELECT id,v FROM t ORDER BY id").unwrap();
            let rows: Vec<_> = rows.typed_rows.iter().map(|row| (row[0].to_i64().unwrap(), row[1].to_i64().unwrap())).collect();
            assert_eq!(rows, [(1, 1), (2, 2), (3, 30), (4, 40), (10, 2627)]);
        }
        assert!(!node.machine.v4_leader.busy().unwrap());
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_modulos_rodam_no_lider_e_ficam_iguais_nos_tres() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        for sql in ["CREATE TABLE t(id INT PRIMARY KEY, v INT)", "CREATE TABLE trilha(id INT)", "CREATE SEQUENCE s AS INT START WITH 5",
            "CREATE FUNCTION dbo.dobro(@x INT) RETURNS INT AS BEGIN RETURN @x * 2 END",
            "CREATE TRIGGER tr ON t AFTER INSERT AS INSERT trilha SELECT id FROM inserted",
            "/* nota */ CREATE PROCEDURE grava @v INT, @id INT OUTPUT AS BEGIN SET @id = NEXT VALUE FOR s; INSERT t VALUES(@id, dbo.dobro(@v)) END",
            "CREATE VIEW vis AS SELECT t.id, t.v FROM t JOIN trilha ON trilha.id=t.id", "CREATE SYNONYM apelido FOR dbo.t"] {
            run(node, &life, &mut client, sql).await;
        }
        let result = run(node, &life, &mut client, "DECLARE @id INT; EXEC grava 10, @id OUTPUT; EXEC grava 20, @id OUTPUT; SELECT @id").await;
        assert_eq!(result.typed_rows[0][0].to_i64().unwrap(), 6);
        run(node, &life, &mut client, "UPDATE apelido SET v=v+1 OUTPUT inserted.id INTO trilha WHERE id=5").await;
        assert!(matches!(node.execute_v4(&life, &mut client, "CREATE VIEW vis AS SELECT 1 AS n".into()).await, Err(CasError::Sql { number: 2714, .. })));
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            let rows = engine.execute_in_session_strict(&mut session(replica, "master"), "SELECT id,v FROM vis ORDER BY id").unwrap();
            let rows: Vec<_> = rows.typed_rows.iter().map(|row| (row[0].to_i64().unwrap(), row[1].to_i64().unwrap())).collect();
            assert_eq!(rows, [(5, 21), (5, 21), (6, 40)]);
            let (here, there) = (engine.catalog.lock().unwrap().get_procedure_in_db("master", "dbo", "grava").cloned().unwrap(),
                node.machine.engine().unwrap());
            assert!(here.definition_sql.starts_with("/* nota */"));
            if !Arc::ptr_eq(&engine, &there) {
                let leader = there.catalog.lock().unwrap().get_procedure_in_db("master", "dbo", "grava").cloned().unwrap();
                assert_eq!((here.object_id, here.created_at_ms, &here.definition_sql), (leader.object_id, leader.created_at_ms, &leader.definition_sql));
            }
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_rpc_com_parametros_saida_e_preparado() {
        use cassql_types::SqlType;
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT IDENTITY(1,1) PRIMARY KEY, v VARCHAR(20))").await;
        run(node, &life, &mut client, "CREATE PROCEDURE grava @v VARCHAR(20), @id INT OUTPUT AS BEGIN INSERT t(v) VALUES(@v); SET @id = SCOPE_IDENTITY(); RETURN 9 END").await;
        let text = |value: &str| (None, SqlValue::String(value.into()), false);
        let call = |name: &str, params, types| Request::Rpc { name: name.into(), params, types };
        let nvarchar = || SqlType::NVarChar { max: None };
        let request = call("dbo.grava", vec![(Some("@v".into()), SqlValue::String("um".into()), false), (Some("@id".into()), SqlValue::Null, true)],
            vec![nvarchar(), SqlType::Int]);
        let result = node.request_v4(&life, &mut client, request).await.unwrap();
        assert_eq!(result.return_status, Some(9));
        assert_eq!(result.output_params[0].1.to_i64().unwrap(), 1);
        let request = call("sp_prepexec", vec![(None, SqlValue::Null, true), text("@v VARCHAR(20)"), text("INSERT t(v) VALUES(@v)"), text("dois")],
            vec![SqlType::Int, nvarchar(), nvarchar(), nvarchar()]);
        let handle = node.request_v4(&life, &mut client, request).await.unwrap().output_params[0].1.clone();
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        node.request_v4(&life, &mut client, call("sp_execute", vec![(None, handle, false), text("tres")], vec![SqlType::Int, nvarchar()])).await.unwrap();
        assert!(client.current_txn.is_some());
        run(node, &life, &mut client, "COMMIT").await;
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let rows = replica.machine.engine().unwrap().execute_in_session_strict(&mut session(replica, "master"), "SELECT v FROM t ORDER BY id").unwrap();
            let rows: Vec<_> = rows.typed_rows.iter().map(|row| row[0].to_string_repr()).collect();
            assert_eq!(rows, ["um", "dois", "tres"]);
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requer .NET 10 SDK e isolamento CLR do sistema"]
    async fn csharp_v4_roda_no_lider_e_so_as_linhas_vao_aos_nos() {
        let (group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        client.session_id = 78;
        for sql in crate::cluster::cluster_resources_tests::clr_statements(&group) { run(node, &life, &mut client, &sql).await; }
        for sql in ["CREATE TABLE dbo.valores (valor bigint)", "CREATE PROCEDURE dbo.Gravar AS INSERT dbo.valores SELECT dbo.HoraAleatoria()",
            "INSERT dbo.valores SELECT dbo.HoraAleatoria()",
            "BEGIN TRANSACTION; EXEC dbo.Gravar; UPDATE dbo.valores SET valor = dbo.HoraAleatoria(); COMMIT",
            "BEGIN TRANSACTION; EXEC dbo.Gravar; ROLLBACK", "EXEC sp_configure 'clr enabled', 0; RECONFIGURE"] {
            run(node, &life, &mut client, sql).await;
        }
        for (sql, expected) in [("SELECT dbo.HoraAleatoria()", 6263), ("CREATE ASSEMBLY A FROM 0xAA WITH PERMISSION_SET = UNSAFE", 40510),
            ("BEGIN TRANSACTION; RECONFIGURE", 40510)] {
            let result = node.execute_v4(&life, &mut client, sql.into()).await;
            assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
        }
        run(node, &life, &mut client, "ROLLBACK").await;
        run(node, &life, &mut client, "EXEC sp_configure 'clr enabled', 1; RECONFIGURE").await;
        let mut seen = Vec::new();
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            seen.push(replica.machine.engine().unwrap().execute_in_session_strict(&mut session(replica, "Managed"),
                "SELECT valor FROM dbo.valores ORDER BY valor").unwrap().typed_rows);
        }
        assert_eq!(seen[0].len(), 2);
        assert!(seen.iter().all(|rows| *rows == seen[0]) && seen[0].iter().all(|row| matches!(row[0], SqlValue::I64(value) if value > 0)));
        let call = node.execute_v4(&life, &mut client, "INSERT dbo.valores SELECT dbo.Girar()".into());
        let (outcome, cut) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(call, async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            node.prepare_shutdown(Duration::from_secs(8)).await
        }) }).await.unwrap();
        assert!(matches!(outcome, Err(CasError::Sql { number: 976, .. })), "{outcome:?}");
        drop(cut.unwrap());
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn seguidor_v4_reaberto_alcanca_sem_reexecutar_modulo() {
        let (group, mut nodes, writer) = setup_with(1 << 20).await;
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(nodes[writer].as_ref().unwrap(), "master");
        for sql in ["CREATE TABLE dbo.pedidos (id int IDENTITY(1,1) PRIMARY KEY, valor int NOT NULL)", "CREATE TABLE dbo.diario (valor int)",
            "CREATE SEQUENCE dbo.numero AS INT START WITH 1", "CREATE TRIGGER dbo.anota ON dbo.pedidos AFTER INSERT AS INSERT dbo.diario SELECT 1 FROM inserted",
            "CREATE PROCEDURE dbo.incluir AS INSERT dbo.pedidos(valor) VALUES (NEXT VALUE FOR dbo.numero)"] {
            run(nodes[writer].as_ref().unwrap(), &life, &mut client, sql).await;
        }
        let victim = (0..3).find(|&index| index != writer).unwrap();
        stop(nodes[victim].take().unwrap()).await;
        for sql in ["EXEC dbo.incluir", "BEGIN TRANSACTION; EXEC dbo.incluir; ROLLBACK", "EXEC dbo.incluir", "EXEC dbo.incluir",
            "UPDATE dbo.pedidos SET valor = valor + 10 WHERE valor = 1", "DELETE TOP (1) FROM dbo.diario", "CREATE TABLE dbo.depois (id int)"] {
            run(nodes[writer].as_ref().unwrap(), &life, &mut client, sql).await;
        }
        // Na segunda volta o nó só tem o próprio disco e o log já aplicado.
        for _ in 0..2 {
            nodes[victim] = Some(group.start(victim, group.listen(victim)).await);
            let tables = crate::cluster::cluster_tables_tests::compare_v4(&nodes, writer, "master").await;
            let count = |name: &str| tables.iter().find(|(table, _)| table == name).unwrap().1.len();
            assert_eq!((count("pedidos"), count("diario"), count("depois")), (3, 2, 0));
            stop(nodes[victim].take().unwrap()).await;
        }
        stop_all(nodes).await;
    }

    #[test]
    fn conexao_morta_nao_desfaz_commit_enviado() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let tid = change_set::begin_local(&engine, &SessionState::default()).unwrap();
        let (connection, epoch) = (Uuid::new_v4(), LeaderEpoch { term: 1, node_id: 1 });
        let work = Arc::new(Transaction { engine: engine.clone(), epoch, life: Weak::new(), canceled: false.into(),
            decision: Mutex::new(Some((Uuid::new_v4(), [1; 32]))), idle: Condvar::new(), ledger: false.into(),
            state: Mutex::new(TransactionState { tid: Some(tid), policy: 0, counters: BTreeMap::new(), running: false }) });
        machine.v4_leader.local.lock().unwrap().transactions.insert(connection, work.clone());
        assert!(!machine.v4_leader.release(connection).unwrap());
        machine.v4_leader.sweep(Some(epoch)).unwrap();
        assert!(change_set::is_open(&engine, tid) && machine.v4_leader.busy().unwrap());
        *work.decision.lock().unwrap() = None;
        // O cancelamento chega depois da última conferência do lote: quem termina não guarda a transação, e ela continua dele.
        work.canceled.store(false, Ordering::Release);
        work.state.lock().unwrap().running = true;
        assert!(!work.discard_idle().unwrap() && !work.park().unwrap() && work.state.lock().unwrap().running);
        work.release();
        assert!(machine.v4_leader.release(connection).unwrap());
        assert!(!change_set::is_open(&engine, tid) && !machine.v4_leader.busy().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rota_publica_leva_lote_reset_e_queda_ao_lider_v4() {
        use cassql_net::server::ClusterResetMode;
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        assert!(node.full_sql() && node.cancelable_batch("SELECT 1") && !node.cancelable_batch(cassql_cluster::ENABLE_SQL_V4_COMMAND));
        // Cancelar no meio esconderia do cliente uma troca de primária já feita.
        assert!(!node.cancelable_batch("ALTER AVAILABILITY GROUP ag FAILOVER") && !node.cancelable_batch("alter availability group ag join;"));
        let (life, other) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut client, mut second) = (session(node, "master"), session(node, "master"));
        (client.session_id, second.session_id, second.lock_timeout) = (81, 82, 300);
        let batch = |sql: &str| sql.to_owned();
        node.batch(&life, &mut client, batch("CREATE TABLE dbo.t (id int IDENTITY(1,1) PRIMARY KEY, v int)"), false).await.unwrap();
        node.batch(&life, &mut client, batch("DECLARE @i int = 0; WHILE @i < 3 BEGIN INSERT dbo.t(v) VALUES (@i); SET @i += 1 END"), false).await.unwrap();
        node.batch(&life, &mut client, batch("BEGIN TRANSACTION; UPDATE dbo.t SET v = 9 WHERE id = 1; CREATE TABLE #x (n int)"), false).await.unwrap();
        assert!(client.cluster_txn_index.is_some_and(|index| index != 0));
        assert!(matches!(node.batch(&life, &mut client, batch("KILL 82"), false).await, Err(CasError::Sql { number: 6115, .. })));
        node.reset(*life, &client, [0; 8], ClusterResetMode::PreserveTransaction).await.unwrap();
        let blocked = batch("UPDATE dbo.t SET v = 7 WHERE id = 1");
        assert!(matches!(node.batch(&other, &mut second, blocked.clone(), false).await, Err(CasError::Sql { number: 1222, .. })));
        node.reset(*life, &client, [0; 8], ClusterResetMode::Rollback).await.unwrap();
        node.batch(&other, &mut second, blocked, false).await.unwrap();
        node.batch(&other, &mut second, batch("BEGIN TRANSACTION; DELETE dbo.t"), false).await.unwrap();
        node.disconnect(*other, second.login_name.clone()).await.unwrap();
        let mut client = session(node, "master");
        let rows = node.batch(&life, &mut client, batch("SELECT v FROM dbo.t ORDER BY id"), false).await.unwrap().typed_rows;
        assert_eq!(rows, [7, 1, 2].map(|value| vec![SqlValue::I32(value)]).to_vec());
        let follower = nodes.iter().flatten().find(|candidate| !candidate.node.is_leader()).unwrap();
        let mut visitor = session(follower, "master");
        follower.batch(&other, &mut visitor, batch("SET NOCOUNT ON"), false).await.unwrap();
        for sql in ["SELECT 1", "INSERT dbo.t(v) VALUES (1)", "EXEC dbo.qualquer"] {
            assert!(matches!(follower.batch(&other, &mut visitor, batch(sql), false).await, Err(CasError::Sql { number: 976, .. })), "{sql}");
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn jdbc_sem_autocommit_confirma_desfaz_e_usa_savepoint() {
        const COMMIT: &str = "IF @@TRANCOUNT > 0 COMMIT TRAN";
        const ROLLBACK: &str = "IF @@TRANCOUNT > 0 ROLLBACK TRAN";
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        assert!(Request::Batch(ROLLBACK.into()).rollback() && !Request::Batch(COMMIT.into()).rollback());
        for (sql, open) in [("CREATE TABLE dbo.t (id int PRIMARY KEY)", false), ("set implicit_transactions on", false), (COMMIT, false),
            ("INSERT dbo.t VALUES (1)", true), ("INSERT dbo.t VALUES (2)", true), (COMMIT, false), ("DELETE dbo.t", true), (ROLLBACK, false),
            ("IF @@TRANCOUNT = 0 BEGIN BEGIN TRAN IF @@TRANCOUNT = 2 COMMIT TRAN END SAVE TRAN [ponto]", true), ("INSERT dbo.t VALUES (3)", true),
            ("ROLLBACK TRAN [ponto]", true), ("INSERT dbo.t VALUES (4)", true)] {
            node.batch(&life, &mut client, sql.into(), false).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert_eq!((client.current_txn.is_some(), client.cluster_txn_index.is_some()), (open, open), "{sql}");
        }
        // O erro desfaz só a instrução, e a transação implícita continua.
        let duplicate = node.batch(&life, &mut client, "INSERT dbo.t VALUES (4)".into(), false).await;
        assert!(client.current_txn.is_some(), "{duplicate:?}");
        for sql in [COMMIT, "set implicit_transactions off", "INSERT dbo.t VALUES (5)"] { node.batch(&life, &mut client, sql.into(), false).await.unwrap(); }
        assert!(client.current_txn.is_none());
        node.batch(&life, &mut client, "set implicit_transactions on".into(), false).await.unwrap();
        assert!(matches!(node.batch(&life, &mut client, "CREATE TABLE dbo.u (id int)".into(), false).await,
            Err(CasError::Sql { number: 40510, message }) if message.contains("commit automático")));
        assert!(client.current_txn.is_none());
        let tables = crate::cluster::cluster_tables_tests::compare_v4(&nodes, writer, "master").await;
        let rows = &tables.iter().find(|(name, _)| name == "t").unwrap().1;
        assert_eq!(*rows, [1, 2, 4, 5].map(|id| vec![SqlValue::I32(id)]).to_vec());
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn definicao_sem_permissao_e_recusada_sem_esperar_transacao() {
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let (life, other) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let mut client = session(node, "master");
        let (old, new) = (cassql_auth::generate_random_sa_password(), cassql_auth::generate_random_sa_password());
        run(node, &life, &mut client, "CREATE TABLE dbo.t (id int IDENTITY PRIMARY KEY, v int)").await;
        run(node, &life, &mut client, &format!("CREATE LOGIN comum WITH PASSWORD = '{old}', CHECK_POLICY = OFF")).await;
        let engine = node.machine.engine().unwrap();
        let mut common = session(node, "master");
        common.login_name = "comum".into();
        common.cluster_principal_id = engine.auth.get_login("comum").map(|login| login.principal_id);
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "INSERT dbo.t (v) VALUES (1)").await;
        for sql in ["CREATE TABLE dbo.u (id int)", "DROP TABLE dbo.t", "CREATE VIEW dbo.x AS SELECT 1 AS a", "CREATE DATABASE outro", "CREATE USER comum FOR LOGIN comum",
            "ALTER SERVER ROLE sysadmin ADD MEMBER comum", "DROP LOGIN sa", "GRANT CONTROL SERVER TO comum", "GRANT SELECT ON dbo.t TO guest", "DBCC CHECKIDENT('dbo.t', RESEED, 9)",
            "EXEC sp_configure 'clr enabled', 1", "EXEC msdb.dbo.sp_add_job @job_name = N'j'", "CREATE QUEUE dbo.q"] {
            let refused = tokio::time::timeout(Duration::from_secs(4), node.execute_v4(&other, &mut common, sql.into())).await.expect(sql).unwrap_err();
            assert!(matches!(refused, CasError::Permission(_) | CasError::Sql { number: 229 | 262 | 2557 | 2571 | 2760 | 3701 | 15151 | 15247, .. }), "{sql}: {refused}");
        }
        let unsupported = node.execute_v4(&other, &mut common, "CREATE INDEX ix ON dbo.t (v) WHERE v > 1".into()).await;
        assert!(matches!(unsupported, Err(CasError::Sql { number: 40510, .. })), "a forma é conferida antes da permissão: {unsupported:?}");
        run(node, &life, &mut client, "COMMIT").await;
        // O próprio login ainda troca a senha dele, e o texto não fica nos diagnósticos.
        run(node, &other, &mut common, &format!("ALTER LOGIN comum WITH PASSWORD = '{new}' OLD_PASSWORD = '{old}'")).await;
        assert!(engine.diag.list_query_stats().iter().all(|query| !query.sql_sample.contains(&old) && !query.sql_sample.contains(&new)));
        drop(engine);
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn grupo_de_disponibilidade_e_igual_nos_tres_e_nao_espera_transacao() {
        let (group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let (life, other) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut client, mut open) = (session(node, "master"), session(node, "master"));
        let password = cassql_auth::generate_random_sa_password();
        for sql in ["CREATE DATABASE loja".to_owned(), "CREATE TABLE dbo.t (id int)".into(), format!("CREATE LOGIN comum WITH PASSWORD = '{password}', CHECK_POLICY = OFF")] {
            run(node, &life, &mut client, &sql).await;
        }
        let replicas: Vec<_> = (0..3).map(|index| format!("N'no{index}' WITH (ENDPOINT_URL = N'TCP://{}', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC)",
            group.options(index).listen)).collect();
        let create = format!("CREATE AVAILABILITY GROUP ag WITH (CLUSTER_TYPE = EXTERNAL) FOR DATABASE loja REPLICA ON {}", replicas.join(", "));
        let engine = node.machine.engine().unwrap();
        let mut common = session(node, "master");
        common.login_name = "comum".into();
        common.cluster_principal_id = engine.auth.get_login("comum").map(|login| login.principal_id);
        assert!(matches!(node.batch(&other, &mut common, create.clone(), false).await, Err(CasError::Permission(_))));
        node.batch(&other, &mut open, "BEGIN TRANSACTION; INSERT dbo.t VALUES (1)".into(), false).await.unwrap();
        assert!(node.batch(&other, &mut open, create.clone(), false).await.is_err(), "dentro de transação");
        node.batch(&life, &mut client, create.clone(), false).await.unwrap();
        node.batch(&other, &mut open, "COMMIT".into(), false).await.unwrap();
        assert!(matches!(node.batch(&life, &mut client, create.clone(), false).await, Err(CasError::Sql { number: 41042, .. })));
        assert!(matches!(engine.execute_in_session_strict(&mut SessionState::default(), &create), Err(CasError::Sql { number: 40510, .. })), "o motor nunca executa");
        let mut seen = Vec::new();
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let known = replica.machine.engine().unwrap().catalog.lock().unwrap().availability_group().cloned().unwrap();
            assert_eq!(known.replicas.iter().filter(|replica| replica.joined).map(|replica| replica.node).collect::<Vec<_>>(), [node.node.node_id()]);
            seen.push(known);
        }
        assert!(seen.iter().all(|known| *known == seen[0]));
        node.batch(&life, &mut client, "DROP AVAILABILITY GROUP ag".into(), false).await.unwrap();
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            assert!(replica.machine.engine().unwrap().catalog.lock().unwrap().availability_group().is_none());
        }
        drop(engine);
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failover_pela_secundaria_exige_join_espera_transacao_e_nao_perde_linha() {
        let (group, nodes, writer) = setup_with(1 << 20).await;
        for node in nodes.iter().flatten() { node.serve_group_requests(); }
        let primary = nodes[writer].as_ref().unwrap();
        let target = nodes.iter().flatten().find(|node| !node.node.is_leader()).unwrap();
        let (life, other, remote) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut client, mut open, mut admin) = (session(primary, "master"), session(primary, "master"), session(target, "master"));
        run(primary, &life, &mut client, "CREATE TABLE dbo.t (id int PRIMARY KEY)").await;
        let replicas: Vec<_> = (0..3).map(|index| format!("N'no{index}' WITH (ENDPOINT_URL = N'TCP://{}', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC)",
            group.options(index).listen)).collect();
        primary.batch(&life, &mut client, format!("CREATE AVAILABILITY GROUP ag FOR REPLICA ON {}", replicas.join(", ")), false).await.unwrap();
        let number = |result: CasResult<ExecResult>| match result { Err(CasError::Sql { number, .. }) => number, other => panic!("{other:?}") };
        let failover = "ALTER AVAILABILITY GROUP ag FAILOVER";
        assert_eq!(number(target.batch(&remote, &mut admin, failover.into(), false).await), 41142, "ainda não aderiu");
        assert_eq!(number(target.batch(&remote, &mut admin, "ALTER AVAILABILITY GROUP outro JOIN".into(), false).await), 15151);
        assert_eq!(number(target.batch(&remote, &mut admin, "ALTER AVAILABILITY GROUP ag FORCE_FAILOVER_ALLOW_DATA_LOSS".into(), false).await), 40510);
        assert_eq!(number(target.batch(&remote, &mut admin, "DROP AVAILABILITY GROUP ag".into(), false).await), 976);
        for read_only in [false, true] { target.batch(&remote, &mut admin, "ALTER AVAILABILITY GROUP ag JOIN".into(), read_only).await.unwrap(); }
        assert_eq!(number(primary.batch(&life, &mut client, failover.into(), false).await), 41122);

        primary.batch(&other, &mut open, "BEGIN TRANSACTION; INSERT dbo.t VALUES (1)".into(), false).await.unwrap();
        assert_eq!(number(target.batch(&remote, &mut admin, failover.into(), false).await), 1222);
        assert!(primary.node.is_leader() && !target.node.is_leader());
        primary.batch(&other, &mut open, "COMMIT".into(), false).await.unwrap();
        run(primary, &life, &mut client, "INSERT dbo.t VALUES (2)").await;

        target.batch(&remote, &mut admin, failover.into(), true).await.unwrap();
        assert!(target.node.is_leader() && !primary.node.is_leader());
        run(target, &remote, &mut admin, "INSERT dbo.t VALUES (3)").await;
        assert_eq!(number(primary.batch(&life, &mut client, "INSERT dbo.t VALUES (4)".into(), false).await), 976);
        let leading = nodes.iter().position(|node| node.as_ref().is_some_and(|node| node.node.is_leader())).unwrap();
        let tables = crate::cluster::cluster_tables_tests::compare_v4(&nodes, leading, "master").await;
        assert_eq!(tables.iter().find(|(name, _)| name == "t").unwrap().1, [1, 2, 3].map(|id| vec![SqlValue::I32(id)]).to_vec());
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn secundaria_recusa_banco_de_usuario_sem_parar_de_aplicar() {
        let (group, nodes, writer) = setup_with(1 << 20).await;
        let primary = nodes[writer].as_ref().unwrap();
        let reader = nodes.iter().flatten().find(|node| !node.node.is_leader()).unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(primary, "master");
        run(primary, &life, &mut client, "CREATE DATABASE loja").await;
        let replicas: Vec<_> = (0..3).map(|index| format!("N'no{index}' WITH (ENDPOINT_URL = N'TCP://{}', AVAILABILITY_MODE = SYNCHRONOUS_COMMIT, FAILOVER_MODE = AUTOMATIC, \
            SECONDARY_ROLE (ALLOW_CONNECTIONS = READ_ONLY))", group.options(index).listen)).collect();
        primary.batch(&life, &mut client, format!("CREATE AVAILABILITY GROUP ag FOR REPLICA ON {}", replicas.join(", ")), false).await.unwrap();
        for sql in ["USE loja", "CREATE TABLE dbo.t (id int)", "INSERT dbo.t VALUES (1)"] { run(primary, &life, &mut client, sql).await; }
        for (intent, expected) in [(false, Some(978)), (true, None)] {
            let mut visitor = SessionState { read_intent: intent, ..session(reader, "master") };
            for sql in ["SELECT 1 AS n", "SELECT id FROM loja.dbo.t", "USE loja"] {
                let result = reader.batch(&life, &mut visitor, sql.into(), true).await;
                let number = match &result { Ok(_) => None, Err(CasError::Sql { number, .. }) => Some(*number), Err(error) => panic!("{sql}: {error}") };
                assert_eq!(number, expected.filter(|_| sql.contains("loja")), "{sql}, intenção {intent}");
            }
        }
        let mut visitor = SessionState { read_intent: true, ..session(primary, "master") };
        assert!(matches!(primary.batch(&life, &mut visitor, "USE loja".into(), false).await, Err(CasError::Sql { number: 979, .. })));
        crate::cluster::cluster_tables_tests::compare_v4(&nodes, writer, "loja").await;
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn broker_v4_ativa_conta_voltas_e_waitfor_nao_prende_ddl() {
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let (life, other) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let mut admin = session(node, "master");
        run(node, &life, &mut admin, "CREATE DATABASE Mensagens").await;
        let (mut client, mut open) = (session(node, "Mensagens"), session(node, "Mensagens"));
        for sql in ["CREATE TABLE dbo.ativadas (id int)", "CREATE TABLE dbo.livre (id int)", "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino",
            "CREATE SERVICE Origem ON QUEUE dbo.origem", "CREATE SERVICE Destino ON QUEUE dbo.destino ([DEFAULT])",
            "CREATE QUEUE dbo.ordem", "CREATE SERVICE Ordem ON QUEUE dbo.ordem ([DEFAULT])",
            "CREATE PROCEDURE dbo.Atender AS BEGIN RECEIVE TOP (1) message_body FROM dbo.destino; INSERT dbo.ativadas VALUES (1); END",
            "ALTER QUEUE dbo.destino WITH ACTIVATION (STATUS = ON, PROCEDURE_NAME = dbo.Atender, MAX_QUEUE_READERS = 1, EXECUTE AS OWNER)"] {
            run(node, &life, &mut client, sql).await;
        }
        run(node, &other, &mut open, "BEGIN TRANSACTION").await;
        run(node, &other, &mut open, "INSERT dbo.livre VALUES (5)").await;
        run(node, &life, &mut client, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino' WITH ENCRYPTION = OFF; \
            SEND ON CONVERSATION @h (0xCAFE); BEGIN CONVERSATION TIMER (@h) TIMEOUT = 0;").await;
        for _ in 0..3 { node.run_broker_tick().await.unwrap(); }
        run(node, &other, &mut open, "COMMIT").await;
        let turns = |name: &str| nodes.iter().flatten().map(|replica| {
            let engine = replica.machine.engine().unwrap();
            let cat = engine.catalog.lock().unwrap();
            cat.get_table_in_db("Mensagens", "dbo", name).unwrap().queue.as_ref().unwrap().raft_rollbacks.map(i64::from)
        }).collect::<Vec<_>>();
        // A volta entra no log antes do COMMIT seguinte do mesmo lote, que a zera.
        run(node, &life, &mut client, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Ordem' WITH ENCRYPTION = OFF; \
            SEND ON CONVERSATION @h (0xBEEF);").await;
        node.run_broker_tick().await.unwrap();
        let waiting = "SELECT COUNT(*) FROM dbo.ordem";
        assert_eq!(run(node, &life, &mut client, waiting).await.typed_rows[0][0].to_i64().unwrap(), 1);
        run(node, &life, &mut client, "BEGIN TRANSACTION; RECEIVE TOP (1) message_body FROM dbo.ordem; ROLLBACK; \
            BEGIN TRANSACTION; RECEIVE TOP (1) message_body FROM dbo.ordem; COMMIT").await;
        assert_eq!(run(node, &life, &mut client, waiting).await.typed_rows[0][0].to_i64().unwrap(), 0);
        for replica in nodes.iter().flatten() { replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap(); }
        assert_eq!(turns("ordem"), [None; 3]);
        // E não se perde se o lote termina com outra transação aberta.
        run(node, &life, &mut client, "BEGIN TRANSACTION; RECEIVE TOP (1) message_type_name FROM dbo.origem; ROLLBACK; BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "COMMIT").await;
        for replica in nodes.iter().flatten() { replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap(); }
        assert_eq!(turns("origem"), [Some(1); 3]);
        for _ in 0..4 {
            let read = run(node, &life, &mut client, "BEGIN TRANSACTION; RECEIVE TOP (1) message_type_name FROM dbo.origem; ROLLBACK").await;
            assert_eq!(read.typed_rows.len(), 1, "o temporizador fica na fila");
        }
        node.run_broker_tick().await.unwrap();
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            let rows = engine.execute_in_session_strict(&mut session(replica, "Mensagens"), "SELECT id FROM dbo.ativadas UNION ALL SELECT id FROM dbo.livre ORDER BY id").unwrap();
            assert_eq!(rows.typed_rows, vec![vec![SqlValue::I32(1)], vec![SqlValue::I32(5)]]);
            let cat = engine.catalog.lock().unwrap();
            let enabled = |name| cat.get_table_in_db("Mensagens", "dbo", name).unwrap().queue.as_ref().unwrap().enabled;
            assert!(enabled("destino") && !enabled("origem"), "cinco voltas desligam a fila nos três nós");
        }
        let mut waiting = Box::pin(node.execute_v4(&other, &mut open, "WAITFOR (RECEIVE TOP (1) message_body FROM dbo.destino), TIMEOUT 6000".into()));
        assert!(tokio::time::timeout(Duration::from_millis(500), &mut waiting).await.is_err());
        tokio::time::timeout(Duration::from_secs(4), node.execute_v4(&life, &mut client, "CREATE TABLE dbo.depois (id int)".into())).await
            .expect("a espera não pode prender o DDL").unwrap();
        assert!(waiting.await.unwrap().typed_rows.is_empty());
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn alter_service_da_os_mesmos_grupos_com_ordem_fisica_diferente() {
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let (life, other) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        run(node, &life, &mut session(node, "master"), "CREATE DATABASE Mensagens").await;
        let (mut first, mut second) = (session(node, "Mensagens"), session(node, "Mensagens"));
        for sql in ["CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino", "CREATE SERVICE A ON QUEUE dbo.origem ([DEFAULT])", "CREATE SERVICE B ON QUEUE dbo.origem ([DEFAULT])"] {
            run(node, &life, &mut first, sql).await;
        }
        // Abrir numa ordem e confirmar na outra: o líder e os seguidores gravam as linhas em posições diferentes.
        let open = "BEGIN TRANSACTION; DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE A TO SERVICE 'B' WITH ENCRYPTION = OFF";
        run(node, &life, &mut first, open).await;
        run(node, &other, &mut second, open).await;
        run(node, &other, &mut second, "COMMIT").await;
        run(node, &life, &mut first, "COMMIT").await;
        let groups = run(node, &life, &mut first, "SELECT CAST(conversation_group_id AS varchar(36)) FROM sys.conversation_endpoints").await.typed_rows;
        assert_eq!(groups.len(), 2);
        for group in groups {
            run(node, &life, &mut first, &format!("DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE B TO SERVICE 'A' WITH ENCRYPTION = OFF; \
                MOVE CONVERSATION @h TO '{}'", group[0].to_string_repr())).await;
        }
        run(node, &life, &mut first, "ALTER SERVICE A ON QUEUE dbo.destino").await;
        let mut seen = Vec::new();
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            seen.push(engine.execute_in_session_strict(&mut session(replica, "Mensagens"),
                "SELECT conversation_handle, conversation_group_id FROM sys.conversation_endpoints ORDER BY conversation_handle").unwrap().typed_rows);
        }
        assert_eq!(seen[0].len(), 4);
        assert!(seen.iter().all(|rows| *rows == seen[0]), "{seen:?}");
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn porta_rw_nao_mostra_alteracao_pendente_de_outra_sessao() {
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let (a, b) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut alice, mut bob) = (session(node, "master"), session(node, "master"));
        run(node, &a, &mut alice, "CREATE TABLE dbo.t (id int PRIMARY KEY, v int)").await;
        run(node, &a, &mut alice, "INSERT dbo.t VALUES (1, 1)").await;
        run(node, &b, &mut bob, "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED").await;
        for (end, after) in [("ROLLBACK", 1), ("COMMIT", 2)] {
            run(node, &a, &mut alice, "BEGIN TRANSACTION").await;
            run(node, &a, &mut alice, "INSERT dbo.t VALUES (2, 1)").await;
            for (own, expected) in [(true, 2), (false, 1)] {
                for sql in ["SELECT COUNT(*) FROM dbo.t", "SELECT COUNT(*) FROM dbo.t WITH (NOLOCK)", "SELECT rows FROM sys.partitions WHERE object_id = OBJECT_ID('dbo.t')"] {
                    let (life, client) = if own { (&a, &mut alice) } else { (&b, &mut bob) };
                    assert_eq!(run(node, life, client, sql).await.typed_rows[0][0].to_i64().unwrap(), expected, "{sql}, própria: {own}");
                }
                for (sql, column) in [("EXEC sp_spaceused 't'", 1), ("EXEC sp_statistics 't'", 10)] {
                    let (life, client) = if own { (&a, &mut alice) } else { (&b, &mut bob) };
                    assert_eq!(run(node, life, client, sql).await.typed_rows[0][column].to_string_repr(), expected.to_string(), "{sql}, própria: {own}");
                }
            }
            run(node, &a, &mut alice, end).await;
            assert_eq!(run(node, &b, &mut bob, "SELECT COUNT(*) FROM dbo.t").await.typed_rows[0][0].to_i64().unwrap(), after, "{end}");
        }
        // A escrita em READ UNCOMMITTED continua esperando a linha em disputa.
        run(node, &a, &mut alice, "BEGIN TRANSACTION").await;
        run(node, &a, &mut alice, "UPDATE dbo.t SET v = 7 WHERE id = 1").await;
        bob.lock_timeout = 0;
        assert!(matches!(node.execute_v4(&b, &mut bob, "UPDATE dbo.t SET v = 9 WHERE v = 7".into()).await, Err(CasError::Sql { number: 1222, .. })));
        // READPAST pula a linha em disputa sem avaliar o valor pendente, que aqui daria divisão por zero.
        run(node, &a, &mut alice, "UPDATE dbo.t SET v = 0 WHERE id = 1").await;
        for sql in ["SET TRANSACTION ISOLATION LEVEL READ COMMITTED", "BEGIN TRANSACTION"] { run(node, &b, &mut bob, sql).await; }
        let free = run(node, &b, &mut bob, "SELECT id FROM dbo.t WITH (READPAST) WHERE 10 / v = 10").await.typed_rows;
        assert_eq!(free, vec![vec![SqlValue::I32(2)]]);
        run(node, &b, &mut bob, "ROLLBACK").await;
        run(node, &a, &mut alice, "ROLLBACK").await;
        stop_all(nodes).await;
    }

    #[test]
    fn identidade_ledger_nao_repete_com_indice_atrasado() {
        let leader = Leader::default();
        let ids: Vec<_> = [7, 7, 9, 8, 9].map(|applied| leader.next_ledger_transaction(applied).unwrap()).into();
        assert!(ids.is_sorted_by(|a, b| a < b), "{ids:?}");
        assert!(ids.iter().all(|id| id & 0xFFFF >= 0x8000));
        leader.ledger.lock().unwrap().1 = 0x7FFF;
        assert!(leader.next_ledger_transaction(9).is_err());
        assert!(leader.next_ledger_transaction(10).unwrap() > ids[4]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ledger_v4_confere_nos_tres_com_commits_disputados() {
        let (_group, nodes, writer) = setup_with(1 << 20).await;
        let node = nodes[writer].as_ref().unwrap();
        let (a, b) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let mut alice = session(node, "master");
        run(node, &a, &mut alice, "CREATE DATABASE Cofre").await;
        let (mut alice, mut bob) = (session(node, "Cofre"), session(node, "Cofre"));
        run(node, &a, &mut alice, "CREATE TABLE dbo.contas (id int NOT NULL PRIMARY KEY, saldo int) WITH (LEDGER = ON)").await;
        run(node, &a, &mut alice, "INSERT dbo.contas VALUES(1,100),(2,50)").await;
        for (life, client, id) in [(&a, &mut alice, 1), (&b, &mut bob, 2)] {
            run(node, life, client, "BEGIN TRANSACTION").await;
            run(node, life, client, &format!("UPDATE dbo.contas SET saldo=saldo+1 WHERE id={id}")).await;
        }
        let (one, two) = tokio::join!(node.execute_v4(&a, &mut alice, "COMMIT".into()), node.execute_v4(&b, &mut bob, "COMMIT".into()));
        one.unwrap();
        two.unwrap();
        let digest = run(node, &a, &mut alice, "EXEC sys.sp_generate_database_ledger_digest").await.typed_rows[0][0].to_string_repr();
        let verify = format!("EXEC sys.sp_verify_database_ledger N'{}'", digest.replace('\'', "''"));
        run(node, &a, &mut alice, "DELETE dbo.contas WHERE id=2").await;
        run(node, &a, &mut alice, &verify).await;
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            let mut reader = session(replica, "Cofre");
            engine.execute_in_session_strict(&mut reader, &verify).unwrap();
            let rows = engine.execute_in_session_strict(&mut reader, "SELECT id, saldo FROM dbo.contas").unwrap();
            assert_eq!(rows.typed_rows, vec![vec![SqlValue::I32(1), SqlValue::I32(101)]]);
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn agent_v4_roda_no_lider_sem_cancelar_transacao_aberta() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let (life, other) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut client, mut open) = (session(node, "master"), session(node, "master"));
        for sql in ["CREATE TABLE t(id INT PRIMARY KEY)", "CREATE TABLE livre(id INT)", "INSERT t VALUES(1)",
            "EXEC msdb.dbo.sp_add_job @job_name=N'carga'",
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'um', @command=N'INSERT t VALUES(7)', @on_success_action=3",
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'dois', @command=N'INSERT t VALUES(1)', @on_success_action=3",
            "EXEC msdb.dbo.sp_add_jobstep @job_name=N'carga', @step_name=N'tres', @command=N'INSERT t VALUES(9)'",
            "EXEC msdb.dbo.sp_start_job @job_name=N'carga'"] { run(node, &life, &mut client, sql).await; }
        run(node, &other, &mut open, "BEGIN TRANSACTION").await;
        run(node, &other, &mut open, "INSERT livre VALUES(5)").await;
        for _ in 0..4 { node.run_agent_tick().await.unwrap(); }
        run(node, &other, &mut open, "COMMIT").await;
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let engine = replica.machine.engine().unwrap();
            let rows = engine.execute_in_session_strict(&mut session(replica, "master"), "SELECT id FROM t UNION ALL SELECT id FROM livre ORDER BY id").unwrap();
            let rows: Vec<_> = rows.typed_rows.iter().map(|row| row[0].to_i64().unwrap()).collect();
            assert_eq!(rows, [1, 5, 7], "o passo dois falha, encerra o job e não se repete");
            assert!(engine.agent.lock().unwrap().next_raft_work(chrono::Utc::now()).is_none());
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rollback_funciona_depois_de_mudar_a_politica() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT)").await;
        for (end, ok) in [("ROLLBACK", true), ("COMMIT", false)] {
            run(node, &life, &mut client, "BEGIN TRANSACTION").await;
            run(node, &life, &mut client, "INSERT t VALUES(1)").await;
            let work = node.machine.v4_leader.local.lock().unwrap().transactions[life.as_ref()].clone();
            work.state.lock().unwrap().policy += 1;
            assert_eq!(node.execute_v4(&life, &mut client, end.into()).await.is_ok(), ok, "{end}");
            assert!(client.current_txn.is_none() && client.trancount == 0);
            assert!(node.machine.engine().unwrap().txn.lock().unwrap().active_txns().is_empty());
        }
        assert_eq!(run(node, &life, &mut client, "SELECT COUNT(*) FROM t").await.typed_rows[0][0].to_i64().unwrap(), 0);
        stop_all(nodes).await;
    }

    #[test]
    fn queda_de_epoca_espera_o_lote_sair_antes_de_desfazer() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = SessionState::default();
        engine.execute_in_session_strict(&mut client, "CREATE TABLE t(id INT); BEGIN TRANSACTION; INSERT t VALUES(1)").unwrap();
        let tid = client.current_txn.unwrap();
        let epoch = LeaderEpoch { term: 1, node_id: 1 };
        machine.v4_leader.observe_epoch(epoch).unwrap();
        let work = Arc::new(Transaction { engine: engine.clone(), epoch, life: Arc::downgrade(&life), canceled: false.into(), decision: Mutex::default(),
            idle: Condvar::new(), ledger: false.into(), state: Mutex::new(TransactionState { tid: Some(tid), policy: 0, counters: BTreeMap::new(), running: true }) });
        machine.v4_leader.local.lock().unwrap().transactions.insert(*life, work.clone());
        let next = machine.clone();
        let applier = std::thread::spawn(move || next.v4_leader.observe_epoch(LeaderEpoch { term: 2, node_id: 2 }));
        while !work.canceled.load(Ordering::Acquire) { std::thread::yield_now(); }
        std::thread::sleep(Duration::from_millis(100));
        assert!(!applier.is_finished() && change_set::is_open(&engine, tid), "desfazer com o lote em execução corromperia o undo");
        work.release();
        applier.join().unwrap().unwrap();
        assert!(!change_set::is_open(&engine, tid));
        assert!(machine.v4_leader.local.lock().unwrap().transactions.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_lider_command_drena_sem_reter_o_gate() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let (life, ddl) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut trans, mut other) = (session(node, "master"), session(node, "master"));
        run(node, &life, &mut trans, "CREATE TABLE a(id INT)").await;
        run(node, &life, &mut trans, "BEGIN TRANSACTION").await;
        run(node, &life, &mut trans, "INSERT a VALUES(7)").await;
        let mut command = Box::pin(node.execute_v4(&ddl, &mut other, "CREATE TABLE b(id INT)".into()));
        assert!(tokio::time::timeout(Duration::from_millis(250), &mut command).await.is_err());
        assert!(node.machine.gate.try_lock().is_ok());
        run(node, &life, &mut trans, "COMMIT").await;
        tokio::time::timeout(PROPOSE_TIMEOUT, command).await.unwrap().unwrap();
        assert!(node.machine.engine().unwrap().catalog.lock().unwrap().table_exists_in_db("master", "dbo", "b"));
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn encerramento_v4_espera_commit_sem_propor_drain() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT)").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "INSERT t VALUES(1)").await;
        let mut shutdown = Box::pin(node.prepare_shutdown(Duration::from_secs(10)));
        assert!(tokio::time::timeout(Duration::from_millis(250), &mut shutdown).await.is_err());
        run(node, &life, &mut client, "COMMIT").await;
        drop(shutdown.await.unwrap());
        run(node, &life, &mut client, "CREATE TABLE #tmp(v INT)").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "INSERT t VALUES(2)").await;
        run(node, &life, &mut client, "INSERT #tmp VALUES(7)").await;
        drop(node.prepare_shutdown(Duration::from_secs(4)).await.expect("transação esquecida aberta não impede a parada"));
        assert!(matches!(node.execute_v4(&life, &mut client, "COMMIT".into()).await, Err(CasError::Sql { number: 40512, .. })));
        assert_eq!(run(node, &life, &mut client, "SELECT id FROM t").await.typed_rows, vec![vec![SqlValue::I32(1)]]);
        assert_eq!(run(node, &life, &mut client, "SELECT COUNT(*) FROM #tmp").await.typed_rows[0][0].to_i64().unwrap(), 0, "a temporária volta junto");

        // Lote em execução com transação aberta: a que espera em WAITFOR para, e o nó encerra. A que está presa no motor faz a parada
        // ser recusada; ao terminar, o próprio lote desfaz a transação. Nos dois casos não sobra nada sem dono.
        for stuck in [false, true] {
            run(node, &life, &mut client, "BEGIN TRANSACTION").await;
            run(node, &life, &mut client, "INSERT t VALUES(3)").await;
            run(node, &life, &mut client, "INSERT #tmp VALUES(8)").await;
            let engine = node.machine.engine().unwrap();
            let holder = stuck.then(|| std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                let _catalog = engine.catalog.lock().unwrap();
                std::thread::sleep(Duration::from_secs(4));
            }));
            let sql = if stuck { "WAITFOR DELAY '00:00:01'; SELECT COUNT(*) FROM t" } else { "WAITFOR DELAY '00:00:08'" };
            let (batch, stopped) = tokio::join!(node.execute_v4(&life, &mut client, sql.into()), node.prepare_shutdown(Duration::from_secs(3)));
            assert_eq!(stopped.is_err(), stuck);
            drop(stopped);
            if let Some(holder) = holder { holder.join().unwrap(); }
            assert!(matches!(batch, Err(CasError::Sql { number: 40512, .. })), "{batch:?}");
            assert!(client.current_txn.is_none() && !node.machine.v4_leader.busy().unwrap());
            assert!(node.machine.engine().unwrap().txn.lock().unwrap().active_txns().is_empty());
            for (sql, count) in [("SELECT COUNT(*) FROM t", 1), ("SELECT COUNT(*) FROM #tmp", 0)] {
                assert_eq!(run(node, &life, &mut client, sql).await.typed_rows[0][0].to_i64().unwrap(), count, "{sql}");
            }
        }
        drop(node.prepare_shutdown(Duration::from_secs(4)).await.expect("a recusa anterior não impede a próxima parada"));
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_lider_epoca_reverte_aberta_e_preserva_confirmada() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let (committed, lost) = (Arc::new(Uuid::new_v4()), Arc::new(Uuid::new_v4()));
        let (mut client, mut old) = (session(node, "master"), session(node, "master"));
        run(node, &committed, &mut client, "CREATE TABLE t(id INT PRIMARY KEY)").await;
        run(node, &committed, &mut client, "INSERT t VALUES(1)").await;
        run(node, &lost, &mut old, "BEGIN TRANSACTION").await;
        run(node, &lost, &mut old, "INSERT t VALUES(2)").await;
        let stopped = node.machine.clone();
        tokio::task::spawn_blocking(move || stopped.v4_leader.sweep(None)).await.unwrap().unwrap();
        assert!(matches!(node.execute_v4(&lost, &mut old, "COMMIT".into()).await,
            Err(CasError::Sql { number: 40512, .. })));
        assert!(old.current_txn.is_none());
        for replica in nodes.iter().flatten() {
            replica.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
            let rows = replica.machine.engine().unwrap().execute_in_session_strict(&mut session(replica, "master"), "SELECT id FROM t").unwrap();
            assert_eq!(rows.typed_rows, vec![vec![SqlValue::I32(1)]]);
        }
        stop_all(nodes).await;
    }

    #[test]
    fn v4_fallback_so_aceita_colunas_independentes_da_ordem() {
        let (group, _listeners) = Group::new();
        let machine = group.machine(0);
        let engine = machine.engine().unwrap();
        let mut session = SessionState::default();
        engine.execute_in_session_strict(&mut session, "CREATE TABLE t(id INT PRIMARY KEY, v INT, g UNIQUEIDENTIFIER); INSERT t VALUES(1,2,NULL)").unwrap();
        for (sql, ok) in [("UPDATE t SET v=v+1", true), ("DELETE FROM t", true), ("ALTER TABLE t ADD n INT NOT NULL DEFAULT 10", true), ("UPDATE t SET id=id+1", false),
            ("UPDATE t SET g=NEWID()", false), ("ALTER TABLE t ADD seq INT IDENTITY(1,1)", false)] {
            let stmt = cassql_sql_parser::parse_sql(sql).unwrap().pop().unwrap();
            assert_eq!(validate_command(&engine, "master", &stmt, sql).is_ok(), ok, "{sql}");
        }
        engine.execute_in_session_strict(&mut session, "CREATE INDEX ix ON t(v)").unwrap();
        let sql = "UPDATE t SET v=v+1";
        let stmt = cassql_sql_parser::parse_sql(sql).unwrap().pop().unwrap();
        assert!(matches!(validate_command(&engine, "master", &stmt, sql), Err(CasError::Sql { number: 40510, .. })));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn command_v4_default_em_tabela_preenchida_usa_um_valor_e_recusa_newid() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let mut client = session(node, "master");
        let life = Arc::new(Uuid::new_v4());
        run(node, &life, &mut client, "CREATE TABLE t(id INT PRIMARY KEY)").await;
        run(node, &life, &mut client, "INSERT t VALUES(1),(2)").await;
        run(node, &life, &mut client, "ALTER TABLE t ADD d DATETIME2 NOT NULL DEFAULT SYSDATETIME()").await;
        let result = node.machine.engine().unwrap().execute_in_session_strict(&mut client, "SELECT COUNT(DISTINCT d) FROM t").unwrap();
        assert_eq!(result.typed_rows[0][0].to_i64().unwrap(), 1);
        for sql in ["ALTER TABLE t ADD g UNIQUEIDENTIFIER NOT NULL DEFAULT NEWID()", "ALTER TABLE t ADD g UNIQUEIDENTIFIER NULL DEFAULT NEWID() WITH VALUES"] {
            assert!(matches!(node.execute_v4(&life, &mut client, sql.into()).await, Err(CasError::Sql { number: 40510, .. })), "{sql}");
        }
        run(node, &life, &mut client, "ALTER TABLE t ADD g UNIQUEIDENTIFIER NULL DEFAULT NEWID()").await;
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_contadores_falha_ciclo_e_reinicio() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT IDENTITY(1,1) PRIMARY KEY, marca INT UNIQUE)").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(10)").await;
        assert!(node.execute_v4(&life, &mut client, "INSERT t(marca) VALUES(10)".into()).await.is_err());
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(20)").await;
        run(node, &life, &mut client, "ROLLBACK").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(30)").await;
        assert_eq!(run(node, &life, &mut client, "SELECT MAX(id) FROM t").await.typed_rows[0][0].to_i64().unwrap(), 4);
        run(node, &life, &mut client, "CREATE SEQUENCE s AS INT START WITH 2 INCREMENT BY -1 MINVALUE 1 MAXVALUE 2 CYCLE").await;
        for value in [2, 1, 2] {
            assert_eq!(run(node, &life, &mut client, "SELECT NEXT VALUE FOR s").await.typed_rows[0][0].to_i64().unwrap(), value);
        }
        run(node, &life, &mut client, "ALTER SEQUENCE s RESTART WITH 1").await;
        assert_eq!(run(node, &life, &mut client, "SELECT NEXT VALUE FOR s").await.typed_rows[0][0].to_i64().unwrap(), 1);
        run(node, &life, &mut client, "DBCC CHECKIDENT('t', RESEED, 15)").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(40)").await;
        assert_eq!(run(node, &life, &mut client, "SELECT MAX(id) FROM t").await.typed_rows[0][0].to_i64().unwrap(), 16);
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_identity_explicito_considera_o_que_a_transacao_ja_usou() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        for (table, step) in [("sobe", 1), ("desce", -1)] {
            run(node, &life, &mut client, &format!("CREATE TABLE {table}(id INT IDENTITY(1,{step}) PRIMARY KEY, marca INT)")).await;
            // Com o segundo valor aquém do primeiro, e depois de TRUNCATE na mesma transação.
            for (start, far, near) in [("SELECT 1", 100, 5), ("TRUNCATE TABLE", 7, 3)] {
                let start = if start.starts_with("TRUNCATE") { format!("{start} {table}") } else { start.to_owned() };
                for sql in [format!("SET IDENTITY_INSERT {table} ON"), "BEGIN TRANSACTION".into(), start,
                    format!("INSERT {table}(id, marca) VALUES({}, 1)", far * step), format!("INSERT {table}(id, marca) VALUES({}, 2)", near * step)] {
                    run(node, &life, &mut client, &sql).await;
                }
                let current = run(node, &life, &mut client, &format!("SELECT IDENT_CURRENT('{table}')")).await;
                assert_eq!(current.typed_rows[0][0].to_i64().unwrap(), far * step, "{table}, antes do COMMIT");
                for sql in ["COMMIT".to_owned(), format!("SET IDENTITY_INSERT {table} OFF"), format!("INSERT {table}(marca) VALUES(3)")] {
                    run(node, &life, &mut client, &sql).await;
                }
                let next = run(node, &life, &mut client, &format!("SELECT id FROM {table} WHERE marca = 3")).await;
                assert_eq!(next.typed_rows[0][0].to_i64().unwrap(), (far + 1) * step, "{table}");
            }
        }
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_sem_alteracao_nao_vai_ao_log_e_erro_atualiza_a_sessao() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT PRIMARY KEY)").await;
        run(node, &life, &mut client, "INSERT t VALUES(1)").await;
        node.node.authorize_read(PROPOSE_TIMEOUT).await.unwrap();
        let before = node.node.status().applied;
        run(node, &life, &mut client, "SELECT id FROM t").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "SELECT id FROM t").await;
        run(node, &life, &mut client, "COMMIT").await;
        assert_eq!(node.node.status().applied, before);
        assert!(client.current_txn.is_none() && client.trancount == 0);
        assert!(node.machine.engine().unwrap().txn.lock().unwrap().active_txns().is_empty());

        run(node, &life, &mut client, "CREATE TABLE #tmp(v INT)").await;
        client.xact_abort = true;
        run(node, &life, &mut client, "BEGIN TRANSACTION").await;
        run(node, &life, &mut client, "INSERT #tmp VALUES(7)").await;
        assert!(node.execute_v4(&life, &mut client, "INSERT t VALUES(1)".into()).await.is_err());
        assert!(client.current_txn.is_none() && client.trancount == 0);
        assert_eq!(run(node, &life, &mut client, "SELECT COUNT(*) FROM #tmp").await.typed_rows[0][0].to_i64().unwrap(), 0);
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_definicao_de_temporaria_dentro_da_transacao() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT PRIMARY KEY, v INT)").await;
        run(node, &life, &mut client, "INSERT t VALUES(1, 10)").await;
        for sql in ["BEGIN TRANSACTION", "CREATE TABLE #a(id INT, v INT)", "INSERT #a VALUES(2, 20)", "SELECT id + 2 AS id, v INTO #b FROM t",
            "CREATE INDEX ix_a ON #a(id)", "INSERT t SELECT id, v FROM #a", "INSERT t SELECT id, v FROM #b", "DROP TABLE #a", "DROP TABLE #b", "COMMIT TRANSACTION"] {
            run(node, &life, &mut client, sql).await;
        }
        run(node, &life, &mut client, "BEGIN TRANSACTION; SELECT 4 AS id, 40 AS v INTO #c; INSERT t SELECT id, v FROM #c; DROP TABLE #c; COMMIT").await;
        // A temporária apagada volta com o ROLLBACK.
        run(node, &life, &mut client, "CREATE TABLE #fica(v INT)").await;
        run(node, &life, &mut client, "INSERT #fica VALUES(7)").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION; INSERT t VALUES(5, 50); DROP TABLE #fica; ROLLBACK").await;
        assert_eq!(run(node, &life, &mut client, "SELECT v FROM #fica").await.typed_rows[0][0].to_i64().unwrap(), 7);
        // O índice da temporária também: o mesmo nome só pode ser criado de novo se o anterior foi desfeito.
        run(node, &life, &mut client, "BEGIN TRANSACTION; SAVE TRANSACTION s; CREATE INDEX ix ON #fica(v); ROLLBACK TRANSACTION s; COMMIT").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION; CREATE INDEX ix ON #fica(v); ROLLBACK").await;
        run(node, &life, &mut client, "CREATE INDEX ix ON #fica(v)").await;
        assert!(matches!(node.execute_v4(&life, &mut client, "CREATE INDEX ix ON #fica(v)".into()).await, Err(CasError::Sql { number: 1913, .. })));
        let rows = run(node, &life, &mut client, "SELECT id, v FROM t ORDER BY id").await.typed_rows;
        let rows: Vec<_> = rows.iter().map(|row| (row[0].to_i64().unwrap(), row[1].to_i64().unwrap())).collect();
        assert_eq!(rows, [(1, 10), (2, 20), (3, 10), (4, 40)]);
        stop_all(nodes).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn v4_truncate_savepoint_temporarias_e_leitura_propria() {
        let (_group, nodes, writer) = setup().await;
        let node = nodes[writer].as_ref().unwrap();
        let life = Arc::new(Uuid::new_v4());
        let mut client = session(node, "master");
        run(node, &life, &mut client, "CREATE TABLE t(id INT IDENTITY(1,1) PRIMARY KEY, marca INT)").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(10)").await;
        run(node, &life, &mut client, "CREATE TABLE #tmp(v INT)").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION externa").await;
        run(node, &life, &mut client, "SAVE TRANSACTION ponto").await;
        run(node, &life, &mut client, "BEGIN TRANSACTION interna").await;
        run(node, &life, &mut client, "INSERT #tmp VALUES(7)").await;
        assert_eq!(run(node, &life, &mut client, "SELECT COUNT(*) FROM #tmp").await.typed_rows[0][0].to_i64().unwrap(), 1);
        run(node, &life, &mut client, "COMMIT TRANSACTION interna").await;
        assert_eq!(client.trancount, 1);
        run(node, &life, &mut client, "TRUNCATE TABLE t").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(20)").await;
        assert_eq!(run(node, &life, &mut client, "SELECT marca FROM t").await.typed_rows[0][0].to_i64().unwrap(), 20);
        run(node, &life, &mut client, "ROLLBACK TRANSACTION ponto").await;
        assert_eq!(run(node, &life, &mut client, "SELECT marca FROM t").await.typed_rows[0][0].to_i64().unwrap(), 10);
        assert_eq!(run(node, &life, &mut client, "SELECT COUNT(*) FROM #tmp").await.typed_rows[0][0].to_i64().unwrap(), 0);
        run(node, &life, &mut client, "TRUNCATE TABLE t").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(30)").await;
        run(node, &life, &mut client, "COMMIT TRANSACTION externa").await;
        run(node, &life, &mut client, "INSERT t(marca) VALUES(40)").await;
        assert_eq!(run(node, &life, &mut client, "SELECT MAX(id) FROM t").await.typed_rows[0][0].to_i64().unwrap(), 2);
        assert!(matches!(node.execute_v4(&life, &mut client, "SELECT 1/0 AS n INTO permanente".into()).await,
            Err(CasError::Sql { number: 40510, message }) if message.contains("SELECT INTO permanente")));
        stop_all(nodes).await;
    }
}
