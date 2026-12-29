use cassql_catalog::BrokerEndpointState;
use cassql_cluster::BrokerTransport;
use cassql_core::config::BrokerTransportConfig;
use cassql_exec::{broker, Engine};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::JoinSet;

pub async fn run(engine: Weak<Engine>, config: BrokerTransportConfig, transport: BrokerTransport, mut shutdown: watch::Receiver<bool>) {
    run_on(engine, config, transport, &mut shutdown, None).await;
}

async fn run_on(engine: Weak<Engine>, config: BrokerTransportConfig, transport: BrokerTransport, shutdown: &mut watch::Receiver<bool>,
    mut bound: Option<TcpListener>) {
    let Some(started) = engine.upgrade() else { return };
    let mut wake = broker::subscribe_activation(&started);
    drop(started);
    let transport = Arc::new(transport);
    let slots = Arc::new(Semaphore::new(32));
    let mut inbound = JoinSet::new();
    let mut outbound = JoinSet::new();
    let mut pending = BTreeSet::new();
    let mut running = HashMap::new();
    let refill = Notify::new();
    let mut retry: BTreeMap<_, (Instant, u64)> = BTreeMap::new();
    let mut listener: Option<TcpListener> = None;
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let config = Arc::new(config);
    let identity: Arc<str> = Arc::from(config.identity.as_str());
    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = inbound.join_next(), if !inbound.is_empty() => {},
            result = outbound.join_next_with_id(), if !outbound.is_empty() => {
                if let Some((key, accepted)) = result.and_then(|result| finish_send(&mut running, result)) {
                    pending.remove(&key);
                    if accepted {
                        retry.remove(&key);
                        refill.notify_one();
                    }
                    else {
                        let delay = retry.get(&key).map_or(1, |(_, delay)| delay.saturating_mul(2).min(60));
                        retry.insert(key, (Instant::now() + Duration::from_secs(delay), delay));
                    }
                }
            },
            _ = async {
                tokio::select! { _ = interval.tick() => {}, _ = wake.changed() => {}, _ = refill.notified() => {} }
            } => {
                let Some(engine) = engine.upgrade() else { break };
                let endpoint = broker::network_endpoint(&engine).filter(|endpoint| endpoint.state == BrokerEndpointState::Started
                    && endpoint.certificate == *identity);
                let desired = endpoint.map(|endpoint| endpoint.listen);
                if listener.as_ref().and_then(|socket| socket.local_addr().ok()) != desired {
                    listener = None;
                    inbound.abort_all();
                    if let Some(address) = desired {
                        let socket = if bound.as_ref().is_some_and(|socket| socket.local_addr().ok() == Some(address)) {
                            Ok(bound.take().expect("listener reservado"))
                        } else { TcpListener::bind(address).await };
                        match socket {
                            Ok(socket) => listener = Some(socket),
                            Err(_) => tracing::warn!(%address, "Endpoint do Broker não conseguiu abrir o listener"),
                        }
                    }
                }
                if listener.is_none() || pending.len() >= 16 { continue; }
                let id = identity.clone();
                let reader = engine.clone();
                let now = Instant::now();
                retry.retain(|_, (next, _)| now.saturating_duration_since(*next) < Duration::from_secs(600));
                let excluded: BTreeSet<_> = pending.iter().copied().chain(retry.iter().filter(|(_, (next, _))| *next > now).map(|(&key, _)| key)).collect();
                let limit = 16 - pending.len();
                let requests = match tokio::task::spawn_blocking(move || broker::outgoing_remote_where(&reader, &id, limit,
                    |db, handle| !excluded.contains(&(db, handle)))).await {
                    Ok(Ok(requests)) => requests,
                    _ => { tracing::warn!("Falha lendo o outbox confirmado do Broker"); continue; }
                };
                for request in requests {
                    if pending.len() >= 16 { break; }
                    let key = request.retry_key();
                    if retry.get(&key).is_some_and(|(next, _)| *next > Instant::now()) || !pending.insert(key) { continue; }
                    let transport = transport.clone();
                    let config = config.clone();
                    let engine = engine.clone();
                    let task = outbound.spawn(async move {
                        let active = broker::network_endpoint(&engine).is_some_and(|endpoint| endpoint.state == BrokerEndpointState::Started
                            && endpoint.certificate == config.identity);
                        let code = if active { send(&transport, &config, &request).await } else { 40517 };
                        let marked = tokio::task::spawn_blocking(move || broker::acknowledge_remote_code(&engine, &request, code)).await;
                        matches!(code, 0 | 8408 | 8426 | 8430 | 9615) && matches!(marked, Ok(Ok(())))
                    });
                    running.insert(task.id(), key);
                }
            },
            incoming = async { match &listener { Some(socket) => socket.accept().await, None => std::future::pending().await } } => {
                let Ok((tcp, _)) = incoming else { listener = None; continue };
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let Some(engine) = engine.upgrade() else { break };
                let tls = transport.clone();
                let identity = identity.clone();
                inbound.spawn(async move {
                    let _slot = slot;
                    let _ = tls.receive(tcp, move |from, to, frame| async move {
                        let result = tokio::task::spawn_blocking(move || {
                            let _connection = broker::note_network_connection(&engine, true);
                            broker::incoming_remote(&engine, &identity, from, to, &frame)
                        }).await;
                        let code: i32 = match result {
                            Ok(Ok(())) => 0,
                            Ok(Err(cassql_core::CasError::Sql { number, .. })) if number > 0 => number,
                            _ => 50000,
                        };
                        // Sucesso conserva o formato anterior. Erros levam somente o código.
                        Ok(if code == 0 { vec![1] } else { code.to_be_bytes().to_vec() })
                    }).await;
                });
            },
        }
    }
    drop(listener);
    inbound.shutdown().await;
    outbound.shutdown().await;
}

