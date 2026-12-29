use std::time::Duration;

use cassql_core::{CasError, CasResult};
use openraft::async_runtime::WatchReceiver;
use tokio::task::JoinSet;

use crate::{ClusterNode, LeaderEpoch, Payload, not_leader};

pub(crate) fn unavailable() -> CasError {
    CasError::Sql { number: 40510, message: "SQL Raft V2 exige suporte de todos os membros do grupo.".into() }
}

impl ClusterNode {
    pub async fn propose_sql_v2(&self, payload: Vec<u8>, epoch: LeaderEpoch) -> CasResult<u64> {
        let _membership = if self.applier.sql_v2_enabled() { None } else {
            Some(tokio::time::timeout(Duration::from_secs(2), self.replacement.lock()).await.map_err(|_| unavailable())?)
        };
        self.require_sql_v2(epoch).await?;
        if !self.applier.sql_v2_enabled() {
            // Garanta uma base legada para recuperar inclusive uma queda na primeira aplicação V2.
            let metrics = self.raft.metrics();
            if metrics.borrow_watched().snapshot.is_none() {
                self.raft.trigger().snapshot().await.map_err(|_| unavailable())?;
                self.raft.wait(Some(Duration::from_secs(2))).metrics(|metrics| metrics.snapshot.is_some(),
                    "checkpoint anterior ao formato SQL V2").await.map_err(|_| unavailable())?;
            }
        }
        self.check_snapshot_space()?;
        self.write_in_epoch(Payload::SqlV2 { sql_v2: payload }, epoch).await
    }

    pub async fn require_sql_v2(&self, epoch: LeaderEpoch) -> CasResult<()> {
        if self.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        if !self.network.sql_v2 { return Err(unavailable()); }
        if self.applier.sql_v2_enabled() { return Ok(()); }
        self.authorize_read(Duration::from_secs(2)).await?;
        if self.leader_epoch() != Some(epoch) { return Err(not_leader()); }
        if self.applier.sql_v2_enabled() { return Ok(()); }
        let membership = self.raft.metrics().borrow_watched().membership_config.clone();
        if membership.log_id().is_none() { return Err(unavailable()); }
        let mut probes = JoinSet::new();
        for (&id, peer) in membership.membership().nodes() {
            if id == self.node_id { continue; }
            let addr = peer.addr.clone();
            let network = self.network.clone();
            probes.spawn(async move { network.supports_sql_v2(id, &addr).await });
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(result) = probes.join_next().await {
                if !matches!(result, Ok(true)) { return Err(unavailable()); }
            }
            Ok(())
        }).await.map_err(|_| unavailable())??;
        if self.raft.metrics().borrow_watched().membership_config.log_id() != membership.log_id() {
            return Err(unavailable());
        }
        Ok(())
    }
}
