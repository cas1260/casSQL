use super::*;

const WAIT: Duration = Duration::from_secs(25);

#[test]
fn erro_de_manutencao_nao_encerra_o_laco_do_broker() {
    assert_eq!(Backend::broker_round_result(Err(CasError::Storage("liderança perdida".into()))), 0);
    assert_eq!(Backend::broker_round_result(Ok(4)), 4);
}

#[test]
fn resultado_clr_com_largura_incorreta_e_erro_sql() {
    let root = std::env::temp_dir().join(format!("cassql-clr-largura-{}", Uuid::new_v4()));
    let engine = Engine::open(root).unwrap();
    let mut result = ExecResult::default();
    result.push_result_set(cassql_exec::ResultSet { columns: Vec::new(), rows: vec![vec![SqlValue::I32(1)]] });
    let target = cassql_exec::clr_raft::InsertTarget { table: vec!["valores".into()], columns: vec!["a".into(), "b".into()] };
    assert!(matches!(cassql_exec::clr_raft::apply_result(&engine, &mut SessionState::default(), &result, Some(&target)),
        Err(CasError::Sql { number: 213, .. })));
}

pub(super) struct Group {
    root: PathBuf,
    options: Vec<ClusterOptions>,
    password: String,
}

struct Legacy(Machine);

impl Applier for Legacy {
    fn apply(&self, index: u64, payload: &[u8]) { self.0.apply(index, payload); }
    fn apply_committed(&self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) { self.0.apply_committed(index, epoch, payload); }
}

impl Group {
    pub(super) fn new() -> (Self, Vec<std::net::TcpListener>) {
        // Só para diagnóstico: um teste isolado não instala coletor de log.
        if std::env::var_os("CASSQL_TEST_LOG").is_some() { let _ = tracing_subscriber::fmt().with_ansi(false).try_init(); }
        let root = std::env::temp_dir().join(format!("cassql-recursos-{}", Uuid::new_v4()));
        let listeners: Vec<_> = (0..3).map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap()).collect();
        let peers: Vec<_> = listeners.iter().enumerate().map(|(index, listener)| PeerAddr { id: index as u64 + 1,
            raft_addr: listener.local_addr().unwrap().to_string() }).collect();
        let secret = DetSeed::fresh().seed.to_vec();
        let options = peers.iter().map(|peer| ClusterOptions { node_id: peer.id, listen: peer.raft_addr.clone(), peers: peers.clone(),
            dir: root.join(peer.id.to_string()).join("raft"), secret: secret.clone(), heartbeat_ms: 250,
            election_min_ms: 1500, election_max_ms: 3000 }).collect();
        (Self { root, options, password: cassql_auth::generate_random_sa_password() }, listeners)
    }

    pub(super) fn machine(&self, index: usize) -> Arc<Machine> {
        let path = self.options[index].dir.parent().unwrap().to_owned();
        cassql_auth::AuthManager::open_with_sa_password(&path, Some(&self.password)).unwrap();
        let logs = self.root.join("logs");
        fs::create_dir_all(&logs).unwrap();
        Arc::new(Machine { clr: Some((None, logs)), ..Machine::for_raft(path, 16) })
    }

    pub(super) async fn start(&self, index: usize, listener: std::net::TcpListener) -> Backend {
        let machine = self.machine(index);
        listener.set_nonblocking(true).unwrap();
        let node = ClusterNode::start_with_listener(self.options[index].clone(), machine.clone(), tokio::net::TcpListener::from_std(listener).unwrap()).await.unwrap();
        Backend { node: Arc::new(node), machine, routing: None, sharding: None }
    }

    pub(super) fn listen(&self, index: usize) -> std::net::TcpListener {
        std::net::TcpListener::bind(&self.options[index].listen).unwrap()
    }

    pub(super) async fn start_applier(&self, index: usize, listener: std::net::TcpListener, applier: Arc<dyn Applier>) -> ClusterNode {
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let options = self.options[index].clone();
        ClusterNode::start_with_listener(options, applier, listener).await.unwrap()
    }

    pub(super) fn options(&self, index: usize) -> &ClusterOptions { &self.options[index] }
}

