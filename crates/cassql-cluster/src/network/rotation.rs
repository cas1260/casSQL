use cassql_core::{CasError, CasResult};
use openraft::type_config::alias::StoredMembershipOf;

use super::*;
use crate::{ClusterNode, Payload, ReplacementOperator, state::StateMachine};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeafRotation {
    pub request: Uuid,
    pub node_id: u64,
    pub old_leaf: [u8; 32],
    pub new_leaf: [u8; 32],
    pub finalize: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordedRotation {
    pub(crate) rotation: LeafRotation,
    pub(crate) operator: ReplacementOperator,
}

/// Uma transição por ID: a última autorizada conserva a segunda folha até a finalização.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct AppliedRotation {
    index: u64,
    pub(crate) intent: LeafRotation,
}

pub(crate) type Rotations = BTreeMap<u64, AppliedRotation>;

pub(crate) fn validate_manifest(rotations: &Rotations, replacements: &[crate::RecordedReplacement], boundary: u64) -> bool {
    rotations.iter().all(|(&id, entry)| id == entry.intent.node_id && entry.index <= boundary
        && !entry.intent.request.is_nil() && entry.intent.old_leaf != entry.intent.new_leaf
        && replacements.iter().any(|record| record.replacement.new_id == id))
}
pub(crate) fn apply(rotations: &mut Rotations, replacements: &[crate::RecordedReplacement],
    membership: &StoredMembershipOf<Types>, intent: LeafRotation, index: u64,
) {
    let configs = membership.get_joint_config();
    if intent.request.is_nil() || intent.old_leaf == intent.new_leaf || configs.len() != 1
        || !configs[0].contains(&intent.node_id)
        || rotations.iter().any(|(&id, entry)| id != intent.node_id && (entry.intent.request == intent.request
            || entry.intent.new_leaf == intent.new_leaf || (!entry.intent.finalize && entry.intent.old_leaf == intent.new_leaf))) {
        return;
    }
    let Some(original) = replacements.iter().find(|record| record.replacement.new_id == intent.node_id) else { return; };
    if replacements.iter().any(|record| record.replacement.new_id != intent.node_id && record.leaf_sha256 == intent.new_leaf) { return; }
    let previous = rotations.get(&intent.node_id).map(|entry| &entry.intent);
    if intent.finalize {
        let mut prepared = intent.clone();
        prepared.finalize = false;
        if previous != Some(&prepared) { return; }
    } else {
        let applicable = previous.map_or(intent.old_leaf == original.leaf_sha256, |entry|
            entry.finalize && entry.request != intent.request && intent.old_leaf == entry.new_leaf);
        if !applicable { return; }
    }
    rotations.insert(intent.node_id, AppliedRotation { index, intent });
}

#[derive(Default)]
pub(crate) struct IdentityPolicy {
    inner: std::sync::RwLock<Rotations>,
}

impl IdentityPolicy {
    pub(super) fn applied(&self, intent: &LeafRotation) -> io::Result<bool> {
        let current = self.inner.read().map_err(|_| auth_error())?;
        Ok(current.get(&intent.node_id).is_some_and(|entry| entry.intent == *intent))
    }

    pub(crate) fn publish(&self, rotations: &Rotations) -> io::Result<()> {
        let mut current = self.inner.write().map_err(|_| auth_error())?;
        if *current != *rotations { current.clone_from(rotations); }
        Ok(())
    }

    pub(crate) fn verify_snapshot(&self, rotations: &Rotations) -> io::Result<()> {
        let current = self.inner.read().map_err(|_| auth_error())?;
        if current.iter().all(|(id, previous)| rotations.get(id).is_some_and(|next|
            next.index > previous.index || next == previous)) { Ok(()) } else { Err(auth_error()) }
    }

    fn permits(&self, id: u64, configured: [u8; 32], leaf: [u8; 32]) -> bool {
        self.inner.read().is_ok_and(|policies| policies.get(&id).map_or(configured == leaf, |rotation|
            rotation.intent.new_leaf == leaf || (!rotation.intent.finalize && rotation.intent.old_leaf == leaf)))
    }
}

