use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cassql_cluster::{Applier, ClusterNode, ClusterOptions, PeerAddr};
use cassql_core::CasError;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Applied(Mutex<Vec<(u64, Vec<u8>)>>);

impl Applier for Applied {
    fn apply(&self, index: u64, payload: &[u8]) {
        self.0.lock().unwrap().push((index, payload.to_vec()));
    }
}

impl Applied {
    fn entries(&self) -> Vec<(u64, Vec<u8>)> {
        self.0.lock().unwrap().clone()
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("cassql-raft-{}", Uuid::new_v4())))
    }

    fn options(&self, base_port: u16, count: u16, id: u64) -> ClusterOptions {
        let peers: Vec<_> = (1..=count)
            .map(|node| PeerAddr {
                id: u64::from(node),
                raft_addr: format!("127.0.0.1:{}", base_port + node),
            })
            .collect();
        ClusterOptions {
            node_id: id,
            listen: peers[(id - 1) as usize].raft_addr.clone(),
            peers,
            dir: self.0.join(id.to_string()),
            secret: Uuid::from_u128(1).as_bytes().to_vec(),
            heartbeat_ms: 150,
            election_min_ms: 600,
            election_max_ms: 1200,
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        match fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound && !std::thread::panicking() => {
                panic!("falha ao limpar o diretório de teste: {error}");
            }
            _ => {}
        }
    }
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    timeout(LIMIT, async {
        while !condition() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("condição Raft não atingida em 10 s");
}

async fn leader(nodes: &[Option<ClusterNode>]) -> usize {
    let mut index = 0;
    wait_for(|| {
        let Some(found) = nodes.iter().position(|node| node.as_ref().is_some_and(ClusterNode::is_leader)) else {
            return false;
        };
        let id = nodes[found].as_ref().unwrap().node_id();
        index = found;
        nodes.iter().flatten().all(|node| node.current_leader() == Some(id))
    })
    .await;
    index
}

async fn propose(node: &ClusterNode, payload: Vec<u8>) -> u64 {
    timeout(LIMIT, async {
        loop {
            match node.propose(payload.clone()).await {
                Ok(index) => return index,
                // 976 confirma rejeição antes do append, inclusive sem lease após a eleição.
                Err(CasError::Sql { number: 976, .. }) => sleep(Duration::from_millis(20)).await,
                Err(error) => panic!("proposta Raft falhou sem garantia de rejeição: {error}"),
            }
        }
    }).await.expect("proposta Raft não confirmada em 10 s")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eleicao_replicacao_failover_e_reinicio() {
    let dir = TestDir::new();
    let applied: [_; 3] = std::array::from_fn(|_| Arc::new(Applied::default()));
    let [a, b, c] = &applied;
    let (node1, node2, node3) = tokio::join!(
        ClusterNode::start(dir.options(17600, 3, 1), a.clone()),
        ClusterNode::start(dir.options(17600, 3, 2), b.clone()),
        ClusterNode::start(dir.options(17600, 3, 3), c.clone()),
    );
    let mut nodes = [Some(node1.unwrap()), Some(node2.unwrap()), Some(node3.unwrap())];
    let first = leader(&nodes).await;
    let primary = nodes[first].as_ref().unwrap();
    let follower = nodes[(first + 1) % 3].as_ref().unwrap();
    let mut watch = follower.leader_watch();
    let id = primary.node_id();
    assert_eq!(*timeout(LIMIT, watch.wait_for(|leader| *leader == Some(id))).await.unwrap().unwrap(), Some(id));
    assert!(matches!(
        timeout(LIMIT, follower.propose(vec![])).await.unwrap(),
        Err(CasError::Sql { number: 976, .. })
    ));

    let mut expected = Vec::new();
    for value in 0..50u64 {
        let payload = value.to_le_bytes().to_vec();
        let index = propose(primary, payload.clone()).await;
        expected.push((index, payload));
        assert_eq!(applied[first].entries(), expected);
    }
    wait_for(|| applied.iter().all(|node| node.entries().len() == expected.len())).await;
    assert!(applied.iter().all(|node| node.entries() == expected));
    assert!(expected.windows(2).all(|pair| pair[0].0 < pair[1].0));

    nodes[first].take().unwrap().shutdown().await.unwrap();
    let second = leader(&nodes).await;
    assert_ne!(first, second);
    let new_primary = nodes[second].as_ref().unwrap();
    let new_id = new_primary.node_id();
    assert_eq!(*timeout(LIMIT, watch.wait_for(|leader| *leader == Some(new_id))).await.unwrap().unwrap(), Some(new_id));
    for value in 50..60u64 {
        let payload = value.to_le_bytes().to_vec();
        expected.push((propose(new_primary, payload.clone()).await, payload));
    }
    let live = applied.iter().enumerate().filter(|(index, _)| *index != first);
    wait_for(|| live.clone().all(|(_, node)| node.entries().len() == expected.len())).await;
    assert!(live.clone().all(|(_, node)| node.entries() == expected));

    nodes[first] = Some(ClusterNode::start(dir.options(17600, 3, id), applied[first].clone()).await.unwrap());
    wait_for(|| applied[first].entries().len() == expected.len()).await;
    assert_eq!(applied[first].entries(), expected);
    for node in nodes.into_iter().flatten() {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_com_segredo_errado_nao_participa() {
    let dir = TestDir::new();
    let a = Arc::new(Applied::default());
    let b = Arc::new(Applied::default());
    let c = Arc::new(Applied::default());
    let mut wrong = dir.options(17610, 3, 3);
    wrong.secret.reverse();
    let (node1, node2, node3) = tokio::join!(
        ClusterNode::start(dir.options(17610, 3, 1), a.clone()),
        ClusterNode::start(dir.options(17610, 3, 2), b.clone()),
        ClusterNode::start(wrong, c.clone()),
    );
    let healthy = [Some(node1.unwrap()), Some(node2.unwrap())];
    let wrong = node3.unwrap();
    let primary = healthy[leader(&healthy).await].as_ref().unwrap();
    let payload = b"CREATE TABLE t (id INT)".to_vec();
    let index = propose(primary, payload.clone()).await;
    wait_for(|| !a.entries().is_empty() && !b.entries().is_empty()).await;
    assert_eq!(a.entries(), vec![(index, payload)]);
    assert_eq!(a.entries(), b.entries());
    assert!(c.entries().is_empty());
    assert_eq!(wrong.current_leader(), None);
    assert_eq!(fs::metadata(dir.0.join("3/log.raft")).unwrap().len(), 0);
    wrong.shutdown().await.unwrap();
    for node in healthy.into_iter().flatten() {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn marcador_de_aplicacao_pendente_impede_reinicio() {
    struct Interrupted;
    impl Applier for Interrupted {
        fn apply(&self, _index: u64, payload: &[u8]) {
            assert!(payload.is_empty(), "interrupção para testar o marcador durável");
        }
    }

    let dir = TestDir::new();
    let opts = dir.options(17620, 1, 1);
    let node = ClusterNode::start(opts.clone(), Arc::new(Interrupted)).await.unwrap();
    wait_for(|| node.is_leader()).await;
    let last = propose(&node, Vec::new()).await;
    assert!(matches!(timeout(LIMIT, node.propose(vec![1])).await.unwrap(), Err(CasError::Storage(_))));
    let shutdown = timeout(LIMIT, node.shutdown()).await.unwrap();
    assert!(matches!(shutdown, Err(CasError::Storage(message)) if message.contains("aplicação Raft interrompida")));
    let result = ClusterNode::start(opts, Arc::new(Applied::default())).await;
    assert!(matches!(result, Err(CasError::Storage(message)) if message == format!(
        "nó do cluster precisa de ressincronização: entrada {} pode ter sido aplicada parcialmente", last + 1
    )));
}

#[tokio::test]
async fn encerramento_recusa_falha_do_aplicador_apos_saida_do_core() {
    struct Interrupted {
        entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Applier for Interrupted {
        fn apply(&self, _index: u64, payload: &[u8]) {
            if payload.is_empty() {
                return;
            }
            self.entered.lock().unwrap().take().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv_timeout(LIMIT).unwrap();
            panic!("interrupção após saída do core");
        }
    }

    let dir = TestDir::new();
    let opts = dir.options(17660, 1, 1);
    let (entered, applying) = tokio::sync::oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let node = ClusterNode::start(opts.clone(), Arc::new(Interrupted {
        entered: Mutex::new(Some(entered)),
        release: Mutex::new(release_rx),
    })).await.unwrap();
    wait_for(|| node.is_leader()).await;
    let last = propose(&node, Vec::new()).await;
    let mut watch = node.leader_watch();
    timeout(LIMIT, async {
        tokio::select! {
            entered = applying => entered.unwrap(),
            result = node.propose(vec![1]) => panic!("proposta terminou antes da aplicação: {result:?}"),
        }
    }).await.unwrap();

    let shutdown = tokio::spawn(node.shutdown());
    // O watch fecha quando o core já publicou a métrica final e saiu.
    timeout(LIMIT, async { while watch.changed().await.is_ok() {} }).await.unwrap();
    release.send(()).unwrap();
    let result = timeout(LIMIT, shutdown).await.unwrap().unwrap();
    assert!(matches!(result, Err(CasError::Storage(message)) if message == format!(
        "nó do cluster precisa de ressincronização: entrada {} pode ter sido aplicada parcialmente", last + 1
    )));
    let restart = ClusterNode::start(opts, Arc::new(Applied::default())).await;
    assert!(matches!(restart, Err(CasError::Storage(message)) if message.contains("ressincronização")));
}

#[tokio::test]
async fn reabertura_corta_apenas_cauda_incompleta() {
    let dir = TestDir::new();
    let opts = dir.options(17630, 1, 1);
    let applied = Arc::new(Applied::default());
    let node = ClusterNode::start(opts.clone(), applied.clone()).await.unwrap();
    wait_for(|| node.is_leader()).await;
    let payload = b"CREATE LOGIN raft_user WITH PASSWORD = 'teste'".to_vec();
    let index = propose(&node, payload.clone()).await;
    node.shutdown().await.unwrap();

    let log = opts.dir.join("log.raft");
    let bytes = fs::read(&log).unwrap();
    assert!(!bytes.windows(payload.len()).any(|window| window == payload));
    let mut tail = OpenOptions::new().append(true).open(&log).unwrap();
    let mut broken = [0; 9];
    broken[0] = 28;
    tail.write_all(&broken).unwrap();
    tail.sync_all().unwrap();
    drop(tail);

    let node = ClusterNode::start(opts, applied.clone()).await.unwrap();
    let reopened = fs::read(&log).unwrap();
    assert_eq!(reopened.get(..bytes.len()), Some(bytes.as_slice()));
    assert_ne!(reopened.get(bytes.len()..bytes.len() + broken.len()), Some(broken.as_slice()));
    wait_for(|| node.is_leader()).await;
    let next = propose(&node, vec![7]).await;
    assert_eq!(applied.entries(), vec![(index, payload), (next, vec![7])]);
    node.shutdown().await.unwrap();
}

#[tokio::test]
async fn reabertura_recusa_crc_invalido_so_na_parte_sincronizada() {
    let dir = TestDir::new();
    let opts = dir.options(17640, 1, 1);
    let applied = Arc::new(Applied::default());
    let node = ClusterNode::start(opts.clone(), applied.clone()).await.unwrap();
    wait_for(|| node.is_leader()).await;
    let index = propose(&node, vec![7]).await;
    node.shutdown().await.unwrap();

    let path = opts.dir.join("log.raft");
    let good = fs::read(&path).unwrap();
    let mut damaged = good.clone();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&path, &damaged).unwrap();
    let result = ClusterNode::start(opts.clone(), applied.clone()).await;
    assert!(matches!(result, Err(CasError::Storage(message)) if message.contains("CRC inválido")));
    assert_eq!(fs::read(&path).unwrap(), damaged);

    // Frame completo depois do último fsync, com CRC zero: nunca foi confirmado, e o nó volta sem ele.
    let mut tail = good.clone();
    tail.extend_from_slice(&28u32.to_le_bytes());
    tail.extend_from_slice(&[0; 32]);
    fs::write(&path, &tail).unwrap();
    let node = ClusterNode::start(opts, applied.clone()).await.unwrap();
    assert!(fs::read(&path).unwrap().starts_with(&good));
    assert_eq!(applied.entries(), vec![(index, vec![7])]);
    node.shutdown().await.unwrap();
}

#[tokio::test]
async fn reabertura_exige_metadados_do_no() {
    let dir = TestDir::new();
    let opts = dir.options(17650, 1, 1);
    let applied = Arc::new(Applied::default());
    let node = ClusterNode::start(opts.clone(), applied.clone()).await.unwrap();
    wait_for(|| node.is_leader()).await;
    let index = propose(&node, vec![7]).await;
    node.shutdown().await.unwrap();

    let log = opts.dir.join("log.raft");
    let before = fs::read(&log).unwrap();
    let marker = opts.dir.join("bootstrap.raft");
    let marker_saved = marker.with_extension("salvo");
    fs::rename(&marker, &marker_saved).unwrap();
    for name in ["hard.raft", "state.raft"] {
        let path = opts.dir.join(name);
        let moved = path.with_extension("salvo");
        fs::rename(&path, &moved).unwrap();
        let result = ClusterNode::start(opts.clone(), applied.clone()).await;
        assert!(matches!(result, Err(CasError::Storage(message)) if message.contains(name)));
        assert!(!path.exists());
        fs::rename(moved, path).unwrap();
    }
    fs::rename(marker_saved, marker).unwrap();
    for name in ["hard.raft", "state.raft", "log.raft"] {
        let path = opts.dir.join(name);
        let moved = path.with_extension("salvo");
        fs::rename(&path, &moved).unwrap();
        let result = ClusterNode::start(opts.clone(), applied.clone()).await;
        assert!(matches!(result, Err(CasError::Storage(message)) if message.contains(name) && message.contains("ressincronização")));
        assert!(!path.exists());
        fs::rename(moved, path).unwrap();
    }
    assert_eq!(fs::read(log).unwrap(), before);
    let node = ClusterNode::start(opts, applied.clone()).await.unwrap();
    wait_for(|| node.is_leader()).await;
    let next = propose(&node, vec![8]).await;
    assert_eq!(applied.entries(), vec![(index, vec![7]), (next, vec![8])]);
    node.shutdown().await.unwrap();
}

#[tokio::test]
async fn pre_validacao_de_reabertura_autentica_sem_gravar() {
    let dir = TestDir::new();
    let opts = dir.options(17670, 1, 1);
    let missing = ClusterNode::verify_reopen(opts.dir.clone(), opts.node_id, opts.secret.clone()).await;
    assert!(matches!(missing, Err(CasError::Storage(message)) if message.contains("bootstrap.raft ausente")));
    assert!(!opts.dir.exists());

    let node = ClusterNode::start(opts.clone(), Arc::new(Applied::default())).await.unwrap();
    wait_for(|| node.is_leader()).await;
    propose(&node, vec![7]).await;
    node.shutdown().await.unwrap();

    let snapshot = || fs::read_dir(&opts.dir).unwrap().map(|entry| {
        let entry = entry.unwrap();
        let meta = entry.metadata().unwrap();
        let bytes = (entry.file_name() != "log.raft").then(|| fs::read(entry.path()).unwrap());
        (entry.file_name(), (meta.len(), meta.modified().unwrap(), bytes))
    }).collect::<std::collections::BTreeMap<_, _>>();
    let before = snapshot();
    let mut wrong = opts.secret.clone();
    wrong.reverse();
    let invalid_secret = ClusterNode::verify_reopen(opts.dir.clone(), opts.node_id, wrong).await;
    assert!(matches!(invalid_secret, Err(CasError::Storage(message)) if message.contains("falha de autenticação")));
    assert_eq!(snapshot(), before);

    let invalid_node = ClusterNode::verify_reopen(opts.dir.clone(), opts.node_id + 1, opts.secret.clone()).await;
    assert!(matches!(invalid_node, Err(CasError::Storage(message)) if message.contains("pertence a outro nó")));
    ClusterNode::verify_reopen(opts.dir.clone(), opts.node_id, opts.secret.clone()).await.unwrap();
    assert_eq!(snapshot(), before);
}
