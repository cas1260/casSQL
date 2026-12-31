use super::cluster_resources_tests::{fresh_via_snapshot, leader, run, session, stop, Group};
use super::*;

#[test]
fn gravacoes_raft_nao_regravam_indice_ate_checkpoint() {
    let (group, _listeners) = Group::new();
    let machine = group.machine(0);
    let engine = machine.engine().unwrap();
    let mut session = SessionState::default();
    let seed = DetSeed::fresh();
    let indexes = engine.data_dir.join("indexes.json");
    let dirty = engine.data_dir.join("indexes.dirty");
    det::raft_sql_v3_scope(1, || det::scope(seed, || {
        engine.catalog.lock().unwrap().storage().enable_raft_sql_v3().unwrap();
        machine.execute(&mut session, "CREATE TABLE fluxo (id int PRIMARY KEY)", None, ExecutionMode::Continue(None)).unwrap();
    }));
    assert!(checkpoint_snapshot(&engine).unwrap());
    let original = fs::read(&indexes).unwrap();
    for index in 2..=4 {
        det::raft_sql_v3_scope(index, || det::scope(seed, || {
            machine.execute(&mut session, &format!("INSERT fluxo VALUES ({index})"), None, ExecutionMode::Continue(None)).unwrap();
        }));
        assert_eq!(fs::read(&indexes).unwrap(), original);
        assert!(dirty.is_file());
    }
    assert!(checkpoint_snapshot(&engine).unwrap());
    assert_ne!(fs::read(&indexes).unwrap(), original);
    assert!(!dirty.exists());
}

#[test]
fn lote_de_metadados_do_smo_e_somente_leitura() {
    let sql = "DECLARE @edition sysname; SET @edition=CAST(SERVERPROPERTY(N'Edition') AS sysname); \
        SELECT @edition AS Edition, CONVERT(sysname, SERVERPROPERTY(N'Collation')) AS Collation; \
        SELECT host_platform FROM sys.dm_os_host_info; \
        IF @edition=N'SQL Azure' SELECT 'TCP' AS ConnectionProtocol ELSE \
        EXEC ('SELECT CONVERT(nvarchar(40), CONNECTIONPROPERTY(''net_transport'')) AS ConnectionProtocol');";
    assert!(local_batch(sql).is_some());
    assert!(local_batch("IF 1=1 EXEC ('DELETE dbo.t')").is_none());
    assert!(local_batch("IF 1=1 EXEC ('SELECT NEXT VALUE FOR dbo.seq')").is_none());
    assert!(local_batch("IF 1=1 EXEC ('SELECT dbo.efeito()')").is_none());
}

type Rows = Vec<(cassql_storage::RowId, Vec<SqlValue>)>;
type Indexes = Vec<(cassql_storage::IndexMeta, Vec<(Vec<u8>, cassql_storage::RowId)>)>;

#[derive(Debug, PartialEq)]
pub(super) struct TableImage {
    pub(super) metadata: cassql_catalog::TableMeta,
    rows: Rows,
    pub(super) indexes: Indexes,
}

fn image(node: &Backend, database: &str) -> (serde_json::Value, Vec<TableImage>) {
    let engine = node.machine.engine().unwrap();
    let catalog = engine.catalog.lock().unwrap();
    let storage = catalog.storage_ref();
    let database_meta = serde_json::to_value(catalog.get_database(database).unwrap()).unwrap();
    let tables = catalog.list_tables_in_db(database, None).into_iter().map(|metadata| {
        let rows = storage.scan_rows_with_ids(&metadata.storage_key).unwrap().into_iter()
            .map(|(id, bytes)| (id, serde_json::from_slice(&bytes).unwrap())).collect();
        let mut indexes: Vec<_> = storage.list_table_indexes(&metadata.storage_key).into_iter().map(|index| {
            let mut entries = Vec::new();
            storage.get_index(&index.name).unwrap().for_each(&mut |key, id| entries.push((key.to_vec(), id)));
            (index, entries)
        }).collect();
        indexes.sort_by(|(left, _), (right, _)| left.name.cmp(&right.name));
        TableImage { metadata, rows, indexes }
    }).collect();
    (database_meta, tables)
}

pub(super) async fn compare(nodes: &[Option<Backend>], writer: usize, database: &str) -> Vec<TableImage> {
    let expected = image(nodes[writer].as_ref().unwrap(), database);
    for node in nodes.iter().flatten() {
        node.node.authorize_read(Duration::from_secs(10)).await.unwrap();
        let actual = image(node, database);
        assert_eq!(expected.1, actual.1);
        if database != "master" { assert_eq!(expected.0, actual.0); }
    }
    expected.1
}

/// Igualdade lógica: no V4 a mesma linha pode ocupar outro lugar no heap do líder. Cada índice vivo é conferido com o heap do próprio nó.
pub(super) async fn compare_v4(nodes: &[Option<Backend>], writer: usize, database: &str) -> Vec<(String, Vec<Vec<SqlValue>>)> {
    let logical = |node: &Backend| {
        let (meta, tables) = image(node, database);
        let engine = node.machine.engine().unwrap();
        let catalog = engine.catalog.lock().unwrap();
        let tables: Vec<_> = tables.into_iter().map(|table| {
            if table.metadata.indexes.iter().all(|index| index.filter_expr.is_none()) {
                validate_checkpoint_indexes(catalog.storage_ref(), &table.metadata).unwrap_or_else(|error| panic!("índice de {}: {error}", table.metadata.name));
            }
            let mut rows: Vec<_> = table.rows.into_iter().map(|(_, row)| row).collect();
            rows.sort_by_key(|row| serde_json::to_string(row).unwrap());
            (table.metadata, rows)
        }).collect();
        (meta, tables)
    };
    let expected = logical(nodes[writer].as_ref().unwrap());
    for node in nodes.iter().flatten() {
        node.node.authorize_read(Duration::from_secs(10)).await.unwrap();
        let actual = logical(node);
        assert_eq!(expected.1, actual.1);
        if database != "master" { assert_eq!(expected.0, actual.0); }
    }
    expected.1.into_iter().map(|(metadata, rows)| (metadata.name, rows)).collect()
}