pub(super) async fn leader(nodes: &[Option<Backend>]) -> usize {
    tokio::time::timeout(WAIT, async {
        loop {
            for (index, node) in nodes.iter().enumerate().filter_map(|(index, node)| Some((index, node.as_ref()?))) {
                if node.node.is_leader() && node.node.authorize_read(Duration::from_millis(800)).await.is_ok() { return index; }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await.unwrap()
}

pub(super) fn session(node: &Backend, db: &str) -> SessionState {
    let principal_id = node.machine.engine().unwrap().auth.get_login("sa").unwrap().principal_id;
    // Como numa conexão real, cada sessão tem o próprio número: o detector de impasse junta as transações pelo SPID.
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1_000);
    SessionState { session_id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), cluster_principal_id: Some(principal_id),
        current_db: db.into(), ..Default::default() }
}

pub(super) async fn run(node: &Backend, life: &Arc<Uuid>, session: &mut SessionState, sql: &str) -> ExecResult {
    node.batch(life, session, sql.into(), false).await.unwrap_or_else(|error| panic!("{:.90}: {error}", sql))
}

async fn observe(node: &Backend, db: &str, sql: &str) -> Vec<Vec<SqlValue>> {
    let life = Arc::new(Uuid::new_v4());
    let mut session = session(node, db);
    node.batch(&life, &mut session, sql.into(), true).await
        .unwrap_or_else(|error| panic!("nó {}: {sql}: {error}; {:?}", node.node.node_id(), node.node.status())).typed_rows
}

pub(super) async fn stop(node: Backend) {
    // Como na parada real: corta o Raft num ponto em que tudo o que foi confirmado já foi aplicado. Sem quórum não há corte.
    let start = std::time::Instant::now();
    let cut = loop {
        if let Ok(Some(cut)) = tokio::time::timeout(Duration::from_secs(3), node.node.try_shutdown_cut()).await.map(|cut| cut.unwrap()) { break Some(cut); }
        if start.elapsed() > Duration::from_secs(3) && node.node.authorize_read(Duration::from_secs(1)).await.is_err() { break None; }
        assert!(start.elapsed() < Duration::from_secs(30), "nó com quórum não chegou ao corte da parada");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    Arc::try_unwrap(node.node).ok().unwrap().shutdown().await.unwrap();
    drop(cut);
}

/// Tira do lugar a pasta de um nó parado. No Windows, antivírus e indexação seguram por pouco tempo um arquivo recém-fechado (erros 5 e
/// 32), e a pasta não muda de nome. O limite é curto: arquivo preso pelo próprio nó ainda falha.
pub(super) async fn retire(path: &Path, extension: &str) {
    let start = std::time::Instant::now();
    loop {
        match fs::rename(path, path.with_extension(extension)) {
            Ok(()) => break,
            Err(error) if cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32)) && start.elapsed() < Duration::from_secs(5) =>
                tokio::time::sleep(Duration::from_millis(50)).await,
            Err(error) => panic!("pasta do nó parado ainda presa depois de {:?}: {error}", start.elapsed()),
        }
    }
    if start.elapsed() >= Duration::from_millis(50) { eprintln!("PASTA PRESA por {:?}: {}", start.elapsed(), path.display()); }
}

pub(super) async fn fresh_via_snapshot(group: &Group, nodes: &mut [Option<Backend>], old: usize, writer: usize) {
    let node = nodes[writer].as_ref().unwrap();
    node.node.request_snapshot().await.unwrap();
    let path = group.options[old].dir.parent().unwrap();
    retire(path, "retirado").await;
    let principal = session(node, "master").cluster_principal_id;
    for _ in 0..70 {
        let command = Command { id: Uuid::new_v4(), login: "sa".into(), principal_id: principal, sql: "SELECT 1".into(), seed: DetSeed::fresh(),
            rpc: None, txn: None, agent: None, shard: None };
        node.propose(command).await.unwrap().0.unwrap();
    }
    node.node.request_snapshot().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    node.node.request_snapshot().await.unwrap();
    let replacement = group.start(old, group.listen(old)).await;
    tokio::time::timeout(WAIT, async {
        while !path.join(ENGINE_SELECTOR).is_file() {
            node.node.request_snapshot().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    nodes[old] = Some(replacement);
}

#[test]
fn lista_raft_recusa_comandos_que_exigiriam_execucao_local() {
    let validate = |sql: &str| validate_batch_inner(sql, None, false, &mut SessionState::default(), false, true);
    for sql in ["CREATE ASSEMBLY A FROM 'C:\\a.dll'", "CREATE ASSEMBLY A FROM 0xAA WITH PERMISSION_SET = UNSAFE",
        "INSERT Outro.dbo.valores VALUES (1)", "WAITFOR DELAY '00:00:01'", "ALTER DATABASE Cofre SET QUERY_STORE = ON", "ALTER DATABASE Cofre SET ENABLE_BROKER, QUERY_STORE = ON",
        "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino', '6f9619ff-8b86-d011-b42d-00c04fc964ff';"] {
        assert!(matches!(validate(sql), Err(CasError::Sql { number: 40510, .. })), "{sql}");
    }
    assert!(validate("WAITFOR (RECEIVE TOP (1) message_body FROM dbo.fila), TIMEOUT 1000").is_ok());
    assert!(validate("GRANT SEND ON SERVICE::[//demo/alvo] TO operador").is_ok());
    let binario = "aa".repeat(cassql_net::server::CLUSTER_MAX_SQL_BYTES);
    let assembly = format!("CREATE ASSEMBLY A FROM 0x{binario}");
    assert!(validate(&assembly).is_ok());
    for sql in [format!("SELECT '{binario}'"), format!("{assembly}; SELECT 1"),
        format!("CREATE ASSEMBLY A FROM 0x{}", "a".repeat(cassql_net::server::CLUSTER_MAX_ASSEMBLY_SQL_BYTES))] {
        assert!(matches!(validate(&sql), Err(CasError::Sql { number: 40510, .. })), "{:.40}", sql);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ledger_raft_recupera_snapshot_e_reverte_transacao_da_epoca_anterior() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let old = leader(&nodes).await;
    let life = Arc::new(Uuid::new_v4());
    let writer = nodes[old].as_ref().unwrap();
    let mut original = session(writer, "master");
    for sql in ["CREATE DATABASE Cofre", "USE Cofre", "CREATE TABLE dbo.contas (id int NOT NULL PRIMARY KEY, saldo int) WITH (LEDGER = ON)",
        "INSERT dbo.contas VALUES (1, 100), (2, 50)", "UPDATE dbo.contas SET saldo=80 WHERE id=1", "DELETE dbo.contas WHERE id=2",
        "BEGIN TRANSACTION", "INSERT dbo.contas VALUES (3, 999)"] {
        run(writer, &life, &mut original, sql).await;
    }
    stop(nodes[old].take().unwrap()).await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let mut current = session(writer, "Cofre");
    let digest = run(writer, &life, &mut current, "EXEC sys.sp_generate_database_ledger_digest").await;
    let SqlValue::String(digest) = &digest.typed_rows[0][0] else { panic!("digest ausente"); };
    let verify = format!("DECLARE @digest nvarchar(max) = N'{}'; EXEC sys.sp_verify_database_ledger @digest", digest.replace('\'', "''"));
    let engine = writer.machine.engine().unwrap();
    // Índice mudado depois do checkpoint: o `indexes.json` fica para trás, e a verificação não pode acusar o livro.
    {
        let _gate = writer.machine.gate.lock().unwrap();
        assert!(checkpoint_snapshot(&engine).unwrap());
    }
    run(writer, &life, &mut current, "INSERT dbo.contas VALUES (4, 10)").await;
    run(writer, &life, &mut current, &verify).await;
    run(writer, &life, &mut current, "DELETE dbo.contas WHERE id=4").await;
    let verification = {
        let _gate = writer.machine.gate.lock().unwrap();
        let statements = cassql_sql_parser::parse_sql(&verify).unwrap();
        cassql_exec::ledger_verify::Verification::copy(&engine, &mut current, &Statement::Block(statements)).unwrap()
    };
    run(writer, &life, &mut current, "UPDATE dbo.contas SET saldo=85 WHERE id=1").await;
    verification.verify(&engine, &current).unwrap();
    drop(engine);
    fresh_via_snapshot(&group, &mut nodes, old, elected).await;
    let query = "SELECT id, saldo, ledger_start_transaction_id FROM dbo.contas ORDER BY id";
    let expected = observe(nodes[elected].as_ref().unwrap(), "Cofre", query).await;
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0][..2], [SqlValue::I32(1), SqlValue::I32(85)]);
    for node in nodes.iter().flatten() {
        assert_eq!(observe(node, "Cofre", query).await, expected);
        observe(node, "Cofre", &verify).await;
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broker_raft_ativa_uma_vez_apos_eleicao_e_preserva_temporizador() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let old = leader(&nodes).await;
    let life = Arc::new(Uuid::new_v4());
    let writer = nodes[old].as_ref().unwrap();
    let mut current = session(writer, "master");
    for sql in ["CREATE DATABASE Mensagens", "USE Mensagens", "CREATE TABLE dbo.ativadas (id int)",
        "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino", "CREATE SERVICE Origem ON QUEUE dbo.origem",
        "CREATE SERVICE Destino ON QUEUE dbo.destino ([DEFAULT])",
        "CREATE PROCEDURE dbo.Atender AS BEGIN RECEIVE TOP (1) message_body FROM dbo.destino; INSERT dbo.ativadas VALUES (1); END",
        "ALTER QUEUE dbo.destino WITH ACTIVATION (STATUS = ON, PROCEDURE_NAME = dbo.Atender, MAX_QUEUE_READERS = 1, EXECUTE AS OWNER)",
        "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0xCAFE); BEGIN CONVERSATION TIMER (@h) TIMEOUT = 0;"] {
        run(writer, &life, &mut current, sql).await;
    }
    run(writer, &life, &mut current, "BEGIN TRANSACTION").await;
    let consumed = run(writer, &life, &mut current, "RECEIVE TOP (1) message_body FROM dbo.destino").await;
    assert_eq!(consumed.typed_rows, vec![vec![SqlValue::Bytes(vec![0xCA, 0xFE])]]);
    stop(nodes[old].take().unwrap()).await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    // Trabalho que falha só volta depois de 1 segundo ou mais, como no serviço: três rodadas seguidas podem não bastar.
    let start = std::time::Instant::now();
    while observe(writer, "Mensagens", "SELECT id FROM dbo.ativadas").await.is_empty() {
        let failures: Vec<_> = writer.machine.broker_schedule.lock().unwrap().failures.values().map(|(count, _)| *count).collect();
        assert!(start.elapsed() < WAIT, "a ativação não rodou; falhas por trabalho: {failures:?}");
        writer.run_broker_tick().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for _ in 0..3 { writer.run_broker_tick().await.unwrap(); }
    fresh_via_snapshot(&group, &mut nodes, old, elected).await;
    for node in nodes.iter().flatten() {
        assert_eq!(observe(node, "Mensagens", "SELECT id FROM dbo.ativadas").await, vec![vec![SqlValue::I32(1)]]);
        assert!(observe(node, "Mensagens", "SELECT conversation_handle FROM dbo.destino").await.is_empty());
        assert_eq!(observe(node, "Mensagens", "SELECT message_type_name FROM dbo.origem").await,
            vec![vec![SqlValue::String("http://schemas.microsoft.com/SQL/ServiceBroker/DialogTimer".into())]]);
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

const GRANTS_NOVOS: [&str; 3] = ["GRANT CREATE ROUTE TO public", "GRANT ALTER ANY SERVICE TO public", "GRANT CREATE TYPE TO public"];
const PERMISSOES_NOVAS: &str = "SELECT permission_name FROM sys.database_permissions \
    WHERE permission_name IN ('CREATE ROUTE', 'ALTER ANY SERVICE', 'CREATE TYPE') ORDER BY permission_name";

fn permissoes_novas(machine: &Machine) -> Vec<Vec<SqlValue>> {
    machine.engine().unwrap().execute_in_session_strict(&mut SessionState::default(), PERMISSOES_NOVAS).unwrap().typed_rows
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permissoes_novas_aplicam_iguais_nos_tres_nos() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let writer = nodes[leader(&nodes).await].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    for sql in GRANTS_NOVOS { run(writer, &life, &mut current, sql).await; }
    assert!(writer.machine.sql_v2_enabled());
    for node in nodes.iter().flatten() {
        node.node.authorize_read(WAIT).await.unwrap();
        assert_eq!(permissoes_novas(&node.machine),
            ["ALTER ANY SERVICE", "CREATE ROUTE", "CREATE TYPE"].map(|nome| vec![SqlValue::String(nome.into())]));
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn votante_antigo_nao_recebe_sql_v2() {
    let (group, mut listeners) = Group::new();
    let legacy_listener = listeners.pop().unwrap();
    let first_listener = listeners.remove(0);
    let second_listener = listeners.remove(0);
    let (first, second) = tokio::join!(group.start(0, first_listener), group.start(1, second_listener));
    let nodes = [Some(first), Some(second)];
    let index = leader(&nodes).await;
    legacy_listener.set_nonblocking(true).unwrap();
    let legacy = ClusterNode::start_with_listener(group.options[2].clone(), Arc::new(Legacy(Machine::new(group.machine(2).data_dir.clone(), 16))),
        tokio::net::TcpListener::from_std(legacy_listener).unwrap()).await.unwrap();
    legacy.authorize_read(WAIT).await.unwrap();
    let writer = nodes[index].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    run(writer, &life, &mut current, "CREATE TABLE normal (id int)").await;
    for sql in ["CREATE DATABASE Cofre WITH LEDGER = ON", "CREATE QUEUE dbo.fila", "CREATE ASSEMBLY A FROM 0x0A"].into_iter().chain(GRANTS_NOVOS) {
        assert!(matches!(writer.batch(&life, &mut current, sql.into(), false).await, Err(CasError::Sql { number: 40510, .. })), "{sql}");
    }
    assert!(!writer.machine.sql_v2_enabled());
    assert!(permissoes_novas(&writer.machine).is_empty());
    legacy.shutdown().await.unwrap();
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

async fn colunas_de_select(node: &Backend) -> Vec<Option<String>> {
    node.node.authorize_read(WAIT).await.unwrap();
    node.machine.engine().unwrap().auth.database_permission_rows("master").into_iter()
        .filter(|row| row.permission == cassql_auth::Permission::Select).map(|row| row.column).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn grant_usa_o_formato_antigo_ate_o_novo_ser_ligado() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let writer = nodes[leader(&nodes).await].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    run(writer, &life, &mut current, "CREATE TABLE t (id int)").await;
    run(writer, &life, &mut current, "CREATE ROLE r").await;
    for novo in [false, true] {
        if novo { run(writer, &life, &mut current, "CREATE DATABASE Cofre WITH LEDGER = ON").await; }
        assert_eq!(writer.machine.sql_v2_enabled(), novo);
        run(writer, &life, &mut current, "GRANT SELECT (id) ON dbo.t TO r").await;
        run(writer, &life, &mut current, "REVOKE SELECT ON dbo.t FROM r").await;
        // Só a regra da 0.2.3 deixa a concessão de coluna depois do REVOKE da tabela.
        let esperado: &[Option<String>] = if novo { &[] } else { &[Some("id".into())] };
        for node in nodes.iter().flatten() { assert_eq!(colunas_de_select(node).await, esperado); }
        if !novo {
            run(writer, &life, &mut current, "REVOKE SELECT (id) ON dbo.t FROM r").await;
            for node in nodes.iter().flatten() { assert!(colunas_de_select(node).await.is_empty()); }
        }
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_aceita_duas_sessoes_gravando_em_paralelo() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let writer = nodes[leader(&nodes).await].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let second_life = Arc::new(Uuid::new_v4());
    let mut first = session(writer, "master");
    run(writer, &life, &mut first, "CREATE DATABASE Concorrencia").await;
    run(writer, &life, &mut first, "USE Concorrencia").await;
    run(writer, &life, &mut first, "CREATE TABLE dbo.valores (id int)").await;
    let mut second = session(writer, "Concorrencia");
    tokio::join!(run(writer, &life, &mut first, "INSERT dbo.valores VALUES (1)"),
        run(writer, &second_life, &mut second, "INSERT dbo.valores VALUES (2)"));
    // Todos são lidos antes de qualquer parada: um nó sozinho não tem quórum para confirmar leitura.
    for node in nodes.iter().flatten() {
        assert_eq!(observe(node, "Concorrencia", "SELECT id FROM dbo.valores ORDER BY id").await,
            vec![vec![SqlValue::I32(1)], vec![SqlValue::I32(2)]]);
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broker_raft_desativa_fila_apos_cinco_rollbacks_sem_bloquear_outra() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let writer = nodes[leader(&nodes).await].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    for sql in ["CREATE DATABASE Filas", "USE Filas", "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.falha", "CREATE QUEUE dbo.saudavel",
        "CREATE SERVICE Origem ON QUEUE dbo.origem", "CREATE SERVICE Falha ON QUEUE dbo.falha ([DEFAULT])",
        "CREATE SERVICE Saudavel ON QUEUE dbo.saudavel ([DEFAULT])",
        "CREATE PROCEDURE dbo.Atender AS RECEIVE TOP (1) message_body FROM dbo.saudavel",
        "ALTER QUEUE dbo.saudavel WITH ACTIVATION (STATUS = ON, PROCEDURE_NAME = dbo.Atender, MAX_QUEUE_READERS = 1, EXECUTE AS OWNER)",
        "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Falha' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0xAA);",
        "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Saudavel' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0xBB);"] {
        run(writer, &life, &mut current, sql).await;
    }
    for _ in 0..5 {
        for sql in ["BEGIN TRANSACTION", "RECEIVE TOP (1) message_body FROM dbo.falha", "ROLLBACK TRANSACTION"] {
            run(writer, &life, &mut current, sql).await;
        }
    }
    for _ in 0..3 { writer.run_broker_tick().await.unwrap(); }
    for node in nodes.iter().flatten() {
        node.node.authorize_read(WAIT).await.unwrap();
        let engine = node.machine.engine().unwrap();
        {
            let catalog = engine.catalog.lock().unwrap();
            assert!(!catalog.get_table_in_db("Filas", "dbo", "falha").unwrap().queue.as_ref().unwrap().enabled);
        }
        assert!(observe(node, "Filas", "SELECT message_body FROM dbo.saudavel").await.is_empty());
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broker_raft_acorda_no_commit_e_processa_varias_mensagens_na_rodada() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let writer = nodes[leader(&nodes).await].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    for sql in ["CREATE DATABASE Vazao", "USE Vazao", "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino",
        "CREATE SERVICE Origem ON QUEUE dbo.origem", "CREATE SERVICE Destino ON QUEUE dbo.destino ([DEFAULT])",
        "CREATE PROCEDURE dbo.Atender AS RECEIVE TOP (1) message_body FROM dbo.destino",
        "ALTER QUEUE dbo.destino WITH ACTIVATION (STATUS = ON, PROCEDURE_NAME = dbo.Atender, MAX_QUEUE_READERS = 1, EXECUTE AS OWNER)"] {
        run(writer, &life, &mut current, sql).await;
    }
    let mut wake = cassql_exec::broker::subscribe_activation(&writer.machine.engine().unwrap());
    run(writer, &life, &mut current, "BEGIN TRANSACTION").await;
    for _ in 0..4 {
        run(writer, &life, &mut current, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0xAA);").await;
    }
    assert!(!wake.has_changed().unwrap());
    run(writer, &life, &mut current, "COMMIT TRANSACTION").await;
    wake.changed().await.unwrap();
    assert_eq!(writer.run_broker_tick().await.unwrap(), 4);
    for node in nodes.iter().flatten() { assert!(observe(node, "Vazao", "SELECT message_body FROM dbo.destino").await.is_empty()); }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recolhimento_de_paginas_escolhe_as_mesmas_em_todos_os_nos() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    for sql in ["CREATE DATABASE Paginas", "USE Paginas", "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino",
        "CREATE SERVICE Origem ON QUEUE dbo.origem", "CREATE SERVICE Destino ON QUEUE dbo.destino ([DEFAULT])"] {
        run(writer, &life, &mut current, sql).await;
    }
    let send = |bytes: usize| format!("DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0x{});", "41".repeat(bytes));
    let sizes = [6000, 6000, 9000, 6000, 6000, 6000];
    for bytes in sizes { run(writer, &life, &mut current, &send(bytes)).await; }
    for _ in sizes {
        let received = run(writer, &life, &mut current, "RECEIVE TOP (1) message_body FROM dbo.destino").await;
        assert_eq!(received.typed_rows.len(), 1);
    }

    let command = Command { id: Uuid::new_v4(), login: String::new(), principal_id: None, sql: String::new(), seed: DetSeed::fresh(),
        rpc: None, txn: None, agent: None, shard: None };
    let entry = VersionedCommand { command, database: String::new(), broker: Some(cassql_exec::broker_raft::Work::ReclaimPages),
        inspections: Vec::new(), clr: None };
    let payload = serde_json::to_vec(&entry).unwrap();
    let epoch = writer.node.leader_epoch().unwrap();
    let (_, (result, _)) = writer.propose_payload(entry.command.id, payload, Some(epoch), true).await.unwrap();
    result.unwrap();
    for node in nodes.iter().flatten() {
        node.node.authorize_read(WAIT).await.unwrap();
        assert!(node.machine.engine().unwrap().catalog.lock().unwrap().storage_ref().has_free_pages());
    }

    let stopped = (elected + 1) % nodes.len();
    stop(nodes[stopped].take().unwrap()).await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let mut current = session(writer, "Paginas");
    for bytes in sizes { run(writer, &life, &mut current, &send(bytes)).await; }
    nodes[stopped] = Some(group.start(stopped, group.listen(stopped)).await);

    let mut expected = None;
    for node in nodes.iter().flatten() {
        node.node.authorize_read(WAIT).await.unwrap();
        let engine = node.machine.engine().unwrap();
        let catalog = engine.catalog.lock().unwrap();
        let storage = catalog.storage_ref();
        assert!(storage.page_ownership_conflicts().unwrap().is_empty());
        let rows = storage.scan_rows_with_ids(&catalog.get_table_in_db("Paginas", "dbo", "destino").unwrap().storage_key).unwrap();
        assert_eq!(rows.len(), sizes.len());
        assert_eq!(&rows, expected.get_or_insert_with(|| rows.clone()));
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn espera_vazia_cancelada_nao_propoe_nem_consome_mensagem_posterior() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let writer = nodes[leader(&nodes).await].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut sender = session(writer, "master");
    for sql in ["CREATE DATABASE Espera", "USE Espera", "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino",
        "CREATE SERVICE Origem ON QUEUE dbo.origem", "CREATE SERVICE Destino ON QUEUE dbo.destino ([DEFAULT])"] {
        run(writer, &life, &mut sender, sql).await;
    }
    let mut reader = session(writer, "Espera");
    let reader_life = Arc::new(Uuid::new_v4());
    let (cancel, signal) = watch::channel(false);
    run(writer, &life, &mut sender, "BEGIN TRANSACTION").await;
    let old = sender.cluster_txn_index.unwrap();
    run(writer, &life, &mut sender, "ROLLBACK TRANSACTION").await;
    let waiting = writer.batch_with_cancel(&reader_life, &mut reader, "WAITFOR (RECEIVE TOP (1) message_body FROM dbo.destino)".into(), false, signal);
    let (outcome, ()) = tokio::join!(waiting, async { tokio::time::sleep(Duration::from_millis(450)).await; cancel.send_replace(true); });
    assert!(matches!(outcome, Err(CasError::Sql { number: 0, .. })));
    run(writer, &life, &mut sender, "BEGIN TRANSACTION").await;
    assert_eq!(sender.cluster_txn_index, Some(old + 2));
    run(writer, &life, &mut sender, "ROLLBACK TRANSACTION").await;
    run(writer, &life, &mut sender, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0xAA);").await;
    for node in nodes.iter().flatten() {
        assert_eq!(observe(node, "Espera", "SELECT message_body FROM dbo.destino").await, vec![vec![SqlValue::Bytes(vec![0xAA])]]);
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_com_pagina_ilegivel_para_no_recolhimento_e_se_recupera_igual_aos_outros() {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let elected = leader(&nodes).await;
    let life = Arc::new(Uuid::new_v4());
    let writer = nodes[elected].as_ref().unwrap();
    let mut current = session(writer, "master");
    for sql in ["CREATE DATABASE Paginas", "USE Paginas", "CREATE TABLE dbo.fixa (id int)", "INSERT dbo.fixa VALUES (7)",
        "CREATE QUEUE dbo.origem", "CREATE QUEUE dbo.destino",
        "CREATE SERVICE Origem ON QUEUE dbo.origem", "CREATE SERVICE Destino ON QUEUE dbo.destino ([DEFAULT])"] {
        run(writer, &life, &mut current, sql).await;
    }
    let send = format!("DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE Origem TO SERVICE 'Destino' WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0x{});", "41".repeat(6000));
    for _ in 0..4 { run(writer, &life, &mut current, &send).await; }
    for _ in 0..4 { run(writer, &life, &mut current, "RECEIVE TOP (1) message_body FROM dbo.destino").await; }

    // O nó doente publica antes do estrago uma imagem que já tem os dados: é dela que ele se refaz. A primeira, publicada ao entrar
    // no grupo, não serve: a reabertura reaplicaria o WAL e consertaria a página.
    let sick = (elected + 1) % nodes.len();
    let dir = group.options[sick].dir.parent().unwrap().to_owned();
    let node = nodes[sick].as_ref().unwrap();
    node.node.authorize_read(WAIT).await.unwrap();
    let applied = node.node.status().applied;
    tokio::time::timeout(WAIT, async {
        while node.node.snapshot_index() < applied {
            node.node.request_snapshot().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    let key = node.machine.engine().unwrap().catalog.lock().unwrap().get_table_in_db("Paginas", "dbo", "fixa").unwrap().storage_key.clone();
    stop(nodes[sick].take().unwrap()).await;

    let heap = |path: &Path| -> serde_json::Value {
        let bytes = fs::read(path.join("catalog.json")).unwrap();
        // O formato novo tem dois bytes de marca antes do JSON.
        let start = if bytes[0] == 0xFF { 2 } else { 0 };
        serde_json::from_slice::<serde_json::Value>(&bytes[start..]).unwrap()["tables"].take()
    };
    let pid = heap(&dir)[&key]["pages"][0].as_u64().unwrap();
    {
        use std::io::{Seek, SeekFrom};
        let mut file = fs::OpenOptions::new().read(true).write(true).open(dir.join("casdata.db")).unwrap();
        let offset = SeekFrom::Start(pid * 8192 + 4000);
        let mut byte = [0];
        file.seek(offset).unwrap();
        file.read_exact(&mut byte).unwrap();
        file.seek(offset).unwrap();
        file.write_all(&[!byte[0]]).unwrap();
        file.sync_all().unwrap();
    }
    nodes[sick] = Some(group.start(sick, group.listen(sick)).await);
    let node = nodes[sick].as_ref().unwrap();
    node.node.authorize_read(WAIT).await.unwrap();
    assert_eq!(node.machine.engine().unwrap().catalog.lock().unwrap().storage_ref().unreadable_pages().unwrap(), [pid].into());

    let elected = leader(&nodes).await;
    assert_ne!(elected, sick);
    let writer = nodes[elected].as_ref().unwrap();
    let command = Command { id: Uuid::new_v4(), login: String::new(), principal_id: None, sql: String::new(), seed: DetSeed::fresh(),
        rpc: None, txn: None, agent: None, shard: None };
    let entry = VersionedCommand { command, database: String::new(), broker: Some(cassql_exec::broker_raft::Work::ReclaimPages),
        inspections: Vec::new(), clr: None };
    let epoch = writer.node.leader_epoch().unwrap();
    let (_, (result, _)) = writer.propose_payload(entry.command.id, serde_json::to_vec(&entry).unwrap(), Some(epoch), true).await.unwrap();
    result.unwrap();
    let node = nodes[sick].as_ref().unwrap();
    tokio::time::timeout(WAIT, async {
        while !node.machine.gate.is_poisoned() { tokio::time::sleep(Duration::from_millis(30)).await; }
    }).await.expect("o nó com página ilegível continuou aplicando");
    let mut current = session(writer, "Paginas");
    run(writer, &life, &mut current, "INSERT dbo.fixa VALUES (8)").await;
    assert!(node.node.authorize_read(Duration::from_secs(2)).await.is_err());
    // O encerramento de um consenso que já parou pode devolver erro.
    let _ = Arc::try_unwrap(nodes[sick].take().unwrap().node).ok().unwrap().shutdown().await;

    let machine = group.machine(sick);
    let listener = group.listen(sick);
    listener.set_nonblocking(true).unwrap();
    let recovered = ClusterNode::recover_with_listener(group.options[sick].clone(), machine.clone(),
        tokio::net::TcpListener::from_std(listener).unwrap()).await.unwrap();
    recovered.wait_for_recovery(WAIT).await.unwrap();
    nodes[sick] = Some(Backend { node: Arc::new(recovered), machine, routing: None, sharding: None });

    let mut expected = None;
    for node in nodes.iter().flatten() {
        node.node.authorize_read(WAIT).await.unwrap();
        let engine = node.machine.engine().unwrap();
        let catalog = engine.catalog.lock().unwrap();
        let storage = catalog.storage_ref();
        assert!(storage.unreadable_pages().unwrap().is_empty());
        assert!(storage.page_ownership_conflicts().unwrap().is_empty());
        assert!(storage.has_free_pages());
        let rows: Vec<_> = ["fixa", "origem", "destino"].into_iter().map(|name|
            storage.scan_rows_with_ids(&catalog.get_table_in_db("Paginas", "dbo", name).unwrap().storage_key).unwrap()).collect();
        assert_eq!(rows[0].len(), 2);
        let state = (rows, heap(&engine.data_dir));
        assert_eq!(&state, expected.get_or_insert_with(|| state.clone()));
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

fn trusted(machine: &Machine) -> Vec<Vec<SqlValue>> {
    machine.engine().unwrap().execute_in_session_strict(&mut SessionState::default(), "SELECT hash, create_date, created_by FROM sys.trusted_assemblies").unwrap().typed_rows
}

#[test]
fn imagem_do_checkpoint_leva_a_lista_de_confianca_do_clr() {
    let root = std::env::temp_dir().join(format!("cassql-confianca-{}", Uuid::new_v4()));
    cassql_auth::AuthManager::open_with_sa_password(&root, Some(&cassql_auth::generate_random_sa_password())).unwrap();
    let machine = Machine::for_raft(root.clone(), 16);
    let engine = machine.engine().unwrap();
    engine.ensure_new_format().unwrap();
    engine.execute_in_session_strict(&mut SessionState::default(), &format!("EXEC sys.sp_add_trusted_assembly @hash = 0x{}", "ab".repeat(64))).unwrap();
    drop(engine);
    let image = root.join("imagem.fixture");
    assert!(machine.capture_snapshot(&mut File::create_new(&image).unwrap()).unwrap());

    let mut recovery = machine.stage_recovery(File::open(&image).unwrap(), LeaderEpoch { term: 1, node_id: 1 }).unwrap();
    assert_eq!(trusted(&recovery.replay), trusted(&machine));
    assert_eq!(trusted(&machine).len(), 1);
    assert!(recovery.checkpoint().unwrap().unwrap().files.contains_key("trusted_assemblies.json"));
    let staged = recovery.candidate.path.clone();
    drop(recovery);
    assert!(!staged.exists(), "o candidato descartado deixou a pasta");
    std::fs::remove_dir_all(&root).unwrap();
}

fn clr_probe(root: &Path) -> Vec<u8> {
    use std::process::Command as Process;
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let helper = std::env::current_exe().unwrap().parent().unwrap().join("clr");
    assert!(Process::new("dotnet").current_dir(workspace).args(["publish", "tools/cassql-clr/cassql-clr.csproj", "-c", "Release",
        "--no-self-contained", "-p:UseAppHost=false", "-o"]).arg(&helper).status().unwrap().success());
    #[cfg(windows)]
    assert!(Process::new("icacls").arg(&helper).args(["/grant:r", "*S-1-15-2-1:(OI)(CI)RX", "/T"]).status().unwrap().success());
    let source = root.join("sonda");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("Sonda.csproj"), r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>"#).unwrap();
    fs::write(source.join("Sonda.cs"), "using System; public static class Sonda { public static long HoraAleatoria() => (DateTimeOffset.UtcNow.ToUnixTimeMilliseconds() << 20) | Random.Shared.Next(1, 1 << 20); public static long Girar() { while (true) {} } public static string Enorme() => new string('x', 17 * 1024 * 1024); }").unwrap();
    assert!(Process::new("dotnet").current_dir(&source).args(["build", "Sonda.csproj", "-c", "Release", "-o", "saida"]).status().unwrap().success());
    fs::read(source.join("saida/Sonda.dll")).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requer .NET 10 SDK e isolamento CLR do sistema"]
async fn clr_raft_grava_hora_e_aleatorio_iguais_nos_tres_nos_apos_eleicao() {
    let (group, listeners) = Group::new();
    let image = clr_probe(&group.root);
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let old = leader(&nodes).await;
    let writer = nodes[old].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    for sql in ["CREATE DATABASE Managed".to_owned(), "USE Managed".into(), "CREATE TABLE dbo.valores (valor bigint)".into(),
        "EXEC sp_configure 'clr enabled', 1".into(), "RECONFIGURE".into(),
        format!("CREATE ASSEMBLY Sonda FROM 0x{} WITH PERMISSION_SET = SAFE", hex(&image)),
        format!("EXEC sys.sp_add_trusted_assembly @hash = 0x{}", hex(&cassql_funcs::system_funcs::sha2_512(&image))),
        "CREATE FUNCTION dbo.HoraAleatoria() RETURNS bigint AS EXTERNAL NAME Sonda.[Sonda].HoraAleatoria".into(),
        "INSERT dbo.valores SELECT dbo.HoraAleatoria()".into(), "BEGIN TRANSACTION".into(), "INSERT dbo.valores VALUES (-1)".into()] {
        run(writer, &life, &mut current, &sql).await;
    }
    stop(nodes[old].take().unwrap()).await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let mut current = session(writer, "Managed");
    run(writer, &life, &mut current, "INSERT dbo.valores SELECT dbo.HoraAleatoria()").await;
    let epoch = writer.node.leader_epoch().unwrap();
    let stmt = cassql_sql_parser::parse_sql("SELECT dbo.HoraAleatoria()").unwrap().pop().unwrap();
    let request = cluster_clr::classify(&stmt).unwrap().unwrap();
    let (_, materialized) = writer.prepare_clr(epoch, &current, stmt, request, None).await.unwrap();
    run(writer, &life, &mut current, "EXEC sp_configure 'clr enabled', 0").await;
    run(writer, &life, &mut current, "RECONFIGURE").await;
    let command = Command { id: Uuid::new_v4(), login: "sa".into(), principal_id: current.cluster_principal_id,
        sql: String::new(), seed: DetSeed::fresh(), rpc: None, txn: None, agent: None, shard: None };
    let entry = VersionedCommand { command, database: current.current_db.clone(), broker: None, inspections: Vec::new(), clr: materialized };
    let payload = serde_json::to_vec(&entry).unwrap();
    let (_, (result, _)) = writer.propose_payload(entry.command.id, payload, Some(epoch), true).await.unwrap();
    assert!(matches!(result, Err(CasError::Sql { number: 40510, .. })));
    fresh_via_snapshot(&group, &mut nodes, old, elected).await;
    let writer = nodes[elected].as_ref().unwrap();
    for sql in ["EXEC sp_configure 'clr enabled', 1", "RECONFIGURE", "INSERT dbo.valores SELECT dbo.HoraAleatoria()"] {
        run(writer, &life, &mut current, sql).await;
    }
    let query = "SELECT valor FROM dbo.valores ORDER BY valor";
    let expected = observe(writer, "Managed", query).await;
    assert_eq!(expected.len(), 3);
    assert!(expected.iter().all(|row| matches!(row.as_slice(), [SqlValue::I64(value)] if *value > 0)));
    let trusted = trusted(&writer.machine);
    assert_eq!(trusted.len(), 1);
    for node in nodes.iter().flatten() {
        assert_eq!(observe(node, "Managed", query).await, expected);
        assert_eq!(self::trusted(&node.machine), trusted);
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

pub(super) fn clr_statements(group: &Group) -> Vec<String> {
    let image = clr_probe(&group.root);
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    vec!["CREATE DATABASE Managed".to_owned(), "USE Managed".into(), "EXEC sp_configure 'clr enabled', 1".into(), "RECONFIGURE".into(),
        format!("CREATE ASSEMBLY Sonda FROM 0x{} WITH PERMISSION_SET = SAFE", hex(&image)),
        format!("EXEC sys.sp_add_trusted_assembly @hash = 0x{}", hex(&cassql_funcs::system_funcs::sha2_512(&image))),
        "CREATE FUNCTION dbo.HoraAleatoria() RETURNS bigint AS EXTERNAL NAME Sonda.[Sonda].HoraAleatoria".into(),
        "CREATE FUNCTION dbo.Girar() RETURNS bigint AS EXTERNAL NAME Sonda.[Sonda].Girar".into(),
        "CREATE FUNCTION dbo.Enorme() RETURNS nvarchar(max) AS EXTERNAL NAME Sonda.[Sonda].Enorme".into()]
}

async fn clr_cluster() -> (Group, Vec<Option<Backend>>, usize) {
    let (group, listeners) = Group::new();
    let statements = clr_statements(&group);
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "master");
    for sql in statements { run(writer, &life, &mut current, &sql).await; }
    (group, nodes, elected)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requer .NET 10 SDK e isolamento CLR do sistema"]
async fn clr_raft_cancelamento_interrompe_o_csharp_e_nao_sobra() {
    let (_group, nodes, elected) = clr_cluster().await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "Managed");
    current.session_id = 77;
    assert!(writer.cancelable_batch("SELECT dbo.Girar()"));
    // Sinal já verdadeiro: o C# nem começa.
    let (_cancel, signal) = watch::channel(true);
    let outcome = tokio::time::timeout(Duration::from_secs(5),
        writer.batch_with_cancel(&life, &mut current, "SELECT dbo.Girar()".into(), false, signal)).await.unwrap();
    assert!(matches!(outcome, Err(CasError::Sql { number: 0, .. })), "{outcome:?}");
    run(writer, &life, &mut current, "SELECT dbo.HoraAleatoria()").await;
    let (cancel, signal) = watch::channel(false);
    let call = writer.batch_with_cancel(&life, &mut current, "SELECT dbo.Girar()".into(), false, signal);
    let (outcome, ()) = tokio::time::timeout(WAIT, async { tokio::join!(call, async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        cancel.send_replace(true);
    }) }).await.unwrap();
    assert!(matches!(outcome, Err(CasError::Sql { number: 0, .. })), "{outcome:?}");
    run(writer, &life, &mut current, "SELECT dbo.HoraAleatoria()").await;
    // O pedido marcado no SPID do cliente alcança o C#.
    let call = writer.batch(&life, &mut current, "SELECT dbo.Girar()".into(), false);
    let (outcome, ()) = tokio::time::timeout(WAIT, async { tokio::join!(call, async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        cassql_types::cancel::request(77);
    }) }).await.unwrap();
    assert!(matches!(outcome, Err(CasError::Sql { number: 3617, .. })), "{outcome:?}");
    assert!(!cassql_types::cancel::requested(77));
    run(writer, &life, &mut current, "SELECT dbo.HoraAleatoria()").await;
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requer .NET 10 SDK e isolamento CLR do sistema"]
async fn clr_raft_encerramento_interrompe_o_csharp() {
    let (_group, nodes, elected) = clr_cluster().await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "Managed");
    let call = writer.batch(&life, &mut current, "SELECT dbo.Girar()".into(), false);
    let (outcome, cut) = tokio::time::timeout(WAIT, async { tokio::join!(call, async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        writer.prepare_shutdown(Duration::from_secs(8)).await
    }) }).await.unwrap();
    assert!(matches!(&outcome, Err(CasError::Sql { number: 976, message }) if message.contains("nada foi proposto")), "{outcome:?}");
    drop(cut.unwrap());
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requer .NET 10 SDK e isolamento CLR do sistema"]
async fn clr_raft_destino_recusado_antes_de_rodar() {
    let (_group, nodes, elected) = clr_cluster().await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "Managed");
    for sql in ["CREATE QUEUE dbo.fila",
        "CREATE TABLE dbo.razao (valor bigint, nome nvarchar(20)) WITH (LEDGER = ON)",
        "INSERT dbo.razao (valor) SELECT dbo.HoraAleatoria()"] {
        run(writer, &life, &mut current, sql).await;
    }
    // `Girar` nunca termina: a recusa só chega se o destino for conferido antes.
    for (sql, expected) in [("INSERT dbo.fila SELECT dbo.Girar()", 40510), ("INSERT dbo.ausente SELECT dbo.Girar()", 208)] {
        let outcome = tokio::time::timeout(WAIT, writer.batch(&life, &mut current, sql.into(), false)).await.unwrap();
        assert!(matches!(outcome, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {outcome:?}");
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requer .NET 10 SDK e isolamento CLR do sistema"]
async fn clr_raft_resultado_grande_demais_tem_mensagem_propria() {
    let (_group, nodes, elected) = clr_cluster().await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut current = session(writer, "Managed");
    let outcome = writer.batch(&life, &mut current, "SELECT dbo.Enorme()".into(), false).await.map(|_| ());
    assert!(matches!(&outcome, Err(CasError::Sql { number: 40510, message }) if message.contains("resultado do C#")), "{outcome:?}");
    for node in nodes.into_iter().flatten() { stop(node).await; }
}
