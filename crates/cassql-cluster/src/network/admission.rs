use super::*;

/// Efetiva apenas em conexões TLS autenticadas, sem aceitar a filiação declarada pelo líder.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProofRequest {
    original: BTreeMap<u64, BasicNode>,
    voters: BTreeMap<u64, BasicNode>,
    target: u64,
    leader: u64,
    snapshot: Option<ImageProof>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageProof {
    term: u64,
    boundary: LogId,
    membership: LogId,
    admission: crate::RecordedReplacement,
    policy_digest: [u8; 32],
    replacements_digest: [u8; 32],
    learner_leaf: [u8; 32],
}

impl Network {
    pub(super) fn uses_admission_proof(&self) -> bool {
        self.learner && self.tls.as_ref().is_some_and(|tls| !tls.voters.is_empty())
    }

    pub(crate) fn validate_admission_config(&self) -> io::Result<()> {
        if self.uses_admission_proof() {
            let tls = self.tls.as_ref().ok_or_else(auth_error)?;
            if tls.voters.len() != self.original.len() || tls.voters.contains_key(&self.id)
                || tls.voters.keys().any(|id| !tls.has_identity(*id)) {
                return Err(invalid("admissão exige a lista estável dos votantes atuais"));
            }
        }
        Ok(())
    }

    pub(super) async fn confirm_learner_leader(&self, source: u64, image: Option<(&Vote, &SnapshotManifest)>) -> io::Result<()> {
        let tls = self.tls.as_ref().ok_or_else(auth_error)?;
        let voters: BTreeMap<_, _> = tls.voters.iter().map(|(&id, addr)| (id, BasicNode::new(*addr))).collect();
        if !voters.contains_key(&source) || voters.contains_key(&self.id) || voters.len() > 16 {
            return Err(auth_error());
        }
        let snapshot = if let Some((vote, manifest)) = image {
            let member = &manifest.meta.last_membership;
            let configs = member.get_joint_config();
            if configs.len() != 1 || configs[0].iter().ne(voters.keys())
                || voters.iter().any(|(id, peer)| member.membership().get_node(id) != Some(peer)) {
                return Err(auth_error());
            }
            let admission = manifest.replacements.iter().find(|record| record.replacement.new_id == self.id).ok_or_else(auth_error)?;
            if member.membership().get_node(&self.id) != Some(&BasicNode::new(admission.replacement.raft_addr)) {
                return Err(auth_error());
            }
            Some(ImageProof { term: vote.leader_id().term, boundary: manifest.validate()?,
                membership: *member.log_id().as_ref().ok_or_else(auth_error)?, admission: admission.clone(),
                policy_digest: Sha256::digest(encode(&manifest.rotations)?).into(),
                replacements_digest: Sha256::digest(encode(&manifest.replacements)?).into(),
                learner_leaf: tls.local_leaf.ok_or_else(auth_error)? })
        } else { None };
        let expected = snapshot.as_ref().map(|proof| (proof.term, proof.membership));
        let request = encode(&ProofRequest { original: (*self.original).clone(), voters: voters.clone(), target: self.id, leader: source, snapshot })?;
        let majority = voters.len() / 2 + 1;
        let mut votes = BTreeMap::<(u64, u64), (LogId, usize)>::new();
        let mut witnesses = JoinSet::new();
        for (id, peer) in voters {
            let network = self.clone();
            let request = request.clone();
            witnesses.spawn(async move {
                let mut session = Session::connect(&peer.addr, &network, id, Rpc::LearnerProof).await?;
                session.write(&network.cipher, REQUEST, &request).await?;
                decode::<(u64, LogId)>(&session.read(&network.cipher, RESPONSE).await?)
            });
        }
        timeout(HANDSHAKE_LIMIT, async {
            while let Some(result) = witnesses.join_next().await {
                let Ok(Ok(observed)) = result else { continue; };
                if expected.is_some_and(|expected| expected != observed) { continue; }
                let (membership, count) = votes.entry((observed.0, observed.1.index)).or_insert((observed.1, 0));
                if *membership != observed.1 { return Err(auth_error()); }
                *count += 1;
                if *count >= majority { return Ok(()); }
            }
            Err(auth_error())
        }).await?
    }

    pub(super) async fn witness(&self, raft: &ClusterRaft, session: &Session, directory: &Path, request: ProofRequest) -> io::Result<Vec<u8>> {
        if self.tls.is_none() || request.target != session.from || request.original != *self.original
            || self.original.contains_key(&session.from)
            || request.voters.len() > 16 || request.voters.contains_key(&session.from) || !request.voters.contains_key(&request.leader) {
            return Err(auth_error());
        }
        let metrics = raft.metrics();
        let view = || {
            let status = metrics.borrow_watched();
            let member = &status.committed_membership_config;
            let configs = member.get_joint_config();
            let vote = status.vote;
            if status.running_state.is_err() || !vote.is_committed() || status.current_leader != Some(request.leader)
                || *vote.leader_id().node_id() != request.leader || configs.len() != 1 || !configs[0].contains(&self.id)
                || configs[0].iter().ne(request.voters.keys())
                || request.voters.iter().any(|(id, peer)| member.membership().get_node(id) != Some(peer)) {
                return None;
            }
            if request.snapshot.as_ref().is_some_and(|image| {
                vote.leader_id().term != image.term || *member.log_id() != Some(image.membership)
                    || !crate::disk::covers(status.last_applied, image.boundary)
                    || member.membership().get_node(&session.from) != Some(&BasicNode::new(image.admission.replacement.raft_addr))
            }) { return None; }
            Some((vote.leader_id().term, (*member.log_id())?))
        };
        let before = view().ok_or_else(auth_error)?;
        let read = if request.leader == self.id {
            crate::read_index(raft).await.map_err(|_| auth_error())?
        } else {
            let leader = request.voters.get(&request.leader).ok_or_else(auth_error)?;
            timeout(HANDSHAKE_LIMIT, self.read_index(request.leader, &leader.addr)).await??
        };
        let confirmed = read.committed_leader_id();
        if confirmed.node_id != request.leader || confirmed.term != before.0
            || request.snapshot.as_ref().is_some_and(|image| read.index < image.boundary.index) {
            return Err(auth_error());
        }
        let path = directory.to_owned();
        let cipher = self.cipher.clone();
        let (_, records, rotations) = tokio::task::spawn_blocking(move || crate::state::StateMachine::peer_configuration(&path, &cipher)).await.map_err(io::Error::other)??;
        let hash: [u8; 32] = Sha256::digest(encode(&rotations)?).into();
        let history: [u8; 32] = Sha256::digest(encode(&records)?).into();
        if request.snapshot.as_ref().map_or_else(
            || records.iter().any(|record| record.replacement.retired_id == session.from),
            |image| !records.contains(&image.admission) || image.admission.replacement.new_id != session.from
                || session.remote_leaf != Some(image.learner_leaf) || image.learner_leaf != image.admission.leaf_sha256
                || image.policy_digest != hash || image.replacements_digest != history,
        ) { return Err(auth_error()); }
        if view() != Some(before) { return Err(auth_error()); }
        encode(&before)
    }
}
