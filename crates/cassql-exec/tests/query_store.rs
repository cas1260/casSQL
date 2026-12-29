//! Repositório de Consultas. Valores, números e mensagens medidos no SQL Server 2025.

use cassql_exec::{classify_error, Engine, SessionState};
use std::path::PathBuf;

struct Pasta(PathBuf);

impl Drop for Pasta {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn motor() -> (Pasta, Engine) {
    let pasta = Pasta(std::env::temp_dir().join(format!("cassql_qs_{}", uuid::Uuid::new_v4())));
    let engine = Engine::open(pasta.0.clone()).unwrap();
    (pasta, engine)
}

#[track_caller]
fn rodar(e: &Engine, s: &mut SessionState, sql: &str) -> Vec<Vec<String>> {
    e.execute_in_session_strict(s, sql).unwrap_or_else(|erro| panic!("{sql}: {erro}")).rows
}

#[track_caller]
fn falha(e: &Engine, s: &mut SessionState, sql: &str) -> (i32, u8, u8, String) {
    classify_error(&e.execute_in_session_strict(s, sql).map(|_| ()).expect_err(sql))
}

const ESTADO: &str = "SELECT desired_state, actual_state, readonly_reason FROM sys.database_query_store_options";
const OPCOES: &str = "SELECT flush_interval_seconds, interval_length_minutes, max_storage_size_mb, stale_query_threshold_days, max_plans_per_query, \
    query_capture_mode, capture_policy_execution_count, capture_policy_total_compile_cpu_time_ms, capture_policy_total_execution_cpu_time_ms, \
    capture_policy_stale_threshold_hours, size_based_cleanup_mode, wait_stats_capture_mode FROM sys.database_query_store_options";
const PADRAO: [&str; 12] = ["900", "60", "1000", "30", "200", "2", "NULL", "NULL", "NULL", "NULL", "1", "1"];

fn arquivo(pasta: &Pasta, e: &Engine, banco: &str) -> PathBuf {
    let id = e.catalog.lock().unwrap().get_database(banco).unwrap().database_id;
    pasta.0.join("query_store").join(format!("{id}.json"))
}

#[test]
fn opcoes_sao_aceitas_e_sobrevivem_ao_reinicio() {
    let (pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja");
    rodar(&e, &mut s, "USE loja");
    assert_eq!(rodar(&e, &mut s, OPCOES), [PADRAO]);
    // Comando e estado desejado depois dele. `ON` volta ao último modo, e só OPERATION_MODE liga sem `= ON`.
    for (opcao, estado) in [("= ON", "2"), ("= OFF", "0"), ("= OFF (FORCED)", "0"), ("CLEAR", "0"), ("CLEAR ALL", "0"), ("= ON", "2"),
        ("(OPERATION_MODE = READ_ONLY)", "1"), ("(OPERATION_MODE = READ_WRITE)", "2"), ("= ON (OPERATION_MODE = READ_ONLY)", "1"), ("= OFF", "0"),
        ("(MAX_PLANS_PER_QUERY = 77)", "0"), ("= ON", "1"), ("= OFF", "0"), ("(OPERATION_MODE = READ_WRITE)", "2"), ("= ON WITH NO_WAIT", "2"), ("CLEAR", "2")] {
        rodar(&e, &mut s, &format!("ALTER DATABASE loja SET QUERY_STORE {opcao}"));
        assert_eq!(rodar(&e, &mut s, ESTADO), [[estado, estado, "0"]], "{opcao}");
        let ligado = if estado == "0" { "0" } else { "1" };
        assert_eq!(rodar(&e, &mut s, "SELECT is_query_store_on, is_read_only FROM sys.databases WHERE name = 'loja'"), [[ligado, "0"]], "{opcao}");
    }
    rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE (DATA_FLUSH_INTERVAL_SECONDS = 60, INTERVAL_LENGTH_MINUTES = 5, MAX_STORAGE_SIZE_MB = 0, \
        CLEANUP_POLICY = (STALE_QUERY_THRESHOLD_DAYS = 0), MAX_PLANS_PER_QUERY = 2147483647, SIZE_BASED_CLEANUP_MODE = OFF, WAIT_STATS_CAPTURE_MODE = OFF, \
        QUERY_CAPTURE_MODE = NONE)");
    assert_eq!(rodar(&e, &mut s, OPCOES), [["60", "5", "0", "0", "2147483647", "3", "NULL", "NULL", "NULL", "NULL", "0", "0"]]);
    // A política só aparece no modo CUSTOM, e fica guardada fora dele.
    for (opcao, politica) in [("QUERY_CAPTURE_MODE = CUSTOM", ["4", "30", "1000", "100", "24"]),
        ("QUERY_CAPTURE_POLICY = (STALE_CAPTURE_POLICY_THRESHOLD = 2 DAYS, EXECUTION_COUNT = 7, TOTAL_COMPILE_CPU_TIME_MS = 500, TOTAL_EXECUTION_CPU_TIME_MS = 50)", ["4", "7", "500", "50", "48"]),
        ("QUERY_CAPTURE_MODE = AUTO", ["2", "NULL", "NULL", "NULL", "NULL"]), ("QUERY_CAPTURE_MODE = ALL, QUERY_CAPTURE_POLICY = (EXECUTION_COUNT = 9)", ["1", "NULL", "NULL", "NULL", "NULL"]),
        ("QUERY_CAPTURE_MODE = CUSTOM, QUERY_CAPTURE_POLICY = (STALE_CAPTURE_POLICY_THRESHOLD = 1 HOUR)", ["4", "9", "500", "50", "1"])] {
        rodar(&e, &mut s, &format!("ALTER DATABASE loja SET QUERY_STORE ({opcao})"));
        assert_eq!(rodar(&e, &mut s, OPCOES)[0][5..10], politica, "{opcao}");
    }
    let antes = (rodar(&e, &mut s, ESTADO), rodar(&e, &mut s, OPCOES));
    assert_eq!(rodar(&e, &mut s, "SELECT desired_state_desc, actual_state_desc, query_capture_mode_desc, size_based_cleanup_mode_desc, \
        wait_stats_capture_mode_desc, current_storage_size_mb, actual_state_additional_info FROM sys.database_query_store_options"),
        [["READ_WRITE", "READ_WRITE", "CUSTOM", "OFF", "OFF", "0", ""]]);
    // Lista de opções, em qualquer posição, e o comando seguinte do lote.
    for sql in ["SET RECOVERY SIMPLE, QUERY_STORE = OFF", "SET QUERY_STORE = ON, RECOVERY FULL"] { rodar(&e, &mut s, &format!("ALTER DATABASE loja {sql}")); }
    assert_eq!(rodar(&e, &mut s, "SELECT recovery_model_desc, is_query_store_on FROM sys.databases WHERE name = 'loja'"), [["FULL", "1"]]);
    assert_eq!(rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE = ON SELECT 7"), [["7"]]);
    e.close_session(&mut s);
    drop(e);

    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, "USE loja");
    assert_eq!((rodar(&e, &mut s, ESTADO), rodar(&e, &mut s, OPCOES)), antes);
}

#[test]
fn opcao_invalida_e_recusada_sem_efeito() {
    let (_pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja");
    rodar(&e, &mut s, "USE loja; CREATE TABLE t(i int)");
    let perto = |texto: &str| (102, 1, 15, format!("Incorrect syntax near '{texto}'."));
    let palavra = |texto: &str| (156, 1, 15, format!("Incorrect syntax near the keyword '{texto}'."));
    let uso = |opcao: &str, estado, severidade| (153, estado, severidade, format!("Invalid usage of the option {opcao} in the ALTER DATABASE statement."));
    let repetida = |opcao: &str| (12401, 2, 15, format!("The QUERY_STORE option {opcao} was specified more than once. Each option can be specified only once."));
    let zero = |opcao: &str, estado| (12452, estado, 15, format!("The value 0 is not valid for query_capture_policy option {opcao}. The value must be between 1 and 2147483647."));
    let prazo = (12453, 1, 16, "Invalid value provided for query_capture_policy option stale_capture_policy_threshold. The value must be between 1 hour and 7 days.".to_string());
    for (opcao, erro) in [
        ("ON", palavra("ON")), ("OFF", palavra("OFF")), ("= CLEAR", perto("CLEAR")), ("()", perto(")")), ("= ON ()", perto(")")), ("(NADA = 1)", perto("NADA")),
        ("= OFF (OPERATION_MODE = READ_ONLY)", perto("OPERATION_MODE")), ("= ON LIXO", perto("LIXO")), ("CLEAR ALL (FORCED)", perto("FORCED")),
        ("(OPERATION_MODE = OFF)", palavra("OFF")), ("(OPERATION_MODE = XX)", perto("OPERATION_MODE")), ("(QUERY_CAPTURE_MODE = XX)", perto("XX")),
        ("(SIZE_BASED_CLEANUP_MODE = ON)", palavra("ON")), ("(WAIT_STATS_CAPTURE_MODE = AUTO)", perto("AUTO")), ("(STALE_QUERY_THRESHOLD_DAYS = 3)", perto("STALE_QUERY_THRESHOLD_DAYS")),
        ("(MAX_PLANS_PER_QUERY = -1)", perto("-")), ("(MAX_PLANS_PER_QUERY = 1.5)", perto("1.5")), ("(MAX_PLANS_PER_QUERY = 2147483648)", perto("2147483648")),
        ("(MAX_STORAGE_SIZE_MB = 100 MB)", perto("MB")), ("(QUERY_CAPTURE_POLICY = (STALE_CAPTURE_POLICY_THRESHOLD = 24))", perto(")")),
        ("(DATA_FLUSH_INTERVAL_SECONDS = 59)", uso("flush_interval_seconds", 5, 15)), ("(INTERVAL_LENGTH_MINUTES = 20)", uso("interval_length_minutes", 6, 16)),
        ("(MAX_PLANS_PER_QUERY = 9, INTERVAL_LENGTH_MINUTES = 0)", uso("interval_length_minutes", 6, 16)),
        ("(MAX_PLANS_PER_QUERY = 5, MAX_PLANS_PER_QUERY = 6)", repetida("'MAX_PLANS_PER_QUERY'")),
        ("(OPERATION_MODE = READ_ONLY, OPERATION_MODE = READ_WRITE)", repetida("'DESIRED_STATE' or 'OPERATION_MODE'")),
        ("(DATA_FLUSH_INTERVAL_SECONDS = 60, DATA_FLUSH_INTERVAL_SECONDS = 60)", repetida("'FLUSH_INTERVAL_SECONDS' or 'DATA_FLUSH_INTERVAL_SECONDS'")),
        ("(QUERY_CAPTURE_POLICY = (EXECUTION_COUNT = 1, EXECUTION_COUNT = 2))", (12401, 1, 15,
            "The query_capture_policy option 'execution_count' was specified more than once. Each option can be specified only once.".into())),
        ("(CLEANUP_POLICY = (STALE_QUERY_THRESHOLD_DAYS = 3, STALE_QUERY_THRESHOLD_DAYS = 4))", (12401, 1, 15,
            "The QUERY_STORE CLEANUP_POLICY option 'STALE_QUERY_THRESHOLD_DAYS' was specified more than once. Each option can be specified only once.".into())),
        ("= ON, QUERY_STORE = OFF", (12417, 1, 16, "Only one Query Store option can be given in ALTER DATABASE statement.".into())),
        ("(QUERY_CAPTURE_POLICY = (EXECUTION_COUNT = 0))", zero("execution_count", 1)),
        ("(QUERY_CAPTURE_POLICY = (TOTAL_EXECUTION_CPU_TIME_MS = 0))", zero("total_execution_cpu_time_ms", 2)),
        ("(QUERY_CAPTURE_POLICY = (STALE_CAPTURE_POLICY_THRESHOLD = 0 HOURS))", prazo.clone()), ("(QUERY_CAPTURE_POLICY = (STALE_CAPTURE_POLICY_THRESHOLD = 8 DAYS))", prazo),
    ] {
        // Erro de compilação: nada do lote roda.
        assert_eq!(falha(&e, &mut s, &format!("INSERT t VALUES(1); ALTER DATABASE loja SET QUERY_STORE {opcao}")), erro, "{opcao}");
    }
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM t"), [["0"]]);
    assert_eq!(rodar(&e, &mut s, OPCOES), [PADRAO]);
    for banco in ["master", "tempdb"] {
        assert_eq!(falha(&e, &mut s, &format!("ALTER DATABASE {banco} SET QUERY_STORE = ON")), (12438, 1, 16,
            format!("Cannot perform action because Query Store cannot be enabled on system database {banco}.")));
    }
    assert_eq!(falha(&e, &mut s, "BEGIN TRAN; ALTER DATABASE loja SET QUERY_STORE = ON").0, 226);
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM master.sys.database_query_store_options"), [["0"]]);
    rodar(&e, &mut s, "ALTER DATABASE msdb SET QUERY_STORE = ON");
    assert_eq!(rodar(&e, &mut s, "SELECT name FROM sys.databases WHERE is_query_store_on = 1"), [["msdb"]]);
}

#[test]
fn estado_segue_o_banco_somente_leitura_e_de_um_usuario() {
    let (_pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja");
    rodar(&e, &mut s, "USE loja; ALTER DATABASE loja SET QUERY_STORE = ON");
    rodar(&e, &mut s, "ALTER DATABASE loja SET READ_ONLY");
    assert_eq!(rodar(&e, &mut s, ESTADO), [["2", "1", "1"]]);
    let erro = falha(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE (MAX_PLANS_PER_QUERY = 5)");
    assert_eq!(erro, (5004, 6, 16, "To use ALTER DATABASE, the database must be in a writable state in which a checkpoint can be executed.".into()));
    rodar(&e, &mut s, "ALTER DATABASE loja SET READ_WRITE");
    rodar(&e, &mut s, "ALTER DATABASE loja SET SINGLE_USER");
    assert_eq!(rodar(&e, &mut s, ESTADO), [["2", "1", "2"]]);
    rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE = OFF");
    assert_eq!(rodar(&e, &mut s, ESTADO), [["0", "0", "2"]]);
    rodar(&e, &mut s, "ALTER DATABASE loja SET MULTI_USER; ALTER DATABASE loja SET QUERY_STORE = ON");
    assert_eq!(rodar(&e, &mut s, ESTADO), [["2", "2", "0"]]);
    rodar(&e, &mut s, "USE master; ALTER DATABASE loja SET OFFLINE");
    assert_eq!(rodar(&e, &mut s, "SELECT is_query_store_on FROM sys.databases WHERE name = 'loja'"), [["0"]]);
    let offline = falha(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE = OFF");
    assert_eq!((offline.0, offline.1), (5004, 5));
    assert_eq!(falha(&e, &mut s, "SELECT * FROM loja.sys.database_query_store_options").0, 942);
    rodar(&e, &mut s, "ALTER DATABASE loja SET ONLINE");
    assert_eq!(rodar(&e, &mut s, "SELECT is_query_store_on FROM sys.databases WHERE name = 'loja'"), [["1"]]);
    let inexistente = falha(&e, &mut s, "ALTER DATABASE inexistente SET QUERY_STORE=ON");
    assert_eq!((inexistente.0, inexistente.1, inexistente.2), (5011, 5, 14));
}

#[test]
fn renomear_apagar_e_restaurar_tratam_o_banco_certo() {
    let (pasta, e) = motor();
    let mut s = e.new_session();
    const PLANOS: &str = "sys.database_query_store_options";
    let planos = |s: &mut SessionState, banco: &str| rodar(&e, s, &format!("SELECT max_plans_per_query, desired_state FROM {banco}.{PLANOS}"))[0].clone();
    rodar(&e, &mut s, "CREATE DATABASE loja; ALTER DATABASE loja SET QUERY_STORE = ON (MAX_PLANS_PER_QUERY = 33)");
    rodar(&e, &mut s, "ALTER DATABASE loja MODIFY NAME = nova; CREATE DATABASE loja");
    assert_eq!((planos(&mut s, "nova"), planos(&mut s, "loja")), (vec!["33".to_string(), "2".into()], vec!["200".to_string(), "0".into()]));
    let copia = pasta.0.join("nova.bak");
    rodar(&e, &mut s, &format!("BACKUP DATABASE nova TO DISK = '{}'", copia.display()));
    // A cópia não leva o Query Store: o banco restaurado recomeça, e não fica com o que era do substituído.
    rodar(&e, &mut s, &format!("RESTORE DATABASE nova FROM DISK = '{}' WITH REPLACE", copia.display()));
    assert_eq!(planos(&mut s, "nova"), ["200", "0"]);
    rodar(&e, &mut s, "ALTER DATABASE nova SET QUERY_STORE = ON (MAX_PLANS_PER_QUERY = 44)");
    let antigo = arquivo(&pasta, &e, "nova");
    assert!(antigo.is_file());
    rodar(&e, &mut s, "DROP DATABASE nova; CREATE DATABASE nova");
    assert!(!antigo.exists());
    assert_eq!(planos(&mut s, "nova"), ["200", "0"]);
    // Banco novo nasce com as opções do model.
    rodar(&e, &mut s, "ALTER DATABASE model SET QUERY_STORE = ON (MAX_PLANS_PER_QUERY = 123); CREATE DATABASE filha");
    assert_eq!(planos(&mut s, "filha"), ["123", "2"]);
}

#[test]
fn arquivo_ruim_nao_impede_a_abertura() {
    let (pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja; CREATE DATABASE outra");
    for banco in ["loja", "outra"] { rodar(&e, &mut s, &format!("ALTER DATABASE {banco} SET QUERY_STORE = ON (MAX_PLANS_PER_QUERY = 5)")); }
    rodar(&e, &mut s, "USE loja; CREATE TABLE t(i int); INSERT t VALUES(1),(2)");
    let (ruim, bom) = (arquivo(&pasta, &e, "loja"), arquivo(&pasta, &e, "outra"));
    e.close_session(&mut s);
    drop(e);
    let conteudo = std::fs::read_to_string(&ruim).unwrap();
    // De outro banco: o id foi reaproveitado por uma pasta trocada à mão.
    let alheio = conteudo.replace("\"created_at_ms\":", "\"created_at_ms\":1");
    for (texto, estado) in [("", "3"), ("{\"version\":1", "3"), ("{\"version\":99}", "3"), (alheio.as_str(), "0")] {
        std::fs::write(&ruim, texto).unwrap();
        std::fs::write(ruim.with_file_name("9999.json"), &conteudo).unwrap();
        let e = Engine::open(pasta.0.clone()).unwrap();
        let mut s = e.new_session();
        rodar(&e, &mut s, "USE loja");
        assert_eq!(rodar(&e, &mut s, ESTADO), [["0", estado, "0"]], "{texto}");
        assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM t"), [["2"]]);
        assert_eq!(rodar(&e, &mut s, "SELECT max_plans_per_query FROM outra.sys.database_query_store_options"), [["5"]]);
        assert!(!ruim.with_file_name("9999.json").exists(), "sobra de banco que não existe");
        rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE = ON");
        assert_eq!(rodar(&e, &mut s, ESTADO), [["2", "2", "0"]]);
        e.close_session(&mut s);
    }
    std::fs::remove_dir_all(bom.parent().unwrap()).unwrap();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, "USE loja");
    assert_eq!((rodar(&e, &mut s, ESTADO), rodar(&e, &mut s, OPCOES)), (vec![vec!["0".to_string(); 3]], vec![PADRAO.map(String::from).to_vec()]));
}

#[test]
fn permissoes_como_no_sql_server() {
    let (_pasta, e) = motor();
    let mut sa = e.new_session();
    rodar(&e, &mut sa, "CREATE DATABASE loja");
    rodar(&e, &mut sa, "USE loja");
    for (usuario, permissao) in [("nada", None), ("estado", Some("VIEW DATABASE STATE")), ("altera", Some("ALTER"))] {
        rodar(&e, &mut sa, &format!("CREATE USER {usuario} WITHOUT LOGIN"));
        if let Some(permissao) = permissao { rodar(&e, &mut sa, &format!("GRANT {permissao} TO {usuario}")); }
        rodar(&e, &mut sa, &format!("EXECUTE AS USER = '{usuario}'"));
        // As opções são visíveis para quem entra no banco.
        assert_eq!(rodar(&e, &mut sa, "SELECT COUNT(*) FROM sys.database_query_store_options"), [["1"]], "{usuario}");
        let sql = "ALTER DATABASE loja SET QUERY_STORE = ON";
        if usuario == "altera" {
            rodar(&e, &mut sa, sql);
            // As outras opções do comando continuam com a regra do ALTER DATABASE.
            assert_eq!(falha(&e, &mut sa, "ALTER DATABASE loja SET RECOVERY SIMPLE, QUERY_STORE = OFF").0, 5011);
        } else {
            assert_eq!(falha(&e, &mut sa, sql).0, 5011, "{usuario}");
        }
        rodar(&e, &mut sa, "REVERT");
    }
    assert_eq!(rodar(&e, &mut sa, ESTADO), [["2", "2", "0"]]);
}

#[test]
fn texto_plano_e_estatisticas_reabrem_no_mesmo_intervalo() {
    let (pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja; USE loja; CREATE TABLE t(i int PRIMARY KEY); INSERT t VALUES(1)");
    rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE = ON (QUERY_CAPTURE_MODE=ALL, INTERVAL_LENGTH_MINUTES=1440)");
    for _ in 0..2 { assert_eq!(rodar(&e, &mut s, "SELECT i FROM t WHERE i = 1"), [["1"]]); }
    let sql = "SELECT query_sql_text, p.plan_id, s.count_executions, s.last_rowcount, i.runtime_stats_interval_id, s.avg_physical_io_reads, s.last_physical_io_reads \
        FROM sys.query_store_query_text t JOIN sys.query_store_query q ON t.query_text_id=q.query_text_id JOIN sys.query_store_plan p ON p.query_id=q.query_id \
        JOIN sys.query_store_runtime_stats s ON s.plan_id=p.plan_id JOIN sys.query_store_runtime_stats_interval i ON i.runtime_stats_interval_id=s.runtime_stats_interval_id";
    let antes = rodar(&e, &mut s, sql);
    assert_eq!(antes.len(), 1);
    assert_eq!(antes[0][0], "SELECT i FROM t WHERE i = 1");
    assert_eq!(&antes[0][2..4], &["2", "1"]);
    assert_eq!(&antes[0][5..], &["NULL", "0"]);
    e.close_session(&mut s);
    drop(e);

    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, "USE loja");
    assert_eq!(rodar(&e, &mut s, sql), antes);
    rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE CLEAR ALL");
    assert!(rodar(&e, &mut s, sql).is_empty());
}

#[test]
fn segredos_ficam_fora_de_lotes_procedures_e_sql_dinamico() {
    let (pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja; USE loja; ALTER DATABASE loja SET QUERY_STORE=ON (QUERY_CAPTURE_MODE=ALL)");
    let _ = e.execute_in_session_strict(&mut s, "SELECT 41071; EXEC sp_password NULL, 'MARCADOR_QS_01', 'nunca_existe'");
    let _ = e.execute_in_session_strict(&mut s, "SELECT 41072; EXEC sp_executesql N'SELECT 41073; EXEC dbo.sp_addlogin N''nunca_existe'', N''MARCADOR_QS_02''' ");
    rodar(&e, &mut s, "CREATE PROCEDURE dbo.p AS SELECT 41074; EXEC sp_password NULL, 'MARCADOR_QS_03', 'nunca_existe'");
    let _ = e.execute_in_session_strict(&mut s, "EXEC dbo.p");
    let _ = e.execute_in_session_strict(&mut s, "SELECT 41075; CREATE LOGIN protegida WITH PASSWORD='MARCADOR_QS_04'");
    rodar(&e, &mut s, "SELECT N'MARCADOR_QS_05'; SELECT 41076");
    let arquivo = arquivo(&pasta, &e, "loja");
    e.close_session(&mut s);
    drop(e);
    let json = std::fs::read_to_string(arquivo).unwrap();
    assert!(json.contains("SELECT 41076"));
    for proibido in ["MARCADOR_QS", "41071", "41072", "41073", "41074", "41075"] { assert!(!json.contains(proibido), "{proibido}"); }
}

#[test]
fn catalogo_requer_permissao_de_estado_do_banco() {
    let (_pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja; USE loja; CREATE USER leitor WITHOUT LOGIN");
    rodar(&e, &mut s, "EXECUTE AS USER='leitor'");
    assert_eq!(falha(&e, &mut s, "SELECT * FROM sys.query_store_query").0, 262);
    rodar(&e, &mut s, "REVERT; GRANT VIEW DATABASE STATE TO leitor; EXECUTE AS USER='leitor'");
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM sys.query_store_query"), [["0"]]);
}

#[test]
fn plano_forcado_muda_o_acesso_e_indice_ausente_registra_falha() {
    let (pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja; USE loja; CREATE TABLE t(i int, v int); INSERT t VALUES(1,10),(2,20)");
    rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE=ON (QUERY_CAPTURE_MODE=ALL)");
    const SQL: &str = "SELECT v FROM t WHERE i=1";
    assert_eq!(rodar(&e, &mut s, SQL), [["10"]]);
    let scan = rodar(&e, &mut s, "SELECT query_id,plan_id,query_plan FROM sys.query_store_plan");
    assert!(scan[0][2].contains("Table Scan"));
    rodar(&e, &mut s, "CREATE INDEX ix_t_i ON t(i)");
    assert_eq!(rodar(&e, &mut s, SQL), [["10"]]);
    let seek = rodar(&e, &mut s, "SELECT query_id,plan_id,query_plan FROM sys.query_store_plan ORDER BY plan_id");
    assert_eq!(seek.len(), 2);
    assert!(seek[1][2].contains("Index Seek"));
    let (query, scan, seek) = (&scan[0][0], &scan[0][1], &seek[1][1]);
    let force = |plan: &str| format!("EXEC sys.sp_query_store_force_plan @plan_id={plan}, @query_id={query}");
    rodar(&e, &mut s, &force(scan));
    assert_eq!(rodar(&e, &mut s, SQL), [["10"]]);
    let stats = "SELECT plan_id, SUM(count_executions) FROM sys.query_store_runtime_stats GROUP BY plan_id ORDER BY plan_id";
    assert_eq!(rodar(&e, &mut s, stats), [[scan.as_str(), "2"], [seek.as_str(), "1"]]);
    rodar(&e, &mut s, &force(seek));
    assert_eq!(rodar(&e, &mut s, SQL), [["10"]]);
    rodar(&e, &mut s, "DROP INDEX ix_t_i ON t");
    assert_eq!(rodar(&e, &mut s, SQL), [["10"]]);
    assert_eq!(rodar(&e, &mut s, "SELECT is_forced_plan,force_failure_count,last_force_failure_reason FROM sys.query_store_plan WHERE is_forced_plan=1"), [["1", "1", "8712"]]);
    rodar(&e, &mut s, "EXEC sys.sp_query_store_flush_db");
    e.close_session(&mut s);
    drop(e);

    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, "USE loja");
    let remove = format!("EXEC sys.sp_query_store_remove_plan {seek}");
    assert_eq!(falha(&e, &mut s, &remove).0, 12426);
    assert_eq!(rodar(&e, &mut s, "SELECT force_failure_count FROM sys.query_store_plan WHERE is_forced_plan=1"), [["1"]]);
    rodar(&e, &mut s, &format!("EXEC sys.sp_query_store_unforce_plan {query}, {seek}"));
    rodar(&e, &mut s, &remove);
    rodar(&e, &mut s, &format!("EXEC sys.sp_query_store_reset_exec_stats {scan}"));
    assert!(rodar(&e, &mut s, stats).is_empty());
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM sys.query_store_plan"), [["1"]]);
    rodar(&e, &mut s, &format!("EXEC sys.sp_query_store_remove_query {query}"));
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM sys.query_store_query_text"), [["0"]]);
}

#[test]
fn procedimentos_validam_permissao_estado_e_identificadores() {
    let (_pasta, e) = motor();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE DATABASE loja; USE loja; CREATE USER leitor WITHOUT LOGIN; GRANT VIEW DATABASE STATE TO leitor");
    rodar(&e, &mut s, "EXECUTE AS USER='leitor'");
    assert_eq!(falha(&e, &mut s, "EXEC sys.sp_query_store_flush_db").0, 12421);
    rodar(&e, &mut s, "REVERT; GRANT ALTER TO leitor; EXECUTE AS USER='leitor'");
    assert_eq!(falha(&e, &mut s, "EXEC sys.sp_query_store_force_plan 999,998").0, 12405);
    rodar(&e, &mut s, "ALTER DATABASE loja SET QUERY_STORE=ON (QUERY_CAPTURE_MODE=ALL)");
    assert_eq!(falha(&e, &mut s, "EXEC sys.sp_query_store_remove_query 999").0, 12402);
    assert_eq!(falha(&e, &mut s, "EXEC sys.sp_query_store_remove_plan 999").0, 12403);
    assert_eq!(falha(&e, &mut s, "EXEC sys.sp_query_store_reset_exec_stats 999").1, 2);
    rodar(&e, &mut s, "EXEC sys.sp_query_store_flush_db");
}

#[test]
fn query_store_recusado_no_motor_raft() {
    let pasta = Pasta(std::env::temp_dir().join(format!("cassql_qs_raft_{}", uuid::Uuid::new_v4())));
    let e = Engine::open_with_raft_recovery(pasta.0.clone(), 64).unwrap();
    let mut s = e.new_session();
    for sql in ["ALTER DATABASE model SET QUERY_STORE=ON", "EXEC sys.sp_query_store_flush_db", "EXEC sys.sp_query_store_force_plan 1,1"] {
        assert_eq!(falha(&e, &mut s, sql).0, 40510, "{sql}");
    }
    assert!(!pasta.0.join("query_store").exists());
}
