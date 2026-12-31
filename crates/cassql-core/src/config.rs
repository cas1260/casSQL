use crate::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub listen_addr: String,
    /// Atende `localhost` nos drivers do Windows: abre a porta nos IPs desta máquina e recusa os outros computadores.
    #[serde(default)]
    pub listen_local_ips: bool,
    pub port: u16,
    pub max_connections: usize,
    pub buffer_pool_pages: usize,
    pub page_size: usize,
    #[serde(default)]
    pub cluster: ClusterConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entra: Option<EntraConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clr: Option<ClrConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_transport: Option<BrokerTransportConfig>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./data"),
            log_dir: PathBuf::from("./logs"),
            listen_addr: "127.0.0.1".to_string(),
            listen_local_ips: false,
            port: 1433,
            max_connections: 100,
            buffer_pool_pages: 1024,
            page_size: 8192,
            cluster: ClusterConfig::default(),
            entra: None,
            clr: None,
            broker_transport: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerTransportConfig {
    pub identity: String,
    pub ca_file: PathBuf,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub peers: BTreeMap<uuid::Uuid, BrokerTransportPeer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerTransportPeer {
    pub address: SocketAddr,
    pub server_name: String,
    pub cert_file: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClrConfig {
    pub dotnet: Option<PathBuf>,
    pub heap_mib: u32,
    pub memory_mib: u32,
    pub timeout_seconds: u64,
}

impl Default for ClrConfig {
    fn default() -> Self {
        Self { dotnet: None, heap_mib: 256, memory_mib: 768, timeout_seconds: 300 }
    }
}

impl ClrConfig {
    pub fn validate(&self) -> CasResult<()> {
        if self.dotnet.as_ref().is_some_and(|path| !path.is_absolute())
            || !(32..=4096).contains(&self.heap_mib)
            || !(128..=8192).contains(&self.memory_mib)
            || self.memory_mib.saturating_sub(self.heap_mib) < 96
            || !(1..=3600).contains(&self.timeout_seconds)
        {
            return Err(CasError::Invalid("CLR exige dotnet absoluto, heap de 32–4096 MiB, memória de 128–8192 MiB (96 MiB acima do heap) e prazo de 1–3600 s.".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntraConfig {
    pub helper: PathBuf,
    pub tenant_id: uuid::Uuid,
    pub audience: uuid::Uuid,
    pub resource: String,
}

impl EntraConfig {
    pub fn validate(&self) -> CasResult<()> {
        if !self.helper.is_absolute() || self.tenant_id.is_nil() || self.audience.is_nil()
            || !valid_entra_resource(&self.resource)
        {
            return Err(CasError::Invalid("Microsoft Entra exige auxiliar absoluto, tenant e audiência UUID e URI de recurso válida.".into()));
        }
        Ok(())
    }

    pub fn authority(&self) -> String {
        format!("https://login.microsoftonline.com/{}", self.tenant_id)
    }
}

pub fn valid_entra_resource(resource: &str) -> bool {
    let Some(uri) = resource.strip_prefix("api://").or_else(|| resource.strip_prefix("https://")) else {
        return false;
    };
    let host = uri.split('/').next().unwrap_or_default();
    !host.is_empty() && !host.starts_with('.') && !host.ends_with('.') && resource.len() <= 512
        && !resource.ends_with('/') && !resource.ends_with("/.default")
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && uri.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/'))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntraIdentity {
    pub tenant_id: uuid::Uuid,
    pub object_id: uuid::Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ClusterMode {
    #[default]
    Standalone,
    Raft,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterPeer {
    pub id: u64,
    pub raft_addr: String,
    pub tds_addr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ClusterConfig {
    pub mode: ClusterMode,
    pub node_id: u64,
    pub raft_listen: String,
    pub peers: Vec<ClusterPeer>,
    pub secret_file: Option<PathBuf>,
    pub gateway_rw_listen: Option<String>,
    pub gateway_ro_listen: Option<String>,
    pub replacement_transport: Option<RaftPeerTlsConfig>,
    pub replacement_learner: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub replacement_voters: BTreeMap<u64, SocketAddr>,
    pub routing: Option<TdsRoutingConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharding: Option<ShardingConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShardingConfig {
    pub group_id: u64,
    #[serde(default)]
    pub groups: Vec<ShardGroup>,
    #[serde(default)]
    pub transport: Option<ShardTransportConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShardGroup {
    pub group_id: u64,
    pub peers: Vec<ClusterPeer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShardTransportConfig {
    pub coordinator_group: u64,
    pub ca_file: PathBuf,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub peers: Vec<ShardTransportPeer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShardTransportPeer {
    pub group_id: u64,
    pub node_id: u64,
    pub address: SocketAddr,
    pub server_name: String,
    pub cert_file: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdsRoutingConfig {
    pub rw_listen: Option<String>,
    pub ro_listen: Option<String>,
    pub ca_file: PathBuf,
    pub server_names: BTreeMap<u64, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RaftPeerTlsConfig {
    pub ca_file: PathBuf,
    pub cert_file: PathBuf,
    pub key_file: PathBuf,
    pub peers: BTreeMap<u64, RaftPeerTlsIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RaftPeerTlsIdentity {
    pub server_name: String,
    pub cert_file: PathBuf,
}

impl ClusterConfig {
    pub fn validate(&self) -> CasResult<()> {
        if self.mode == ClusterMode::Standalone {
            return if self.sharding.is_none() {
                Ok(())
            } else {
                Err(CasError::Invalid("Sharding exige modo Raft".into()))
            };
        }
        if self.node_id == 0 || self.raft_listen.trim().is_empty() {
            return Err(CasError::Invalid("cluster Raft exige node_id positivo e raft_listen preenchido".into()));
        }
        let mut ids = HashSet::new();
        for peer in &self.peers {
            if peer.id == 0 || !ids.insert(peer.id) {
                return Err(CasError::Invalid("IDs dos nós Raft devem ser positivos e únicos".into()));
            }
            if peer.raft_addr.trim().is_empty() || peer.tds_addr.trim().is_empty() {
                return Err(CasError::Invalid(format!("nó Raft {} exige raft_addr e tds_addr preenchidos", peer.id)));
            }
        }
        if ids.is_empty() || ids.contains(&self.node_id) == self.replacement_learner {
            return Err(CasError::Invalid("cluster.peers deve incluir o próprio votante e excluir o aprendiz de reposição".into()));
        }
        if self.replacement_learner && self.replacement_transport.is_none() {
            return Err(CasError::Invalid("aprendiz de reposição exige transporte TLS Raft por identidade".into()));
        }
        if !self.replacement_voters.is_empty() && (self.replacement_transport.is_none()
            || self.replacement_voters.len() > 16
            || self.replacement_voters.iter().any(|(&id, addr)| id == 0 || addr.ip().is_unspecified() || addr.port() == 0
                || !self.replacement_transport.as_ref().is_some_and(|tls| tls.peers.contains_key(&id)))
            || self.replacement_voters.values().collect::<HashSet<_>>().len() != self.replacement_voters.len()) {
            return Err(CasError::Invalid("Lista de votantes para admissão Raft inválida".into()));
        }
        if let Some(tls) = &self.replacement_transport {
            if [&tls.ca_file, &tls.cert_file, &tls.key_file].iter().any(|path| path.as_os_str().is_empty())
                || !tls.peers.contains_key(&self.node_id)
                || tls.peers.iter().any(|(&id, peer)| id == 0 || peer.server_name.trim().is_empty() || peer.cert_file.as_os_str().is_empty())
            {
                return Err(CasError::Invalid("transporte TLS Raft exige CA, identidade local e folha por peer".into()));
            }
        }
        if [&self.gateway_rw_listen, &self.gateway_ro_listen]
            .into_iter().flatten().any(|addr| addr.trim().is_empty())
        {
            return Err(CasError::Invalid("endereços configurados do gateway não podem ser vazios".into()));
        }
        if let Some(routing) = &self.routing {
            let listeners = [&routing.rw_listen, &routing.ro_listen];
            if listeners.iter().all(|addr| addr.is_none()) || routing.ca_file.as_os_str().is_empty()
                || self.peers.iter().any(|peer| !routing.server_names.contains_key(&peer.id))
                || routing.server_names.iter().any(|(&id, name)| id == 0 || !routing_dns_name(name))
            {
                return Err(CasError::Invalid("Routing exige listener, CA e nomes DNS dos destinos autorizados".into()));
            }
        }
        if let Some(sharding) = &self.sharding {
            sharding.validate(&self.peers)?;
        }
        Ok(())
    }
}

impl ShardingConfig {
    fn validate(&self, local_peers: &[ClusterPeer]) -> CasResult<()> {
        let mut group_ids = HashSet::new();
        let mut endpoints = HashSet::new();
        let mut identities = HashSet::new();
        let groups = std::iter::once((self.group_id, local_peers))
            .chain(self.groups.iter().map(|group| (group.group_id, group.peers.as_slice())));
        for (id, peers) in groups {
            if id == 0 || !group_ids.insert(id) || peers.is_empty() {
                return Err(CasError::Invalid("IDs de grupos de shards devem ser positivos, únicos e ter peers".into()));
            }
            let mut peer_ids = HashSet::new();
            for peer in peers {
                if peer.id == 0 || !peer_ids.insert(peer.id) {
                    return Err(CasError::Invalid("IDs de peers devem ser positivos e únicos no grupo do shard".into()));
                }
                identities.insert((id, peer.id));
                let raft = shard_endpoint(&peer.raft_addr)?;
                let tds = shard_endpoint(&peer.tds_addr)?;
                let ro_port = tds.port().checked_add(1).ok_or_else(|| {
                    CasError::Invalid("A porta TDS do shard deve permitir uma porta somente leitura".into())
                })?;
                let mut ro = tds;
                ro.set_port(ro_port);
                if [raft, tds, ro].into_iter().any(|endpoint| !endpoints.insert(endpoint)) {
                    return Err(CasError::Invalid("Endereços Raft, TDS e somente leitura de shards devem ser distintos".into()));
                }
            }
        }
        if let Some(transport) = &self.transport {
            if !group_ids.contains(&transport.coordinator_group)
                || [&transport.ca_file, &transport.cert_file, &transport.key_file].iter().any(|path| path.as_os_str().is_empty())
            {
                return Err(CasError::Invalid("Transporte de shards exige coordenador conhecido e identidade TLS local".into()));
            }
            for peer in &transport.peers {
                let address = shard_endpoint(&peer.address.to_string())?;
                if !identities.remove(&(peer.group_id, peer.node_id)) || !endpoints.insert(address)
                    || peer.cert_file.as_os_str().is_empty() || peer.server_name.trim().is_empty()
                {
                    return Err(CasError::Invalid("Transporte de shards exige identidade e endpoint distintos para cada peer".into()));
                }
            }
            if !identities.is_empty() {
                return Err(CasError::Invalid("Transporte de shards não cobre todos os peers anunciados".into()));
            }
        }
        Ok(())
    }
}

fn shard_endpoint(value: &str) -> CasResult<SocketAddr> {
    let addr: SocketAddr = value.parse().map_err(|_| CasError::Invalid("Endpoint de shard exige IP:porta".into()))?;
    let ip = addr.ip().to_canonical();
    if addr.port() == 0 || ip.is_unspecified() || ip.is_multicast() || ip == std::net::Ipv4Addr::BROADCAST {
        return Err(CasError::Invalid("Endpoint de shard exige IP unicast concreto e porta positiva".into()));
    }
    if ip == addr.ip() {
        Ok(addr)
    } else {
        Ok(SocketAddr::new(ip, addr.port()))
    }
}

fn routing_dns_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(|label| !label.is_empty() && label.len() <= 63
        && !label.starts_with('-') && !label.ends_with('-')
        && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
}

impl ServerConfig {
    pub fn load(path: &std::path::Path) -> CasResult<Self> {
        let s = std::fs::read_to_string(path)?;
        serde_json::from_str(&s).map_err(|e| {
            CasError::Invalid(format!(
                "invalid server configuration JSON in '{}': {}",
                path.display(),
                e
            ))
        })
    }

    pub fn load_or_default(path: &std::path::Path) -> Self {
        if let Ok(s) = std::fs::read_to_string(path) {
            serde_json::from_str(&s).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(p) = path.parent() {
            if !p.as_os_str().is_empty() {
                std::fs::create_dir_all(p)?;
            }
        }
        let s = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_config_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("cassql_core_cfg_{}_{}", tag, Uuid::new_v4()))
            .join("server_config.json")
    }

    #[test]
    fn test_server_config_defaults() {
        let cfg = ServerConfig::default();
        assert_eq!(cfg.data_dir, PathBuf::from("./data"));
        assert_eq!(cfg.log_dir, PathBuf::from("./logs"));
        assert_eq!(cfg.listen_addr, "127.0.0.1");
        assert!(!cfg.listen_local_ips);
        assert_eq!(cfg.port, 1433);
        assert_eq!(cfg.max_connections, 100);
        assert_eq!(cfg.buffer_pool_pages, 1024);
        assert_eq!(cfg.page_size, 8192);
    }

    #[test]
    fn test_server_config_save_and_load_roundtrip() {
        let path = temp_config_path("roundtrip");
        let cfg = ServerConfig {
            data_dir: PathBuf::from("/var/lib/cassql"),
            log_dir: PathBuf::from("/var/log/cassql"),
            listen_addr: "127.0.0.1".to_string(),
            listen_local_ips: true,
            port: 14330,
            max_connections: 250,
            buffer_pool_pages: 2048,
            page_size: 8192,
            cluster: ClusterConfig::default(),
            entra: None,
            clr: None,
            broker_transport: None,
        };

        cfg.save(&path).unwrap();
        let loaded = ServerConfig::load(&path).unwrap();
        assert_eq!(loaded, cfg);

        let loaded_or_def = ServerConfig::load_or_default(&path);
        assert_eq!(loaded_or_def, cfg);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_server_config_legacy_json_defaults_to_standalone() {
        let expected = ServerConfig::default();
        let mut json = serde_json::to_value(&expected).unwrap();
        json.as_object_mut().unwrap().remove("cluster");
        json.as_object_mut().unwrap().remove("listen_local_ips");
        let loaded: ServerConfig = serde_json::from_value(json).unwrap();
        assert_eq!(loaded, expected);
        assert_eq!(loaded.cluster.mode, ClusterMode::Standalone);
        loaded.cluster.validate().unwrap();
    }

    #[test]
    fn sharding_valida_grupos_sem_mudar_o_raft_legado() {
        let mut cluster: ClusterConfig = serde_json::from_value(serde_json::json!({
            "mode": "raft", "node_id": 1, "raft_listen": "127.0.0.1:17600",
            "peers": [{"id": 1, "raft_addr": "127.0.0.1:17600", "tds_addr": "127.0.0.1:17601"}]
        })).unwrap();
        assert!(cluster.sharding.is_none());
        cluster.validate().unwrap();

        cluster.sharding = Some(ShardingConfig {
            group_id: 1,
            groups: vec![ShardGroup { group_id: 2, peers: vec![ClusterPeer {
                id: 1, raft_addr: "127.0.0.1:17603".into(), tds_addr: "127.0.0.1:17604".into(),
            }] }],
            transport: None,
        });
        cluster.validate().unwrap();
        let mut invalid = cluster.clone();
        invalid.sharding.as_mut().unwrap().groups[0].group_id = 1;
        assert!(invalid.validate().is_err());
        let mut invalid = cluster.clone();
        invalid.sharding.as_mut().unwrap().groups[0].peers[0].raft_addr = "[::ffff:127.0.0.1]:17602".into();
        assert!(invalid.validate().is_err());
        cluster.mode = ClusterMode::Standalone;
        assert!(cluster.validate().is_err());
    }

    #[test]
    fn test_server_config_load_invalid_json_and_missing_file() {
        let path = temp_config_path("invalid");
        let missing = ServerConfig::load(&path).unwrap_err();
        assert!(matches!(missing, CasError::Io(_)));
        assert_eq!(ServerConfig::load_or_default(&path), ServerConfig::default());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not valid json").unwrap();

        let err = ServerConfig::load(&path).unwrap_err();
        assert!(matches!(err, CasError::Invalid(ref msg) if msg.contains("invalid server configuration JSON")));
        assert_eq!(ServerConfig::load_or_default(&path), ServerConfig::default());

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
