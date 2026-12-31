use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::Ordering;
use std::time::Duration;

use cassql_core::{CasError, CasResult};
use openraft::async_runtime::WatchReceiver;
use openraft::raft::WriteOption;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::{ClusterNode, LeaderEpoch, Payload, ReplacementOperator};

pub const MAX_SQL_V4_ENTRY_BYTES: usize = 32 * 1024 * 1024;
pub const ENABLE_SQL_V4_COMMAND: &str = "EXEC cassql_enable_raft_v4";


#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SqlV4Record {
    pub(crate) sql_v4: SqlV4,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlV4 {
    id: Uuid,
    epoch: LeaderEpoch,
    body: SqlV4Body,
    digest: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SqlV4Body {
    /// Somente o caminho interno de formação sinalizado pelo servidor.
    Bootstrap,
    Enable { operator: ReplacementOperator },
    /// Comando isolado: DDL ou, após desfazer a tentativa local, DML V3 homologado para fallback.
    Command { command_json: String },
    /// JSON de `ChangeSet`, com linhas e contadores, sem converter a carga em vetor de números.
    Finish {
        committed: bool,
        changes_json: String,
        policy_index: u64,
        resources: BTreeMap<String, String>,
    },
}

impl SqlV4 {
    pub fn new(id: Uuid, epoch: LeaderEpoch, body: SqlV4Body) -> CasResult<Self> {
        let mut entry = Self { id, epoch, body, digest: [0; 32] };
        entry.digest = entry.calculate_digest()?;
        entry.validate(epoch)?;
        Ok(entry)
    }

    pub fn id(&self) -> Uuid { self.id }
    pub fn digest(&self) -> [u8; 32] { self.digest }
    pub fn epoch(&self) -> LeaderEpoch { self.epoch }
    pub fn body(&self) -> &SqlV4Body { &self.body }

    fn calculate_digest(&self) -> io::Result<[u8; 32]> {
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &(&self.id, &self.epoch, &self.body)).map_err(io::Error::other)?;
        Ok(hash.finalize().into())
    }

    pub(crate) fn validate(&self, epoch: LeaderEpoch) -> io::Result<()> {
        use crate::disk::invalid;
        if self.id.is_nil() || self.epoch != epoch || self.digest != self.calculate_digest()? {
            return Err(invalid("UUID, época ou digest inválido na entrada SQL Raft V4"));
        }
        match &self.body {
            SqlV4Body::Bootstrap => Ok(()),
            SqlV4Body::Enable { operator } if !operator.login.is_empty() && operator.principal_id > 0 => Ok(()),
            SqlV4Body::Command { command_json } if !command_json.is_empty() => Ok(()),
            SqlV4Body::Finish { changes_json, .. } if !changes_json.is_empty() => Ok(()),
            _ => Err(invalid("corpo SQL Raft V4 incompleto")),
        }
    }
}

fn unavailable() -> CasError {
    CasError::Sql { number: 40510, message: format!(
        "SQL Raft V4 ainda não está ativo. Após atualizar todos os nós e fazer backup, execute {ENABLE_SQL_V4_COMMAND}. Não há volta sem backup.") }
}

fn replacement_in_progress() -> CasError {
    CasError::Sql { number: 40510, message: "Troca de nó Raft em andamento; repita a ativação SQL V4 depois da troca.".into() }
}

fn leader_changed() -> CasError {
    CasError::Sql { number: 976, message: "O líder Raft mudou durante a ativação SQL V4; execute no líder atual.".into() }
}

fn unconfirmed_node(id: u64) -> CasError {
    CasError::Sql { number: 40510, message: format!("O nó {id} não confirmou suporte ao SQL Raft V4; confira a versão e a conexão.") }
}

impl ClusterNode {
    pub fn sql_v4_enabled(&self) -> bool { self.sql_v4.load(std::sync::atomic::Ordering::Acquire) }
    pub fn sql_policy_index(&self) -> u64 { self.sql_policy_index.load(Ordering::Acquire) }

    /// O teto interrompe só trabalho novo; desfechos de transações admitidas continuam podendo compactar o log.
    pub fn admit_new_sql_v4(&self) -> CasResult<()> { self.check_snapshot_space() }