impl Network {
    pub(crate) fn identities(&self) -> Arc<IdentityPolicy> { self.rotation.clone() }

    pub(super) fn permits_leaf(&self, id: u64, leaf: [u8; 32]) -> bool {
        self.peer_leaf(id).is_some_and(|configured| self.rotation.permits(id, Sha256::digest(configured).into(), leaf))
    }

    pub(super) fn manifest_identity(&self, id: u64, manifest: &SnapshotManifest) -> bool {
        self.tls.as_ref().and_then(|tls| (id == self.id).then_some(tls.local_leaf).flatten())
            .or_else(|| self.peer_leaf(id).map(|leaf| Sha256::digest(leaf).into())).is_some_and(|leaf| {
            let Some(record) = manifest.replacements.iter().find(|record| record.replacement.new_id == id) else { return true; };
            manifest.rotations.get(&id).map_or(leaf == record.leaf_sha256, |policy|
                leaf == policy.intent.new_leaf || (!policy.intent.finalize && leaf == policy.intent.old_leaf))
        })
    }

    pub(crate) fn verify_peer_configuration(&self, membership: &StoredMembershipOf<Types>, old: &[crate::RecordedReplacement], rotations: &Rotations) -> io::Result<()> {
        self.rotation.publish(rotations)?;
        let Some(tls) = &self.tls else { return if rotations.is_empty() { Ok(()) } else { Err(auth_error()) }; };
        let members = membership.membership();
        let missing_member = if membership.log_id().is_none() {
            if self.uses_admission_proof() { tls.voters.keys().any(|id| !tls.has_identity(*id)) }
            else { self.original.keys().any(|id| !tls.has_identity(*id)) }
        } else {
            members.nodes().any(|(&id, _)| !tls.has_identity(id))
        };
        if !tls.has_identity(self.id) || missing_member { return Err(auth_error()); }
        // Fora da filiação final, não é preciso manter as folhas históricas. As listas de
        // voto do core e os IDs consumidos no histórico continuam impedindo o seu retorno.
        for record in old.iter().filter(|record| members.get_node(&record.replacement.new_id).is_some()) {
            let id = record.replacement.new_id;
            let configured: [u8; 32] = self.peer_leaf(id).map(|leaf| Sha256::digest(leaf).into()).ok_or_else(auth_error)?;
            let valid = rotations.get(&id).map_or(configured == record.leaf_sha256, |rotation|
                configured == rotation.intent.new_leaf || configured == rotation.intent.old_leaf);
            if !valid { return Err(auth_error()); }
        }
        match tls.local_leaf {
            Some(local) if !self.permits_leaf(self.id, local) => return Err(auth_error()),
            None if rotations.contains_key(&self.id) => return Err(auth_error()),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn snapshot_compatible(&self, manifest: &SnapshotManifest) -> io::Result<()> {
        self.rotation.verify_snapshot(&manifest.rotations)?;
        if let Some(local) = self.tls.as_ref().and_then(|tls| tls.local_leaf) {
            if manifest.rotations.get(&self.id).is_some_and(|rotation| rotation.intent.new_leaf != local
                && (rotation.intent.finalize || rotation.intent.old_leaf != local)) {
                return Err(auth_error());
            }
        }
        Ok(())
    }

    async fn rotation_capability(&self, node: u64, addr: &str) -> io::Result<[u8; 32]> {
        timeout(HANDSHAKE_LIMIT, async {
            let mut session = Session::connect(addr, self, node, Rpc::LeafRotation).await?;
            session.write(&self.cipher, REQUEST, &[]).await?;
            let reported: [u8; 32] = decode(&session.read(&self.cipher, RESPONSE).await?)?;
            if session.remote_leaf != Some(reported) { return Err(auth_error()); }
            Ok(reported)
        }).await?
    }
}

impl ClusterNode {
    pub async fn rotate_leaf(&self, rotation: LeafRotation, operator: ReplacementOperator, limit: Duration) -> CasResult<()> {
        let rejected = || CasError::Invalid("Rotação não autorizada ou filiação/folha divergente".into());
        if !self.dynamic || !self.applier.authorize_replacement(&operator) { return Err(rejected()); }
        let _operation = self.replacement.try_lock().map_err(|_| rejected())?;
        timeout(limit, async {
            let epoch = self.leader_epoch().ok_or_else(crate::not_leader)?;
            self.authorize_read(Duration::from_secs(3)).await?;
            let (membership, records, mut local) = StateMachine::peer_configuration(&self.directory_path, &self.cipher).map_err(crate::storage_error)?;
            if local.get(&rotation.node_id).is_some_and(|entry| entry.intent == rotation) {
                self.wait_rotation(&membership, &rotation, epoch).await?;
                return Ok(());
            }
            apply(&mut local, &records, &membership, rotation.clone(), u64::MAX);
            if local.get(&rotation.node_id).is_none_or(|entry| entry.intent != rotation) { return Err(rejected()); }
            if self.network.tls.as_ref().is_none_or(|tls| tls.peers.iter().any(|(&id, (_, leaf))| {
                let fp: [u8; 32] = Sha256::digest(leaf.as_ref()).into();
                (fp == rotation.old_leaf || fp == rotation.new_leaf) && id != rotation.node_id
            })) {
                return Err(rejected());
            }
            let mut probes = JoinSet::new();
            for (&id, peer) in membership.membership().nodes() {
                if id == self.node_id { continue; }
                let network = self.network.clone();
                let address = peer.addr.clone();
                probes.spawn(async move { (id, network.rotation_capability(id, &address).await) });
            }
            let mut target_confirmed = self.network.tls.as_ref().and_then(|tls| tls.local_leaf) == Some(rotation.new_leaf)
                && rotation.node_id == self.node_id;
            while let Some(result) = probes.join_next().await {
                let (id, leaf) = result.map_err(crate::storage_error)?;
                let leaf = leaf.map_err(|_| CasError::Sql { number: 40510,
                    message: format!("Nó {id} sem confirmação de suporte à rotação de folha Raft.") })?;
                if id == rotation.node_id && leaf == rotation.new_leaf { target_confirmed = true; }
            }
            if rotation.finalize && !target_confirmed { return Err(rejected()); }
            {
                let metrics = self.raft.metrics();
                let status = metrics.borrow_watched();
                if *status.committed_membership_config != membership || status.membership_config != status.committed_membership_config {
                    return Err(rejected());
                }
            }
            self.write_in_epoch(Payload::RotateLeaf(RecordedRotation { rotation: rotation.clone(), operator }), epoch).await?;
            let (_, _, applied) = StateMachine::peer_configuration(&self.directory_path, &self.cipher).map_err(crate::storage_error)?;
            if !applied.get(&rotation.node_id).is_some_and(|entry| entry.intent == rotation) { return Err(rejected()); }
            self.wait_rotation(&membership, &rotation, epoch).await
        }).await.map_err(|_| crate::storage_error("Rotação Raft indeterminada; verifique o mesmo pedido"))?
    }

    async fn wait_rotation(&self, membership: &StoredMembershipOf<Types>, intent: &LeafRotation, epoch: crate::LeaderEpoch) -> CasResult<()> {
        let mut remaining = JoinSet::new();
        for (&id, peer) in membership.membership().nodes() {
            if id == self.node_id { continue; }
            let network = self.network.clone();
            let addr = peer.addr.clone();
            let intent = intent.clone();
            remaining.spawn(async move {
                loop {
                    let confirmed = timeout(HANDSHAKE_LIMIT, async {
                        let mut session = Session::connect(&addr, &network, id, Rpc::LeafRotation).await?;
                        session.write(&network.cipher, REQUEST, &encode(&intent)?).await?;
                        decode::<bool>(&session.read(&network.cipher, RESPONSE).await?)
                    }).await;
                    if matches!(confirmed, Ok(Ok(true))) { return; }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        }
        while let Some(result) = remaining.join_next().await { result.map_err(crate::storage_error)?; }
        if self.leader_epoch() != Some(epoch) || *self.raft.metrics().borrow_watched().committed_membership_config != *membership {
            return Err(crate::not_leader());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeReplacement;

    #[test]
    fn rotacao_exige_folha_anterior_e_nao_revive_politica_apos_replay() {
        let membership = StoredMembershipOf::<Types>::new(None, openraft::Membership::new(
            vec![BTreeSet::from([1, 2, 4])], BTreeMap::from([(1, BasicNode::default()),
                (2, BasicNode::default()), (4, BasicNode::default())]),
        ).unwrap());
        let old = crate::RecordedReplacement {
            replacement: NodeReplacement { request: Uuid::new_v4(), retired_id: 3, new_id: 4,
                raft_addr: "127.0.0.1:17863".parse().unwrap(), tds_addr: "127.0.0.1:17864".parse().unwrap() },
            operator: ReplacementOperator { login: "sa".into(), principal_id: 1 }, leaf_sha256: [1; 32],
        };
        let mut rotations = Rotations::new();
        let mut intent = LeafRotation { request: Uuid::new_v4(), node_id: 4, old_leaf: [3; 32], new_leaf: [2; 32], finalize: false };
        apply(&mut rotations, std::slice::from_ref(&old), &membership, intent.clone(), 10);
        assert!(rotations.is_empty());
        intent.old_leaf = [1; 32];
        apply(&mut rotations, std::slice::from_ref(&old), &membership, intent.clone(), 11);
        let prepared = rotations.clone();
        let policy = IdentityPolicy::default();
        policy.publish(&rotations).unwrap();
        assert!(policy.permits(4, [1; 32], [1; 32]));
        assert!(policy.permits(4, [1; 32], [2; 32]));
        assert!(!policy.permits(4, [1; 32], [3; 32]));
        let mut finish = intent.clone();
        finish.finalize = true;
        apply(&mut rotations, std::slice::from_ref(&old), &membership, finish, 12);
        apply(&mut rotations, std::slice::from_ref(&old), &membership, intent, 13);
        policy.publish(&rotations).unwrap();
        assert!(!policy.permits(4, [1; 32], [1; 32]));
        assert!(policy.permits(4, [1; 32], [2; 32]));
        assert!(policy.verify_snapshot(&prepared).is_err());
        assert!(!validate_manifest(&rotations, std::slice::from_ref(&old), 11));
        assert!(validate_manifest(&rotations, &[old], 12));
    }

    #[test]
    fn rotacao_recusa_emprestar_folha_historica_a_outro_id() {
        let members = BTreeMap::from([(1, BasicNode::default()), (4, BasicNode::default()), (5, BasicNode::default())]);
        let membership = StoredMembershipOf::<Types>::new(None, openraft::Membership::new(
            vec![members.keys().copied().collect()], members,
        ).unwrap());
        let operator = ReplacementOperator { login: "sa".into(), principal_id: 1 };
        let replacements = [(3, 4, [1; 32]), (2, 5, [2; 32])].map(|(retired_id, new_id, leaf_sha256)| crate::RecordedReplacement {
            replacement: NodeReplacement { request: Uuid::new_v4(), retired_id, new_id,
                raft_addr: "127.0.0.1:17863".parse().unwrap(), tds_addr: "127.0.0.1:17864".parse().unwrap() },
            operator: operator.clone(), leaf_sha256,
        });
        let mut rotations = Rotations::new();
        let mut intent = LeafRotation {
            request: Uuid::new_v4(), node_id: 4, old_leaf: [1; 32], new_leaf: [2; 32], finalize: false,
        };
        apply(&mut rotations, &replacements, &membership, intent.clone(), 10);
        assert!(rotations.is_empty());
        intent.new_leaf = [3; 32];
        apply(&mut rotations, &replacements, &membership, intent, 11);
        let other = LeafRotation {
            request: Uuid::new_v4(), node_id: 5, old_leaf: [2; 32], new_leaf: [3; 32], finalize: false,
        };
        apply(&mut rotations, &replacements, &membership, other, 12);
        assert_eq!(rotations.keys().copied().collect::<Vec<_>>(), [4]);
    }
}