type SendKey = (uuid::Uuid, [u8; 16]);

fn finish_send(running: &mut HashMap<tokio::task::Id, SendKey>, result: Result<(tokio::task::Id, bool), tokio::task::JoinError>)
    -> Option<(SendKey, bool)> {
    let (id, accepted) = match result {
        Ok(done) => done,
        Err(error) => (error.id(), false),
    };
    Some((running.remove(&id)?, accepted))
}

async fn send(transport: &BrokerTransport, config: &BrokerTransportConfig, request: &broker::RemoteSend) -> i32 {
    let Some(peer) = config.peers.get(&request.to) else { return -1 };
    // Só os destinos pré-configurados pelo administrador são contatados (inclusive após mudança de rota).
    let address = [Some(&request.address), request.mirror.as_ref()].into_iter().flatten()
        .find_map(|value| socket_address(value).ok().filter(|address| peer.address == *address));
    let Some(address) = address else { return -1 };
    let Ok(ack) = transport.request(request.from, request.to, address, &request.frame).await else { return -1 };
    match ack.as_slice() {
        [1] => 0,
        [a, b, c, d] => i32::from_be_bytes([*a, *b, *c, *d]).max(1),
        _ => -1,
    }
}

fn socket_address(value: &str) -> io::Result<SocketAddr> {
    value.split_once("://").filter(|(scheme, _)| scheme.eq_ignore_ascii_case("tcp"))
        .and_then(|(_, host)| host.parse().ok()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Rota TCP exige IP e porta"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn panico_libera_chave_do_envio() {
        let key = (uuid::Uuid::new_v4(), [1; 16]);
        let mut tasks = JoinSet::new();
        let id = tasks.spawn(async { std::panic::resume_unwind(Box::new("falha de envio")) }).id();
        let mut running = HashMap::from([(id, key)]);
        assert_eq!(finish_send(&mut running, tasks.join_next_with_id().await.unwrap()), Some((key, false)));
        assert!(running.is_empty());
    }

    #[tokio::test]
    #[ignore = "requer openssl no PATH para gerar certificados efêmeros"]
    async fn transporte_real_drena_uma_conversa_sem_esperar_o_proximo_tick() {
        use cassql_core::config::BrokerTransportPeer;
        use std::path::PathBuf;
        use uuid::Uuid;

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }
        let dir = Fixture(std::env::temp_dir().join(format!("cassql_broker_rede_{}", Uuid::new_v4())));
        std::fs::create_dir_all(&dir.0).unwrap();
        let openssl = |args: &[&str]| {
            assert!(std::process::Command::new("openssl").current_dir(&dir.0).args(args).output().unwrap().status.success());
        };
        openssl(&["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout", "ca.key",
            "-out", "ca.pem", "-days", "1", "-subj", "/CN=Broker test CA", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign"]);
        for (name, serial) in [("a.test", "1"), ("b.test", "2")] {
            let (key, csr, cert) = (format!("{name}.key"), format!("{name}.csr"), format!("{name}.pem"));
            openssl(&["req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout", &key,
                "-out", &csr, "-subj", &format!("/CN={name}"), "-addext", &format!("subjectAltName=DNS:{name}"), "-addext", "extendedKeyUsage=serverAuth,clientAuth"]);
            openssl(&["x509", "-req", "-in", &csr, "-CA", "ca.pem", "-CAkey", "ca.key", "-set_serial", serial, "-copy_extensions", "copy", "-out", &cert, "-days", "1"]);
        }
        let a = Arc::new(Engine::open(dir.0.join("a")).unwrap());
        let b = Arc::new(Engine::open(dir.0.join("b")).unwrap());
        let a_socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b_socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a_addr = a_socket.local_addr().unwrap();
        let b_addr = b_socket.local_addr().unwrap();
        let exec = |engine: &Engine, sql: &str| {
            let mut s = engine.new_session();
            let rows = engine.execute_in_session_strict(&mut s, sql).unwrap().rows;
            engine.close_session(&mut s);
            rows
        };
        for (engine, addr) in [(&a, a_addr), (&b, b_addr)] {
            exec(engine, &format!("USE master; CREATE ENDPOINT e STATE = STARTED AS TCP (LISTENER_PORT = {}) FOR SERVICE_BROKER (AUTHENTICATION = CERTIFICATE teste, ENCRYPTION = REQUIRED); CREATE DATABASE d", addr.port()));
            exec(engine, "USE d; CREATE QUEUE q1; CREATE SERVICE s1 ON QUEUE q1 ([DEFAULT]); CREATE QUEUE q2; CREATE SERVICE s2 ON QUEUE q2 ([DEFAULT]); GRANT CONNECT TO public; GRANT SEND ON SERVICE::s2 TO public;");
        }
        let guid = |engine: &Engine| Uuid::parse_str(&exec(engine, "SELECT service_broker_guid FROM sys.databases WHERE name = 'd'")[0][0]).unwrap();
        let config = |local: &str, remote: &str, target, address| BrokerTransportConfig { identity: "teste".into(),
            ca_file: dir.0.join("ca.pem"), cert_file: dir.0.join(format!("{local}.pem")), key_file: dir.0.join(format!("{local}.key")),
            peers: BTreeMap::from([(target, BrokerTransportPeer { address, server_name: remote.into(), cert_file: dir.0.join(format!("{remote}.pem")) })]) };
        let (stop, watch) = watch::channel(false);
        let spawn = |engine: &Arc<Engine>, settings: BrokerTransportConfig, listener| {
            let transport = BrokerTransport::open(&settings).unwrap();
            let engine = Arc::downgrade(engine);
            let mut watch = watch.clone();
            tokio::spawn(async move { run_on(engine, settings, transport, &mut watch, Some(listener)).await })
        };
        let ta = spawn(&a, config("a.test", "b.test", guid(&b), b_addr), a_socket);
        let tb = spawn(&b, config("b.test", "a.test", guid(&a), a_addr), b_socket);
        let guid = guid(&b);
        exec(&a, &format!("USE d; CREATE ROUTE r WITH SERVICE_NAME = 's2', BROKER_INSTANCE = '{guid}', ADDRESS = 'TCP://{b_addr}';
            BEGIN TRAN; DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF;
            DECLARE @i int = 0; WHILE @i < 16 BEGIN SEND ON CONVERSATION @h (0x01); SET @i += 1; END; COMMIT"));
        let result = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if exec(&b, "USE d; SELECT COUNT(*) FROM q2") == [["16"]]
                    && exec(&a, "USE d; SELECT COUNT(*) FROM sys.transmission_queue") == [["0"]] { break; }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }).await;
        stop.send(true).unwrap();
        ta.await.unwrap();
        tb.await.unwrap();
        result.expect("16 mensagens não deveriam exigir 16 ticks");
        assert_eq!(exec(&b, "USE d; RECEIVE message_sequence_number FROM q2"),
            (0..16).map(|sequence| vec![sequence.to_string()]).collect::<Vec<_>>());
    }
}