    /// Barreira para quem serve SQL. A sondagem de capacidade e o voto de seguidor não dependem dela.
    pub fn require_sql_v4_image(&self) -> CasResult<()> {
        if self.snapshot_index().is_some() { Ok(()) } else {
            Err(CasError::Sql { number: 976, message: "SQL Raft V4 aguarda a primeira imagem local verificada.".into() })
        }
    }

    pub async fn enable_sql_v4(&self, operator: ReplacementOperator, limit: Duration) -> CasResult<()> {
        if !self.applier.authorize_replacement(&operator) { return Err(forbidden()); }
        let _membership = self.replacement.try_lock().map_err(|_| replacement_in_progress())?;
        let epoch = self.leader_epoch().ok_or_else(leader_changed)?;
        let entry = SqlV4::new(Uuid::new_v4(), epoch, SqlV4Body::Enable { operator })?;
        self.activate_v4(entry, limit).await
    }

    async fn activate_v4(&self, entry: SqlV4, limit: Duration) -> CasResult<()> {
        let epoch = entry.epoch();
        if !self.network.sql_v4 { return Err(unavailable()); }
        self.require_sql_v4_image()?;
        let read = self.authorize_read(limit.min(Duration::from_secs(2))).await;
        if self.leader_epoch() != Some(epoch) { return Err(leader_changed()); }
        read?;
        if self.sql_v4_enabled() { return Ok(()); }
        let membership = self.raft.metrics().borrow_watched().committed_membership_config.clone();
        if membership.log_id().is_none() { return Err(replacement_in_progress()); }
        let mut probes = JoinSet::new();
        for (&id, peer) in membership.membership().nodes() {
            if id == self.node_id { continue; }
            let addr = peer.addr.clone();
            let network = self.network.clone();
            probes.spawn(async move {
                if tokio::time::timeout(limit.min(Duration::from_secs(2)), network.supports_sql_v4(id, &addr)).await.is_ok_and(|supports| supports) {
                    Ok(())
                } else { Err(unconfirmed_node(id)) }
            });
        }
        while let Some(result) = probes.join_next().await {
            if self.leader_epoch() != Some(epoch) { return Err(leader_changed()); }
            result.map_err(crate::storage_error)??;
        }
        // `replacement` exclui a troca neste líder. Detecte também filiação pendente herdada de outro termo.
        let same_membership = self.raft.with_raft_state(move |state| {
            state.membership_state.committed().as_ref() == membership.as_ref()
                && state.membership_state.committed() == state.membership_state.effective()
        }).await.map_err(crate::storage_error)?;
        if self.leader_epoch() != Some(epoch) { return Err(leader_changed()); }
        if !same_membership { return Err(replacement_in_progress()); }
        let _permit = self.proposal_permit()?;
        let leader = openraft::impls::leader_id_adv::LeaderId { term: epoch.term, node_id: epoch.node_id };
        let payload = crate::disk::check_sql_v4_entry_size(Payload::SqlV4(SqlV4Record { sql_v4: entry }), epoch)?;
        let (responder, response) = openraft::impls::ProgressResponder::complete_only();
        self.raft.write(payload)
            .with_option(WriteOption::expect_leader(leader))
            .responder(responder).await.map_err(crate::storage_error)?;
        let uncertain = || CasError::Sql { number: 40511, message: "Ativação SQL Raft V4 indeterminada; confira o estado antes de repetir.".into() };
        let result = tokio::time::timeout(limit, response).await.map_err(|_| uncertain())?.map_err(|_| uncertain())?;
        match result {
            Ok(_) if self.sql_v4_enabled() => Ok(()),
            Ok(_) => Err(forbidden()),
            Err(openraft::errors::ClientWriteError::ForwardToLeader(_)) => Err(leader_changed()),
            Err(openraft::errors::ClientWriteError::LogEntryDiscarded(_)) => Err(uncertain()),
            Err(error) => Err(crate::client_write_error(openraft::errors::RaftError::APIError(error))),
        }
    }

    pub async fn propose_sql_v4(&self, entry: SqlV4) -> CasResult<u64> {
        self.enqueue_sql_v4(entry).await?.await
    }

