//! Troca planejada de líder e pedidos de um seguidor ao líder pelo canal autenticado do grupo.

use super::*;

/// Recebe o nó autenticado de origem e o pedido; devolve a resposta já codificada.
pub type PeerHandler = Box<dyn Fn(u64, Vec<u8>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<u8>> + Send>> + Send + Sync>;

fn sql(number: i32, message: &str) -> CasError { CasError::Sql { number, message: message.into() } }

impl ClusterNode {
    /// Só o primeiro registro vale. O tratador não pode reter o nó: o encerramento exige ser o último dono.
    pub fn set_peer_handler(&self, handler: PeerHandler) { let _ = self.network.handler.set(handler); }

    /// `None`: o pedido pode ter chegado, mas a resposta não voltou.
    pub async fn request_leader(&self, frame: &[u8], limit: Duration) -> CasResult<Option<Vec<u8>>> {
        let leader = self.current_leader().filter(|leader| *leader != self.node_id).ok_or_else(not_leader)?;
        let peer = self.raft.metrics().borrow_watched().committed_membership_config.membership().get_node(&leader)
            .or_else(|| self.peers.get(&leader)).cloned().ok_or_else(not_leader)?;
        Ok(tokio::time::timeout(limit, self.network.group_request(leader, &peer.addr, frame)).await.ok().and_then(Result::ok))
    }

    /// O destino está conectado, tem o próprio log e é votante.
    pub fn can_lead(&self, id: u64) -> bool {
        id != self.node_id && self.is_voter(id)
            && self.status().members.iter().any(|member| member.id == id && member.connected == Some(true) && member.log_lost != Some(true))
    }

    /// Entrega a liderança a `to`. Quem chama já fechou a admissão e esperou as transações. Enquanto troca, o consenso recusa gravações;
    /// o destino só se candidata com o log deste líder gravado em disco. Sem desfecho no prazo, a eleição normal resolve.
    pub async fn transfer_leader(&self, to: u64, epoch: LeaderEpoch, limit: Duration) -> CasResult<()> {
        let busy = || sql(40510, "Há uma troca de nó ou de certificado em andamento; aguarde e repita o failover.");
        let unfit = || sql(41142, "A réplica de destino não está sincronizada com a primária; nada mudou.");
        let _membership = self.replacement.try_lock().map_err(|_| busy())?;
        let membership = self.raft.metrics().borrow_watched().committed_membership_config.clone();
        let stable = self.raft.with_raft_state(move |state| {
            state.membership_state.committed().as_ref() == membership.as_ref() && state.membership_state.committed() == state.membership_state.effective()
        }).await.map_err(storage_error)?;
        if !stable { return Err(busy()); }
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if self.leader_epoch() != Some(epoch) { return Err(not_leader()); }
            let last = self.raft.metrics().borrow_watched().last_log_index;
            let current = self.status().members.into_iter().find(|member| member.id == to).is_some_and(|member| member.replicated >= last);
            if current && self.can_lead(to) { break; }
            if tokio::time::Instant::now() >= deadline { return Err(unfit()); }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.raft.trigger().transfer_leader(to).await.map_err(storage_error)?;
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let status = self.status();
            if status.term > epoch.term && status.leader == Some(to) { return Ok(()); }
            if tokio::time::Instant::now() >= deadline {
                return Err(sql(41131, "O failover foi iniciado, mas a nova primária não foi confirmada no prazo; confira o painel antes de repetir."));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
