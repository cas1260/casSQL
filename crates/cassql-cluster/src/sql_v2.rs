use std::time::Duration;

use cassql_core::{CasError, CasResult};
use openraft::async_runtime::WatchReceiver;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::{ClusterNode, LeaderEpoch, Payload, not_leader};

pub(crate) fn unavailable() -> CasError {
    CasError::Sql { number: 40510, message: "SQL Raft V2 exige suporte de todos os membros do grupo.".into() }
}

pub(crate) fn unavailable_v3() -> CasError {
    CasError::Sql { number: 40510, message: "SQL Raft V3 exige atualizar todos os membros do grupo para 0.2.6 ou posterior.".into() }
}

/// Causa passageira, sempre antes de propor: o nó pode estar atualizado, e repetir o comando resolve.
fn unconfirmed(v3: bool, cause: &str) -> CasError {
    let version = if v3 { "V3" } else { "V2" };
    CasError::Sql { number: 40510, message: format!("Suporte ao SQL Raft {version} ainda não confirmado: {cause}. Nada foi gravado; repita o comando.") }
}

const REPLACING: &str = "há uma troca de nó em andamento";
const NO_IMAGE: &str = "a cópia local anterior ao formato novo não ficou pronta a tempo";

/// Prazo de todo o preparo. Fica abaixo dos 8 s da proposta no servidor, que devolveria resultado indeterminado sem nada proposto.
const PREPARE_LIMIT: Duration = Duration::from_secs(6);

impl ClusterNode {
    pub async fn propose_sql_v2(&self, payload: Vec<u8>, epoch: LeaderEpoch) -> CasResult<u64> {
        let deadline = Instant::now() + PREPARE_LIMIT;
        let _membership = if self.applier.sql_v2_enabled() { None } else {
            Some(tokio::time::timeout(Duration::from_secs(2), self.replacement.lock()).await.map_err(|_| unconfirmed(false, REPLACING))?)
        };
        self.require_sql_v2(epoch).await?;
        if !self.applier.sql_v2_enabled() { self.first_image(false, deadline).await?; }
        self.check_snapshot_space()?;
        self.write_in_epoch(Payload::SqlV2 { sql_v2: payload }, epoch).await
    }

    pub async fn require_sql_v2(&self, epoch: LeaderEpoch) -> CasResult<()> {
        self.require_sql(epoch, false).await
    }

    pub async fn propose_sql_v3(&self, payload: Vec<u8>, epoch: LeaderEpoch) -> CasResult<u64> {
        let deadline = Instant::now() + PREPARE_LIMIT;
        let _membership = if self.applier.sql_v3_enabled() { None } else {
            Some(tokio::time::timeout(Duration::from_secs(2), self.replacement.lock()).await.map_err(|_| unconfirmed(true, REPLACING))?)
        };
        self.require_sql(epoch, true).await?;
        if !self.applier.sql_v3_enabled() { self.first_image(true, deadline).await?; }
        self.check_snapshot_space()?;
        self.write_in_epoch(Payload::SqlV3 { sql_v3: payload }, epoch).await
    }

    /// Garanta uma base no formato anterior, para recuperar inclusive uma queda na primeira aplicação do novo.
    async fn first_image(&self, v3: bool, deadline: Instant) -> CasResult<()> {
        if self.raft.metrics().borrow_watched().snapshot.is_some() { return Ok(()); }
        self.raft.trigger().snapshot().await.map_err(|_| unconfirmed(v3, NO_IMAGE))?;
        self.raft.wait(Some(deadline.saturating_duration_since(Instant::now()))).metrics(|metrics| metrics.snapshot.is_some(),
            "checkpoint anterior ao formato SQL novo").await.map(|_| ()).map_err(|_| unconfirmed(v3, NO_IMAGE))
    }

    async fn require_sql(&self, epoch: LeaderEpoch, v3: bool) -> CasResult<()> {
        let unavailable = if v3 { unavailable_v3 } else { unavailable };
        let enabled = || if v3 { self.applier.sql_v3_enabled() } else { self.applier.sql_v2_enabled() };
        if self.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        if !(if v3 { self.network.sql_v3 } else { self.network.sql_v2 }) { return Err(unavailable()); }
        if enabled() { return Ok(()); }
        self.authorize_read(Duration::from_secs(2)).await?;
        if self.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        if enabled() { return Ok(()); }
        let membership = self.raft.metrics().borrow_watched().membership_config.clone();
        if membership.log_id().is_none() { return Err(unconfirmed(v3, "a filiação do grupo ainda não foi confirmada")); }
        let mut probes = JoinSet::new();
        for (&id, peer) in membership.membership().nodes() {
            if id == self.node_id { continue; }
            let addr = peer.addr.clone();
            let network = self.network.clone();
            probes.spawn(async move {
                (id, if v3 { network.supports_sql_v3(id, &addr).await } else { network.supports_sql_v2(id, &addr).await })
            });
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(result) = probes.join_next().await {
                match result {
                    Ok((_, true)) => {}
                    // Versão antiga fecha a conexão ao ver a sondagem: não dá para distinguir de nó sem contato.
                    Ok((id, false)) => {
                        let CasError::Sql { number, message } = unavailable() else { return Err(unavailable()); };
                        return Err(CasError::Sql { number, message: format!("{message} O nó {id} não confirmou: versão anterior ou sem contato.") });
                    }
                    Err(_) => return Err(unconfirmed(v3, "a consulta a um nó foi interrompida")),
                }
            }
            Ok(())
        }).await.map_err(|_| unconfirmed(v3, "um nó demorou a responder"))??;
        if self.raft.metrics().borrow_watched().membership_config.log_id() != membership.log_id() {
            return Err(unconfirmed(v3, "a filiação do grupo mudou durante a conferência"));
        }
        Ok(())
    }
}