    /// Separa preparação/envio do prazo da resposta. Só timeout após entregar ao core é indeterminado.
    pub async fn enqueue_sql_v4(&self, entry: SqlV4) -> CasResult<impl std::future::Future<Output = CasResult<u64>> + Send> {
        if !self.sql_v4_enabled() || matches!(entry.body(), SqlV4Body::Enable { .. } | SqlV4Body::Bootstrap) { return Err(unavailable()); }
        let epoch = entry.epoch();
        if self.leader_epoch() != Some(epoch) { return Err(crate::not_leader()); }
        self.require_sql_v4_image()?;
        entry.validate(epoch)?;
        let applier = self.applier.clone();
        let payload = tokio::task::spawn_blocking(move || {
            let payload = crate::disk::check_sql_v4_entry_size(Payload::SqlV4(SqlV4Record { sql_v4: entry }), epoch)?;
            let Payload::SqlV4(record) = &payload else { unreachable!() };
            applier.validate_sql_v4(&record.sql_v4)?;
            Ok::<_, CasError>(payload)
        }).await.map_err(crate::storage_error)??;
        let _permit = self.proposal_permit()?;
        let leader = openraft::impls::leader_id_adv::LeaderId { term: epoch.term, node_id: epoch.node_id };
        let (responder, response) = openraft::impls::ProgressResponder::complete_only();
        self.raft.write(payload).with_leader(leader).responder(responder).await.map_err(crate::storage_error)?;
        Ok(async move {
            let uncertain = || CasError::Sql { number: 40511, message: "Resultado Raft indeterminado; confira o estado antes de reenviar a instrução.".into() };
            match response.await.map_err(|_| uncertain())? {
                Ok(result) => Ok(result.log_id.index),
                Err(openraft::errors::ClientWriteError::LogEntryDiscarded(_)) => Err(uncertain()),
                Err(error) => Err(crate::client_write_error(openraft::errors::RaftError::APIError(error))),
            }
        })
    }

    /// A formação usa a mesma prova de capacidade do upgrade antes de publicar uma entrada nova.
    /// O chamador é o bootstrap do servidor, sem sessões SQL admitidas.
    pub async fn bootstrap_sql_v4(&self, limit: Duration) -> CasResult<()> {
        if self.sql_v4_enabled() { return Ok(()); }
        let _membership = self.replacement.try_lock().map_err(|_| replacement_in_progress())?;
        let epoch = self.leader_epoch().ok_or_else(leader_changed)?;
        let entry = SqlV4::new(Uuid::new_v4(), epoch, SqlV4Body::Bootstrap)?;
        self.activate_v4(entry, limit).await
    }
}