async fn start_group() -> (Group, Vec<Option<Backend>>) {
    let (group, listeners) = Group::new();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    (group, nodes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conversao_e_create_table_aceitam_as_mesmas_definicoes() {
    let (group, nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut client = session(writer, "master");
    let root = group.options(0).dir.parent().unwrap().parent().unwrap().join("origens");
    let password = cassql_auth::generate_random_sa_password();
    let wide = format!("CREATE TABLE largas ({})", (0..1025).map(|i| format!("c{i} int")).collect::<Vec<_>>().join(","));
    let parent = "CREATE TABLE pai_base (id int NOT NULL PRIMARY KEY, texto varchar(30) NOT NULL UNIQUE, valor DECIMAL(8,0) NOT NULL UNIQUE)";
    let composite = "CREATE TABLE pai_composto (a int NOT NULL, b int NOT NULL, PRIMARY KEY(a,b))";
    for sql in [parent, composite] { run(writer, &life, &mut client, sql).await; }
    for (i, (sql, expected)) in [
        ("CREATE TABLE ok (id numeric(10,0) IDENTITY(1,1) PRIMARY KEY, a float, b real, pai int REFERENCES pai_base(id), v decimal(8,2) DEFAULT ((0)), CHECK (([v]>=(0))))", true),
        ("CREATE TABLE relogio (v datetime NOT NULL CHECK (v < GETDATE()))", false),
        ("CREATE TABLE guid (v uniqueidentifier NOT NULL CHECK (v <> NEWID()))", false),
        ("CREATE TABLE auto_ref (id int PRIMARY KEY, pai int REFERENCES auto_ref(id))", false),
        ("CREATE TABLE fk_texto (v varchar(30) REFERENCES pai_base(texto))", false),
        ("CREATE TABLE fk_decimal (v decimal(8,0) REFERENCES pai_base(valor))", false),
        ("CREATE TABLE fk_tipo (v bigint REFERENCES pai_base(id))", false),
        ("CREATE TABLE fk_composta (a int, b int, FOREIGN KEY(a,b) REFERENCES pai_composto)", false),
        ("CREATE TABLE chave_max (v varchar(max) UNIQUE)", false),
        ("CREATE TABLE dupla (a int NOT NULL PRIMARY KEY CLUSTERED, b int NOT NULL UNIQUE CLUSTERED)", false),
        ("CREATE TABLE collate_local (v varchar(20) COLLATE Latin1_General_BIN2)", false),
        (&wide, false),
    ].into_iter().enumerate() {
        let source = root.join(i.to_string());
        super::tests::conversion_fixture(&source, &password, &[parent, composite]);
        let engine = Engine::open(source.clone()).unwrap();
        let mut standalone = engine.new_session();
        let created = engine.execute_in_session_strict(&mut standalone, sql).is_ok();
        super::super::flush_engine_on_shutdown(&engine).unwrap();
        drop(engine);
        let mut origin = ConversionSource::open(&source).unwrap();
        let copy = root.join(format!("copia-{i}"));
        create_conversion_dir(&copy).unwrap();
        let copy = ConversionProbe(copy);
        origin.copy(&copy.0).unwrap();
        let inspected = inspect_conversion_copy(&copy.0, 16, &mut origin.issues).unwrap();
        let converted = created && inspected.is_some() && origin.issues.is_empty();
        let ddl = writer.batch(&life, &mut client, sql.into(), false).await;
        assert_eq!(ddl.is_ok(), expected, "DDL: {sql}: {ddl:?}");
        assert_eq!(converted, expected, "Conversão: {sql}: {:?}", origin.issues);
        drop((inspected, copy, origin));
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
    fs::remove_dir_all(root).unwrap();
}

/// O líder lembra até onde cada seguidor chegou, e o OpenRaft não aceita que um nó volte vazio com o mesmo ID. Reabrir o líder
/// apaga essa lembrança. Devolve o líder novo.
async fn restart_leader(group: &Group, nodes: &mut [Option<Backend>], old: usize) -> usize {
    stop(nodes[old].take().unwrap()).await;
    nodes[old] = Some(group.start(old, group.listen(old)).await);
    leader(nodes).await
}

struct SqlV2Only(Arc<Machine>);

impl Applier for SqlV2Only {
    fn apply(&self, index: u64, payload: &[u8]) { self.0.apply(index, payload); }
    fn apply_committed(&self, index: u64, epoch: LeaderEpoch, payload: Option<&[u8]>) { self.0.apply_committed(index, epoch, payload); }
    fn supports_sql_v2(&self) -> bool { true }
    fn sql_v2_enabled(&self) -> bool { self.0.sql_v2_enabled() }
    fn apply_sql_v2(&self, index: u64, epoch: LeaderEpoch, payload: &[u8]) { self.0.apply_sql_v2(index, epoch, payload); }
    fn snapshots_enabled(&self) -> bool { true }
    fn capture_snapshot(&self, output: &mut dyn Write) -> std::io::Result<bool> { self.0.capture_snapshot(output) }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn membro_sql_v2_impede_nova_entrada_ate_atualizar() {
    let (group, mut listeners) = Group::new();
    let legacy_listener = listeners.pop().unwrap();
    let mut nodes = Vec::new();
    for (index, listener) in listeners.into_iter().enumerate() { nodes.push(Some(group.start(index, listener).await)); }
    let elected = leader(&nodes).await;
    let legacy = group.start_applier(2, legacy_listener, Arc::new(SqlV2Only(group.machine(2)))).await;
    legacy.authorize_read(Duration::from_secs(10)).await.unwrap();
    let writer = nodes[elected].as_ref().unwrap();
    let mut client = session(writer, "master");
    let life = Arc::new(Uuid::new_v4());
    run(writer, &life, &mut client, "CREATE DATABASE dados").await;
    for sql in ["USE dados", "CREATE TABLE legado (id int)", "BEGIN TRANSACTION", "INSERT legado VALUES (1)",
        "UPDATE legado SET id=2", "DELETE FROM legado WHERE id=2", "COMMIT", "DROP TABLE legado", "USE master"] {
        run(writer, &life, &mut client, sql).await;
    }
    for sql in ["DROP DATABASE dados", "CREATE TABLE itens (id int PRIMARY KEY, nome varchar(12))"] {
        assert!(matches!(writer.batch(&life, &mut client, sql.into(), false).await,
            Err(CasError::Sql { number: 40510, message }) if message.contains("V3")));
    }
    assert!(!writer.machine.sql_v3_enabled());
    legacy.shutdown().await.unwrap();
    nodes.push(Some(group.start(2, group.listen(2)).await));
    nodes[2].as_ref().unwrap().node.authorize_read(Duration::from_secs(10)).await.unwrap();
    // A saída do nó antigo pode ter provocado outra eleição.
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    run(writer, &life, &mut client, "CREATE TABLE itens (id int PRIMARY KEY, nome varchar(12))").await;
    run(writer, &life, &mut client, "DROP DATABASE dados").await;
    compare(&nodes, elected, "master").await;
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn erros_de_tabela_desfazem_a_instrucao_nos_tres_nos() {
    let (_group, nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut client = session(writer, "master");
    for sql in ["CREATE DATABASE erros", "USE erros", "CREATE TABLE pai (id int PRIMARY KEY)",
        "CREATE TABLE filha (id int PRIMARY KEY, pai int REFERENCES pai(id), n int CHECK (n > 0), tag varchar(12) UNIQUE)",
        "CREATE TABLE chave_longa (tag varchar(8000) UNIQUE)", "CREATE TABLE lob (id int, texto varchar(max))",
        "INSERT pai VALUES (1)", "INSERT filha VALUES (1, 1, 1, 'A')"] {
        run(writer, &life, &mut client, sql).await;
    }
    let before = compare(&nodes, elected, "erros").await;
    run(writer, &life, &mut client, "BEGIN TRANSACTION").await;
    for (sql, number) in [
        ("INSERT filha VALUES (2, 1, 5, 'ok'), (1, 1, 1, 'PK')", 2627),
        ("INSERT filha VALUES (3, 1, 1, 'A')", 2627),
        ("INSERT filha VALUES (3, 1, 1, 'ok'), (4, 99, 1, 'FK')", 547),
        ("INSERT filha VALUES (3, 1, 1, 'ok'), (4, 1, -1, 'CHECK')", 547),
        ("INSERT filha VALUES (3, 1, 1, 'ok'), (4, 1, 'x', 'conversao')", 245),
        ("INSERT filha VALUES (3, 1, 1, 'ok'), (4, 1, 2147483648, 'estouro')", 8115),
        ("INSERT filha VALUES (3, 1, 1, 'texto comprido demais')", 2628),
        ("DELETE FROM pai WHERE id=1", 547),
    ] {
        let result = writer.batch(&life, &mut client, sql.into(), false).await;
        assert_eq!(result.as_ref().err().map(|e| cassql_exec::classify_error(e).0), Some(number), "{sql}: {result:?}");
        let after = compare(&nodes, elected, "erros").await;
        for (after, before) in after.iter().zip(&before) {
            assert_eq!(after.metadata, before.metadata);
            assert_eq!(after.rows.iter().map(|(_, row)| row).collect::<Vec<_>>(), before.rows.iter().map(|(_, row)| row).collect::<Vec<_>>());
            assert_eq!(after.indexes, before.indexes);
        }
    }
    run(writer, &life, &mut client, "INSERT filha VALUES (2, 1, 9, 'ok')").await;
    let mut outsider = session(writer, "erros");
    let read = "SELECT COUNT(*) FROM filha";
    let own = run(writer, &life, &mut client, read).await.typed_rows;
    let seen = run(writer, &Arc::new(Uuid::new_v4()), &mut outsider, read).await.typed_rows;
    assert_ne!(own, seen);
    run(writer, &life, &mut client, "ROLLBACK TRANSACTION").await;
    let after = compare(&nodes, elected, "erros").await;
    assert_eq!(after[1].rows.len(), 1);
    assert_eq!(after[1].rows[0].1, before[1].rows[0].1);
    let key = format!("INSERT chave_longa VALUES ('{}')", "x".repeat(1800));
    assert!(matches!(writer.batch(&life, &mut client, key, false).await, Err(CasError::Sql { number: 1946, .. })));
    let large = format!("INSERT lob VALUES (1, '{}')", "y".repeat(12000));
    run(writer, &life, &mut client, &large).await;
    let lob = compare(&nodes, elected, "erros").await.into_iter().find(|table| table.metadata.name == "lob").unwrap();
    assert_eq!(lob.rows[0].1[1], SqlValue::String("y".repeat(12000)));
    for _ in 0..6 { run(writer, &life, &mut client, "UPDATE lob SET texto=texto+texto WHERE id=1").await; }
    let update = writer.batch(&life, &mut client, "UPDATE lob SET texto=texto+texto WHERE id=1".into(), false).await;
    assert!(matches!(update, Err(CasError::Sql { number: 1701, .. })));
    let lob = compare(&nodes, elected, "erros").await.into_iter().find(|table| table.metadata.name == "lob").unwrap();
    assert_eq!(lob.rows[0].1[1], SqlValue::String("y".repeat(768000)));
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leitura_e_banco_de_usuario_reavaliam_permissoes() {
    let (_group, nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let reader_life = Arc::new(Uuid::new_v4());
    let mut admin = session(writer, "master");
    let password = cassql_auth::generate_random_sa_password();
    run(writer, &life, &mut admin, "CREATE DATABASE relatorio").await;
    let create_login = format!("CREATE LOGIN leitor WITH PASSWORD='{}', DEFAULT_DATABASE=relatorio", password.replace('\'', "''"));
    writer.batch(&life, &mut admin, create_login, false).await.unwrap();
    for sql in ["USE relatorio", "CREATE USER leitor FOR LOGIN leitor", "CREATE TABLE amostra (id int)", "INSERT amostra VALUES (4)",
        "GRANT SELECT ON dbo.amostra TO leitor"] {
        run(writer, &life, &mut admin, sql).await;
    }
    let mut readers = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        let node = node.as_ref().unwrap();
        let login = node.login("leitor", &password).await.unwrap();
        assert_eq!(login.default_database, "relatorio");
        let mut client = SessionState { login_name: login.login_name, cluster_principal_id: Some(login.principal_id), ..Default::default() };
        node.open_database(&mut client, &login.default_database).await.unwrap();
        let local = "SET NOCOUNT ON; DECLARE @n int = 1; WITH c AS (SELECT id FROM amostra WITH (NOLOCK)) SELECT TOP(@n) c.id, COUNT(*) AS n FROM c CROSS APPLY (SELECT c.id AS x) a GROUP BY c.id";
        let results = node.batch(&reader_life, &mut client, local.into(), index != elected).await.unwrap();
        assert_eq!(results.typed_rows[0][0], SqlValue::I32(4));
        assert!(client.nocount);
        let rpc = ClusterRpc { sql: "SELECT id FROM amostra WHERE id = @id".into(), declarations: "@id int".into(),
            args: vec![("@id".into(), cassql_types::SqlType::Int, SqlValue::I32(4))] };
        node.prepare(&rpc.sql, &rpc.declarations, index != elected).unwrap();
        assert_eq!(node.rpc(&reader_life, &mut client, rpc, index != elected).await.unwrap().typed_rows.len(), 1);
        for sql in ["SELECT 1 INTO outra", "SELECT (SELECT NEXT VALUE FOR dbo.seq)", "SELECT * FROM OPENQUERY(s, 'SELECT 1')", "EXEC sp_getapplock @Resource='x'"] {
            assert!(node.batch(&reader_life, &mut client, sql.into(), index != elected).await.is_err(), "{sql}");
        }
        readers.push(client);
    }
    run(writer, &life, &mut admin, "REVOKE SELECT ON dbo.amostra FROM leitor").await;
    for (index, client) in readers.iter_mut().enumerate() {
        let node = nodes[index].as_ref().unwrap();
        assert!(matches!(node.batch(&reader_life, client, "SELECT id FROM amostra".into(), index != elected).await, Err(CasError::Sql { number: 229 | 230, .. }) | Err(CasError::Permission(_))));
    }
    run(writer, &life, &mut admin, "BEGIN TRANSACTION").await;
    let mut another = session(writer, "master");
    assert!(matches!(writer.batch(&reader_life, &mut another, "DROP DATABASE relatorio".into(), false).await, Err(CasError::Sql { number: 3702, .. })));
    run(writer, &life, &mut admin, "ROLLBACK TRANSACTION").await;
    run(writer, &reader_life, &mut another, "ALTER DATABASE relatorio SET READ_ONLY").await;
    assert!(matches!(writer.batch(&life, &mut admin, "INSERT amostra VALUES (5)".into(), false).await, Err(CasError::Sql { number: 3906, .. })));
    run(writer, &reader_life, &mut another, "DROP DATABASE relatorio").await;
    for node in nodes.iter().flatten() {
        node.node.authorize_read(Duration::from_secs(10)).await.unwrap();
        assert!(!node.machine.engine().unwrap().catalog.lock().unwrap().database_exists("relatorio"));
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

async fn row(writer: &Backend, life: &Arc<Uuid>, client: &mut SessionState, n: u64) {
    let sql = format!("INSERT contas (tag, valor, moeda, bloco, data, hora, instante, zona) \
        VALUES (N'João {n}', -12.35, 14.1234, 0xCAFE, '2026-12-29', '12:34:56.123', '2026-12-29T12:34:56.123', '2026-12-29T12:34:56.123+02:00')");
    run(writer, life, client, &sql).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tabela_no_processo_filho() {
    let Some(path) = std::env::var_os("CASSQL_TEST_TABELA_OPTION") else { return; };
    let fixture = File::open(path).unwrap();
    let mut fixture = std::io::BufReader::new(fixture);
    let (node_id, peers, dir): (u64, Vec<(u64, String)>, PathBuf) = serde_json::from_reader(&mut fixture).unwrap();
    let mut secret = Vec::new();
    std::io::stdin().read_to_end(&mut secret).unwrap();
    let peers: Vec<_> = peers.into_iter().map(|(id, raft_addr)| PeerAddr { id, raft_addr }).collect();
    let listen = peers.iter().find(|peer| peer.id == node_id).unwrap().raft_addr.clone();
    let root = dir.parent().unwrap().to_owned();
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap();
    let machine = Arc::new(Machine::for_raft(root.clone(), 16));
    let opts = ClusterOptions { node_id, listen, peers, dir, secret, heartbeat_ms: 250, election_min_ms: 1500, election_max_ms: 3000 };
    let node = ClusterNode::start_with_listener(opts, machine, listener).await.unwrap();
    node.authorize_read(Duration::from_secs(20)).await.unwrap();
    File::create(root.join("acompanhou.fixture")).unwrap();
    let pending = root.join("transacao.fixture");
    while !pending.is_file() { tokio::time::sleep(Duration::from_millis(30)).await; }
    node.authorize_read(Duration::from_secs(20)).await.unwrap();
    File::create(root.join("aplicou.fixture")).unwrap();
    std::future::pending::<()>().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_no_processo_filho() {
    let Some(path) = std::env::var_os("CASSQL_TEST_BOOTSTRAP_OPTIONS") else { return; };
    let (node_id, peers, dir): (u64, Vec<(u64, String)>, PathBuf) = serde_json::from_reader(File::open(path).unwrap()).unwrap();
    let mut secret = Vec::new();
    std::io::stdin().read_to_end(&mut secret).unwrap();
    let listen = peers.iter().find(|(id, _)| *id == node_id).unwrap().1.clone();
    let peers = peers.into_iter().map(|(id, raft_addr)| PeerAddr { id, raft_addr }).collect();
    let root = dir.parent().unwrap().to_owned();
    let machine = Arc::new(Machine::for_raft(root.clone(), 16));
    let listener = tokio::net::TcpListener::bind(&listen).await.unwrap();
    let options = ClusterOptions { node_id, listen, peers, dir, secret, heartbeat_ms: 250, election_min_ms: 1500, election_max_ms: 3000 };
    let node = ClusterNode::start_with_listener(options, machine.clone(), listener).await.unwrap();
    while node.snapshot_index().is_none() { tokio::time::sleep(Duration::from_millis(20)).await; }
    File::create(root.join("imagem.fixture")).unwrap();
    loop {
        if node.authorize_read(Duration::from_secs(1)).await.is_ok() {
            let engine = machine.engine().unwrap();
            let catalog = engine.catalog.lock().unwrap();
            if catalog.get_table_in_db("master", "dbo", "inicio").is_some_and(|table|
                !catalog.storage_ref().scan_rows(&table.storage_key).unwrap().is_empty()) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    File::create(root.join("primeira.fixture")).unwrap();
    std::future::pending::<()>().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seguidor_reabre_apos_queda_no_primeiro_lote() {
    reopen_bootstrap_followers(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dois_seguidores_reabrem_e_restabelecem_o_quorum() {
    reopen_bootstrap_followers(2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_vazio_com_mesmo_id_e_denunciado_sem_prejudicar_o_quorum() {
    let (group, mut nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let victim = (0..3).find(|&index| index != elected).unwrap();
    let survivor = (0..3).find(|&index| index != elected && index != victim).unwrap();
    let options = group.options(victim);
    let replica = |nodes: &[Option<Backend>]| {
        nodes[elected].as_ref().unwrap().node.status().members.into_iter().find(|member| member.id == options.node_id).unwrap()
    };
    let life = Arc::new(Uuid::new_v4());
    let mut client = session(nodes[elected].as_ref().unwrap(), "master");
    run(nodes[elected].as_ref().unwrap(), &life, &mut client, "CREATE TABLE inicio (id INT NOT NULL)").await;
    compare(&nodes, elected, "master").await;
    assert_eq!(replica(&nodes).log_lost, None);
    stop(nodes[victim].take().unwrap()).await;
    run(nodes[elected].as_ref().unwrap(), &life, &mut client, "INSERT inicio VALUES (1)").await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while replica(&nodes).connected != Some(false) { tokio::time::sleep(Duration::from_millis(50)).await; }
    }).await.unwrap();
    assert_eq!(replica(&nodes).log_lost, None, "seguidor desligado");

    nodes[victim] = Some(group.start(victim, group.listen(victim)).await);
    compare(&nodes, elected, "master").await;
    assert_eq!(replica(&nodes).log_lost, None, "seguidor atrasado que alcançou o grupo");
    stop(nodes[victim].take().unwrap()).await;
    let folder = options.dir.parent().unwrap();
    super::cluster_resources_tests::retire(folder, "anterior").await;
    nodes[victim] = Some(group.start(victim, group.listen(victim)).await);
    tokio::time::timeout(Duration::from_secs(15), async {
        while replica(&nodes).log_lost != Some(true) { tokio::time::sleep(Duration::from_millis(30)).await; }
    }).await.unwrap();
    let writer = nodes[elected].as_ref().unwrap();
    run(writer, &life, &mut client, "INSERT inicio VALUES (2)").await;
    assert_eq!(run(writer, &life, &mut client, "SELECT COUNT(*) FROM inicio").await.typed_rows[0][0].to_i64().unwrap(), 2);
    let empty = nodes[victim].as_ref().unwrap();
    assert_eq!(empty.node.status().applied, None);
    assert_eq!(fs::metadata(options.dir.join("log.raft")).unwrap().len(), 0);
    stop(nodes[elected].take().unwrap()).await;
    // Mais que o dobro do maior prazo de eleição do grupo.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(!nodes[victim].as_ref().unwrap().node.is_leader());
    assert!(!nodes[survivor].as_ref().unwrap().node.is_leader(), "nó vazio não pode emprestar voto para novo quórum");
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn primeira_imagem_adiada_por_transacao_sai_depois_do_commit() {
    let (group, listeners) = Group::new();
    let machine = group.machine(0);
    let engine = machine.engine().unwrap();
    // Transação SQL aberta antes da filiação aplicada, sem disputar com a primeira tentativa.
    let mut local = engine.new_session();
    engine.execute_in_session_strict(&mut local, "BEGIN TRANSACTION").unwrap();
    let mut nodes = Vec::new();
    for (i, listener) in listeners.into_iter().enumerate() {
        let applier = if i == 0 { machine.clone() } else { group.machine(i) };
        let node = group.start_applier(i, listener, applier.clone()).await;
        nodes.push(Some(Backend { node: Arc::new(node), machine: applier, routing: None, sharding: None }));
    }
    leader(&nodes).await;
    let first = &nodes[0].as_ref().unwrap().node;
    first.authorize_read(Duration::from_secs(10)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(first.snapshot_index().is_none());
    engine.execute_in_session_strict(&mut local, "COMMIT").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while first.snapshot_index().is_none() { tokio::time::sleep(Duration::from_millis(20)).await; }
    }).await.unwrap();
    drop((engine, machine));
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

async fn reopen_bootstrap_followers(kill_count: usize) {
    let (group, mut listeners) = Group::new();
    let mut nodes = vec![Some(group.start(0, listeners.remove(0)).await), None, None];
    let mut children = Vec::new();
    for (offset, listener) in listeners.into_iter().enumerate() {
        let index = offset + 1;
        if index > kill_count { nodes[index] = Some(group.start(index, listener).await); continue; }
        let options = group.options(index);
        drop(group.machine(index));
        let path = options.dir.parent().unwrap().join("bootstrap.fixture");
        let peers: Vec<_> = options.peers.iter().map(|peer| (peer.id, &peer.raft_addr)).collect();
        serde_json::to_writer(File::create_new(&path).unwrap(), &(options.node_id, peers, &options.dir)).unwrap();
        drop(listener);
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cluster::cluster_tables_tests::bootstrap_no_processo_filho"])
            .env("CASSQL_TEST_BOOTSTRAP_OPTIONS", path).stdin(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut child.stdin.take().unwrap(), &options.secret).await.unwrap();
        children.push((index, child));
    }
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut client = session(writer, "master");
    run(writer, &life, &mut client, "CREATE TABLE inicio (id INT NOT NULL)").await;
    for (index, _) in &children {
        let ready = group.options(*index).dir.parent().unwrap().join("imagem.fixture");
        tokio::time::timeout(Duration::from_secs(25), async {
            while !ready.is_file() { tokio::time::sleep(Duration::from_millis(20)).await; }
        }).await.unwrap();
    }
    run(writer, &life, &mut client, "INSERT inicio VALUES (1)").await;
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            let mut ready = true;
            for (index, child) in &mut children {
                assert!(child.try_wait().unwrap().is_none());
                ready &= group.options(*index).dir.parent().unwrap().join("primeira.fixture").is_file();
            }
            if ready { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    for (_, child) in &mut children { child.start_kill().unwrap(); }
    for (_, child) in &mut children { child.wait().await.unwrap(); }
    for (index, _) in children {
        let options = group.options(index).clone();
        let machine = group.machine(index);
        let listener = tokio::net::TcpListener::bind(&options.listen).await.unwrap();
        let node = ClusterNode::recover_with_listener(options, machine.clone(), listener).await.unwrap();
        nodes[index] = Some(Backend { node: Arc::new(node), machine, routing: None, sharding: None });
    }
    let elected = leader(&nodes).await;
    assert_eq!(compare(&nodes, elected, "master").await[0].rows[0].1, [SqlValue::I32(1)]);
    let writer = nodes[elected].as_ref().unwrap();
    run(writer, &life, &mut session(writer, "master"), "INSERT inicio VALUES (2)").await;
    assert_eq!(compare(&nodes, elected, "master").await[0].rows.len(), 2);
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identidade_e_indices_sobrevivem_a_queda_de_processo() {
    let (group, mut nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let follower = (0..nodes.len()).find(|&index| index != elected).unwrap();
    let life = Arc::new(Uuid::new_v4());
    let writer = nodes[elected].as_ref().unwrap();
    let mut client = session(writer, "master");
    for sql in ["CREATE DATABASE recuperacao", "USE recuperacao",
        "CREATE TABLE contagem (id int IDENTITY(2, 5) PRIMARY KEY, nota varchar(12) UNIQUE)", "INSERT contagem VALUES ('um')"] {
        run(writer, &life, &mut client, sql).await;
    }
    compare(&nodes, elected, "recuperacao").await;
    let options = group.options(follower);
    let mut bytes = Vec::new();
    assert!(nodes[follower].as_ref().unwrap().machine.capture_snapshot(&mut bytes).unwrap());
    assert!(bytes.starts_with(ENGINE_IMAGE_HEADER_V2));
    nodes[follower].as_ref().unwrap().node.request_snapshot().await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let complete = fs::read_dir(&options.dir).unwrap().filter_map(Result::ok).filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| name.starts_with("snapshot-") && name.ends_with(".raft"))
            }).any(|entry| entry.metadata().is_ok_and(|meta| meta.len() >= bytes.len() as u64));
            if complete { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    // O processo filho recebe o segredo pelo pipe; o fixture guarda só caminhos e endereços.
    stop(nodes[follower].take().unwrap()).await;
    let path = options.dir.parent().unwrap().join("processo.fixture");
    let signal = path.with_file_name("acompanhou.fixture");
    let peers: Vec<_> = options.peers.iter().map(|peer| (peer.id, &peer.raft_addr)).collect();
    serde_json::to_writer(File::create_new(&path).unwrap(), &(options.node_id, peers, &options.dir)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cluster::cluster_tables_tests::tabela_no_processo_filho"])
        .env("CASSQL_TEST_TABELA_OPTION", &path).stdin(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut child.stdin.take().unwrap(), &options.secret).await.unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        while !signal.is_file() {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await.unwrap();
    let writer = nodes[elected].as_ref().unwrap();
    run(writer, &life, &mut client, "BEGIN TRANSACTION").await;
    run(writer, &life, &mut client, "INSERT contagem VALUES ('desfeito')").await;
    File::create(path.with_file_name("transacao.fixture")).unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        while !path.with_file_name("aplicou.fixture").is_file() {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await.unwrap();
    child.kill().await.unwrap();
    fs::remove_file(path).unwrap();
    run(writer, &life, &mut client, "ROLLBACK TRANSACTION").await;
    run(writer, &life, &mut client, "INSERT contagem VALUES ('dois')").await;
    let machine = group.machine(follower);
    let listener = tokio::net::TcpListener::bind(&options.listen).await.unwrap();
    let options = options.clone();
    let node = ClusterNode::recover_with_listener(options, machine.clone(), listener).await.unwrap();
    nodes[follower] = Some(Backend { node: Arc::new(node), machine, routing: None, sharding: None });
    let tables = compare(&nodes, elected, "recuperacao").await;
    assert_eq!(tables[0].rows.len(), 2);
    assert_eq!(tables[0].metadata.columns[0].identity_current, 12);
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tipos_indices_identidade_e_copia_preservam_o_conteudo() {
    let (group, mut nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let life = Arc::new(Uuid::new_v4());
    let writer = nodes[elected].as_ref().unwrap();
    let mut client = session(writer, "master");
    for sql in ["CREATE DATABASE carga", "USE carga",
        "CREATE TABLE contas (id int IDENTITY(10, 3) PRIMARY KEY, tag nvarchar(32) NOT NULL UNIQUE, valor decimal(10,2), moeda money, bloco varbinary(8), data date, hora time(3), instante datetime2(3), zona datetimeoffset(3), criado datetime2(7) DEFAULT SYSUTCDATETIME())",
        "CREATE TABLE aproximados (a float(53), b real)", "INSERT aproximados VALUES (0.125, -0.25)", "UPDATE aproximados SET a=a*2.0/4.0, b=b+0.5-0.125",
        "CREATE INDEX ix_valor ON contas(valor) INCLUDE (bloco)"] {
        run(writer, &life, &mut client, sql).await;
    }
    row(writer, &life, &mut client, 0).await;
    assert_eq!(run(writer, &life, &mut client, "SELECT SCOPE_IDENTITY()").await.typed_rows[0][0].to_i64().unwrap(), 10);
    let seeded = compare(&nodes, elected, "carga").await;
    assert_eq!(seeded[0].rows.len(), 1);
    assert_eq!(seeded[0].indexes.len(), 3);
    assert_eq!(seeded[0].rows[0].1[1], SqlValue::String("João 0".into()));
    assert_eq!(seeded[0].rows[0].1[4], SqlValue::Bytes(vec![0xCA, 0xFE]));
    assert_eq!(seeded[1].rows[0].1, [SqlValue::F64(0.0625), SqlValue::F32(0.125)]);
    let id_batch = run(writer, &life, &mut client, "INSERT contas(tag) VALUES (N'lote'); SELECT SCOPE_IDENTITY() AS id").await;
    assert_eq!(id_batch.typed_rows[0][0].to_i64().unwrap(), 13);
    assert_eq!(id_batch.typed_columns[0].name, "id");
    for sql in ["ALTER TABLE contas ADD ativo bit NOT NULL DEFAULT 1", "ALTER TABLE contas ADD observacao varchar(24) NULL",
        "ALTER TABLE contas ALTER COLUMN observacao varchar(40) NULL", "ALTER TABLE contas DROP COLUMN observacao",
        "ALTER TABLE contas WITH CHECK ADD CONSTRAINT ck_valor CHECK (valor < 0)",
        "DROP INDEX ix_valor ON contas", "CREATE INDEX ix_data ON contas(data)"] {
        run(writer, &life, &mut client, sql).await;
        compare(&nodes, elected, "carga").await;
    }
    run(writer, &life, &mut client, "BEGIN TRANSACTION").await;
    row(writer, &life, &mut client, 1).await;
    run(writer, &life, &mut client, "ROLLBACK TRANSACTION").await;
    let duplicate = writer.batch(&life, &mut client, "INSERT contas(tag) VALUES (N'João 0')".into(), false).await;
    assert!(matches!(duplicate, Err(CasError::Sql { number: 2627, .. })));
    let mut seed = 0xc455_026a_u64;
    let mut confirmed = 2;
    for position in 0..20 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let pick = position * 1000 + (seed % 1000) + 100;
        row(writer, &life, &mut client, pick).await;
        confirmed += 1;
    }
    let before = compare(&nodes, elected, "carga").await;
    assert_eq!(before[0].rows.len(), confirmed);
    assert_eq!(before[0].metadata.columns[0].identity_current, 10 + (confirmed as i64 + 1) * 3);
    run(writer, &life, &mut client, "BEGIN TRANSACTION").await;
    row(writer, &life, &mut client, 42).await;
    stop(nodes[elected].take().unwrap()).await;
    let replacement = leader(&nodes).await;
    let writer = nodes[replacement].as_ref().unwrap();
    let mut client = session(writer, "carga");
    let life = Arc::new(Uuid::new_v4());
    row(writer, &life, &mut client, 43).await;
    let after = compare(&nodes, replacement, "carga").await;
    assert_eq!(after[0].rows.len(), confirmed + 1);
    assert_eq!(after[0].metadata.columns[0].identity_current, before[0].metadata.columns[0].identity_current + 6);
    assert!(!after[0].rows.iter().any(|(_, row)| row[1] == SqlValue::String("João 42".into())));

    nodes[elected] = Some(group.start(elected, group.listen(elected)).await);
    assert_eq!(compare(&nodes, replacement, "carga").await, after);
    stop(nodes[elected].take().unwrap()).await;
    let replacement = restart_leader(&group, &mut nodes, replacement).await;
    fresh_via_snapshot(&group, &mut nodes, elected, replacement).await;
    assert_eq!(compare(&nodes, replacement, "carga").await, after);
    let writer = nodes[replacement].as_ref().unwrap();
    row(writer, &life, &mut client, 44).await;
    let recovered = compare(&nodes, replacement, "carga").await;
    assert_eq!(recovered[0].metadata.columns[0].identity_current, after[0].metadata.columns[0].identity_current + 3);
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contador_de_objetos_sobrevive_a_alter_recusado_restart_e_copia() {
    let (group, mut nodes) = start_group().await;
    let mut elected = leader(&nodes).await;
    let follower = (0..nodes.len()).find(|&index| index != elected).unwrap();
    let life = Arc::new(Uuid::new_v4());
    let writer = nodes[elected].as_ref().unwrap();
    let mut client = session(writer, "master");
    for sql in ["CREATE DATABASE objetos", "USE objetos", "CREATE TABLE base (id int PRIMARY KEY)", "INSERT base VALUES (1)"] {
        run(writer, &life, &mut client, sql).await;
    }
    for (copy, failed) in [
        (false, "ALTER TABLE base WITH CHECK ADD CHECK (id < 0)"),
        (true, "ALTER TABLE base WITH CHECK ADD CONSTRAINT ck_invalido CHECK (id < 0)"),
    ] {
        let writer = nodes[elected].as_ref().unwrap();
        assert!(matches!(writer.batch(&life, &mut client, failed.into(), false).await, Err(CasError::Sql { number: 547, .. })));
        compare(&nodes, elected, "objetos").await;
        stop(nodes[follower].take().unwrap()).await;
        if copy {
            elected = restart_leader(&group, &mut nodes, elected).await;
            fresh_via_snapshot(&group, &mut nodes, follower, elected).await;
        } else { nodes[follower] = Some(group.start(follower, group.listen(follower)).await); }
        let writer = nodes[elected].as_ref().unwrap();
        let table = if copy { "apos_copia" } else { "apos_restart" };
        run(writer, &life, &mut client, &format!("CREATE TABLE {table} (id int PRIMARY KEY)")).await;
        run(writer, &life, &mut client, &format!("ALTER TABLE {table} WITH CHECK ADD CHECK (id > 0)")).await;
        compare(&nodes, elected, "objetos").await;
    }
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leitura_termina_enquanto_a_tabela_recebe_gravacoes() {
    let (_group, nodes) = start_group().await;
    let elected = leader(&nodes).await;
    let writer = nodes[elected].as_ref().unwrap();
    let life = Arc::new(Uuid::new_v4());
    let mut client = session(writer, "master");
    run(writer, &life, &mut client, "CREATE TABLE movimentos (id int PRIMARY KEY, v varchar(2048))").await;
    let text = "x".repeat(2048);
    for base in (0..1000).step_by(20) {
        let values = (base..base + 20).map(|id| format!("({id}, '{text}')")).collect::<Vec<_>>().join(",");
        run(writer, &life, &mut client, &format!("INSERT movimentos VALUES {values}")).await;
    }
    let read_life = Arc::new(Uuid::new_v4());
    let mut reader = session(writer, "master");
    let reader_sql = "SELECT COUNT(*) FROM movimentos WITH (READUNCOMMITTED)";
    let reads = async {
        for _ in 0..8 {
            let rows = writer.batch(&read_life, &mut reader, reader_sql.into(), true).await.unwrap().typed_rows;
            assert_eq!(rows[0][0].to_i64().unwrap(), 1000);
        }
    };
    let writes = async {
        for n in 0..32 {
            run(writer, &life, &mut client, &format!("UPDATE movimentos SET v='edicao {n}' WHERE id={n}")).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(reads, writes); }).await.unwrap();
    for node in nodes.into_iter().flatten() { stop(node).await; }
}

#[test]
#[ignore = "200 mil entradas de baixa cardinalidade"]
fn valida_indice_de_baixa_cardinalidade_com_200_mil_linhas() {
    let root = std::env::temp_dir().join(format!("cassql-indice-{}", Uuid::new_v4()));
    let mut engine = Engine::open_with_buffer_pool(root, 256).unwrap();
    engine.execute("CREATE TABLE estados (situacao bit NOT NULL)").unwrap();
    let mut catalog = engine.catalog.lock().unwrap();
    let table = catalog.get_table_in_db("master", "dbo", "estados").unwrap().clone();
    let zero = serde_json::to_vec(&[SqlValue::Bool(false)]).unwrap();
    let one = serde_json::to_vec(&[SqlValue::Bool(true)]).unwrap();
    let rows = (0..200_000).map(|id| if id % 10 == 0 { one.clone() } else { zero.clone() }).collect();
    catalog.storage().insert_rows_append(&table.storage_key, rows).unwrap();
    drop(catalog);
    engine.execute("CREATE INDEX ix_situacao ON estados(situacao)").unwrap();
    let mut catalog = engine.catalog.lock().unwrap();
    let expected = catalog.get_table_in_db("master", "dbo", "estados").unwrap().clone();
    assert_eq!(validate_checkpoint_indexes(catalog.storage_ref(), &expected).unwrap(), 1);
    let key = &expected.storage_key;
    let page = catalog.storage_ref().table_pages(key).unwrap()[0];
    let first = catalog.storage_ref().scan_table_page(key, page).unwrap()[0].0;
    catalog.storage().maintain_indexes_on_delete(key, &[SqlValue::Bool(true)], first).unwrap();
    catalog.storage().maintain_indexes_on_insert(key, &[SqlValue::Bool(false)], first).unwrap();
    assert!(validate_checkpoint_indexes(catalog.storage_ref(), &expected).is_err());
}