fn forbidden() -> CasError { CasError::Sql { number: 229, message: "Ativar SQL Raft V4 exige CONTROL SERVER.".into() } }

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCH: LeaderEpoch = LeaderEpoch { term: 5, node_id: 1 };

    #[test]
    fn mensagens_de_ativacao_distinguem_troca_lider_e_no_sem_suporte() {
        assert!(matches!(replacement_in_progress(), CasError::Sql { number: 40510, message } if message.contains("Troca de nó")));
        assert!(matches!(leader_changed(), CasError::Sql { number: 976, message } if message.contains("líder Raft mudou")));
        assert!(matches!(unconfirmed_node(7), CasError::Sql { number: 40510, message } if message.contains("nó 7 não confirmou")));
    }

    #[test]
    fn v4_preserva_bytes_das_seis_variantes_legadas() {
        #[derive(Deserialize)]
        #[serde(untagged)]
        #[allow(dead_code)]
        enum Legacy {
            Sql(Vec<u8>),
            SqlV2 { sql_v2: Vec<u8> },
            SqlV3 { sql_v3: Vec<u8> },
            ReplaceNode(crate::RecordedReplacement),
            RotateLeaf(crate::network::rotation::RecordedRotation),
            Shard(crate::ShardTransition),
        }
        let id = "00000000-0000-0000-0000-000000000001";
        let operator = r#"{"login":"executor","principal_id":1}"#;
        let fingerprint = |value: u8| serde_json::to_string(&[value; 32]).unwrap();
        let a = fingerprint(1);
        let b = fingerprint(2);
        let fixtures = [
            "[0,1,255]".to_string(),
            r#"{"sql_v2":[0,1,255]}"#.into(),
            r#"{"sql_v3":[0,1,255]}"#.into(),
            format!(r#"{{"replacement":{{"request":"{id}","retired_id":2,"new_id":4,"raft_addr":"127.0.0.1:17760","tds_addr":"127.0.0.1:17761"}},"operator":{operator},"leaf_sha256":{a}}}"#),
            format!(r#"{{"rotation":{{"request":"{id}","node_id":4,"old_leaf":{a},"new_leaf":{b},"finalize":false}},"operator":{operator}}}"#),
            format!(r#"{{"shard_transaction":"{id}","expected":null,"next":{{"coordinator":1,"participants":[1],"prepared":[],"finalized":[],"decision":null,"released":false}}}}"#),
        ];
        for (which, text) in fixtures.iter().enumerate() {
            let decoded = serde_json::from_str::<Payload>(text).unwrap();
            assert_eq!(match decoded {
                Payload::Sql(_) => 0, Payload::SqlV2 { .. } => 1, Payload::SqlV3 { .. } => 2,
                Payload::ReplaceNode(_) => 3, Payload::RotateLeaf(_) => 4, Payload::Shard(_) => 5,
                Payload::SqlV4(_) => 6,
            }, which);
            assert_eq!(serde_json::to_vec(&decoded).unwrap(), text.as_bytes());
            assert!(serde_json::from_str::<Legacy>(text).is_ok());
        }
        let entry = SqlV4::new(Uuid::from_u128(1), EPOCH, SqlV4Body::Bootstrap).unwrap();
        let wire = serde_json::to_string(&Payload::SqlV4(SqlV4Record { sql_v4: entry })).unwrap();
        assert!(wire.starts_with(r#"{"sql_v4":{"#));
        assert!(serde_json::from_str::<Legacy>(&wire).is_err());
        assert!(matches!(serde_json::from_str::<Payload>(&wire), Ok(Payload::SqlV4(_))));
    }

    #[test]
    fn v4_teto_conta_escape_envelope_cifra_e_cabecalho() {
        let command = |bytes: usize| {
            let record = SqlV4::new(Uuid::from_u128(1), EPOCH, SqlV4Body::Command { command_json: "\"".repeat(bytes) }).unwrap();
            Payload::SqlV4(SqlV4Record { sql_v4: record })
        };
        let half = MAX_SQL_V4_ENTRY_BYTES / 2;
        assert!(crate::disk::check_sql_v4_entry_size(command(half - 1024), EPOCH).is_ok());
        assert!(matches!(crate::disk::check_sql_v4_entry_size(command(half), EPOCH), Err(CasError::RaftV4TooLarge)));
    }

    #[test]
    fn v4_recusa_alteracao_de_epoca_ou_digest() {
        let original = SqlV4::new(Uuid::from_u128(1), EPOCH, SqlV4Body::Bootstrap).unwrap();
        assert!(original.validate(EPOCH).is_ok());
        assert!(original.validate(LeaderEpoch { term: 6, ..EPOCH }).is_err());
        let mut changed = original;
        changed.id = Uuid::from_u128(2);
        assert!(changed.validate(EPOCH).is_err());
    }

    #[test]
    #[ignore = "comparar a representação do log na fase de testes"]
    fn v4_mede_json_texto_contra_vetor_de_bytes() {
        let data = serde_json::json!({"linhas": [{"I32": 7, "String": "café".repeat(4096)}]}).to_string();
        let old = serde_json::to_vec(&Payload::SqlV3 { sql_v3: data.as_bytes().to_vec() }).unwrap();
        let entry = SqlV4::new(Uuid::from_u128(1), EPOCH, SqlV4Body::Command { command_json: data }).unwrap();
        let new = serde_json::to_vec(&Payload::SqlV4(SqlV4Record { sql_v4: entry })).unwrap();
        assert!(new.len() < old.len());
        eprintln!("V3: {} bytes; V4: {} bytes", old.len(), new.len());
    }
}
