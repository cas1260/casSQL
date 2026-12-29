//! Uso básico do Service Broker, como um usuário faria.

use cassql_exec::{Engine, SessionState};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DIALOGO: &str = "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF;";
const ENTRE_BANCOS: &str = "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 'externo' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF;";

struct Banco {
    dir: PathBuf,
    engine: Engine,
}

impl Banco {
    fn vazio() -> Self {
        let dir = std::env::temp_dir().join(format!("cassql_broker_{}", uuid::Uuid::new_v4()));
        let engine = Engine::open_with_buffer_pool(dir.clone(), 256).unwrap();
        Self { dir, engine }
    }

    /// Banco próprio `d`, com as filas `q1` e `q2` e os serviços `s1` e `s2`.
    fn novo() -> Self {
        let b = Self::vazio();
        let mut s = b.engine.new_session();
        b.run(&mut s, "CREATE DATABASE d");
        b.run(&mut s, "USE d");
        b.run(&mut s, "CREATE QUEUE q1; CREATE SERVICE s1 ON QUEUE q1 ([DEFAULT]); CREATE QUEUE q2; CREATE SERVICE s2 ON QUEUE q2 ([DEFAULT])");
        b
    }

    fn sessao(&self) -> SessionState {
        let mut s = self.engine.new_session();
        self.run(&mut s, "USE d");
        s
    }

    #[track_caller]
    fn run(&self, s: &mut SessionState, sql: &str) -> String {
        match self.engine.execute_in_session_strict(s, sql) {
            Ok(r) => r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
            Err(e) => panic!("{sql:.300}: {e}"),
        }
    }

    #[track_caller]
    fn ver(&self, sql: &str) -> String {
        let mut sessao = self.sessao();
        let resultado = self.run(&mut sessao, sql);
        self.engine.close_session(&mut sessao);
        resultado
    }

    #[track_caller]
    fn enviar(&self, corpo: &str) {
        self.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h ({corpo})"));
    }

    fn carregar(&self, total: usize, conversas_distintas: bool) {
        let dialogo = DIALOGO.split_once(';').unwrap().1;
        let mut sessao = self.sessao();
        let iniciar = if conversas_distintas { "" } else { dialogo };
        let repetir = if conversas_distintas { dialogo } else { "" };
        let mut handle = String::new();
        for inicio in (0..total).step_by(400) {
            let lote = (total - inicio).min(400);
            let declarar = if handle.is_empty() { "DECLARE @h uniqueidentifier;".into() }
                else { format!("DECLARE @h uniqueidentifier = '{handle}';") };
            let abrir = if inicio == 0 { iniciar } else { "" };
            let resultado = self.run(&mut sessao, &format!("BEGIN TRAN; {declarar} {abrir}
                DECLARE @i int = 0; WHILE @i < {lote} BEGIN
                {repetir} SEND ON CONVERSATION @h (0x01); SET @i = @i + 1; END; COMMIT; SELECT @h"));
            if !conversas_distintas { handle = resultado; }
        }
        self.engine.close_session(&mut sessao);
    }

    fn paginas_visitadas(&self) -> u64 {
        let stats = self.engine.catalog.lock().unwrap().storage_ref().buffer_pool_stats();
        stats.hits + stats.misses
    }

    fn esvaziar(&self, total: usize) {
        let mut sessao = self.sessao();
        for _ in 0..total {
            assert_eq!(self.run(&mut sessao, "RECEIVE TOP (1) message_body FROM q2"), "01");
        }
        assert_eq!(self.run(&mut sessao, "RECEIVE TOP (1) message_body FROM q2"), "");
        self.engine.close_session(&mut sessao);
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn exemplo_do_guia_do_comeco_ao_fim() {
    let guia = include_str!("../../../docs/SERVICE_BROKER.md").replace("\r\n", "\n");
    let exemplo = guia.split("## Exemplo completo").nth(1).unwrap().split("```sql\n").nth(1).unwrap().split("```").next().unwrap();
    let b = Banco::vazio();
    let mut s = b.engine.new_session();
    let mut aceite = String::new();
    for lote in exemplo.split("\nGO\n").filter(|l| !l.trim().is_empty()) {
        b.run(&mut s, lote);
        if lote.contains("-- 2.") {
            let resposta = "SELECT CAST(message_body AS nvarchar(max)) FROM dbo.FilaRespostas WHERE message_type_name = N'//loja/Resposta'";
            aceite = b.run(&mut s, resposta);
        }
    }
    assert_eq!(b.run(&mut s, "SELECT COUNT(*) FROM dbo.FilaPedidos"), "0");
    assert_eq!(b.run(&mut s, "SELECT COUNT(*) FROM dbo.FilaRespostas"), "0");
    assert_eq!(b.run(&mut s, "SELECT COUNT(*) FROM sys.transmission_queue"), "0");
    assert_eq!(aceite, "aceito: pedido 1");
}

#[test]
fn receive_em_variavel_varbinary_ainda_nula() {
    let b = Banco::novo();
    b.enviar("CAST('abc' AS varbinary(max))");
    let esperado = b.ver("SELECT CAST('abc' AS varbinary(max))");
    assert_eq!(b.ver("DECLARE @corpo varbinary(max); RECEIVE TOP (1) @corpo = message_body FROM q2; SELECT @corpo"), esperado);
}

#[test]
fn receive_em_variavel_nvarchar_ainda_nula() {
    let b = Banco::novo();
    b.enviar("0x6F006C00E100");
    assert_eq!(b.ver("DECLARE @corpo nvarchar(max); RECEIVE TOP (1) @corpo = message_body FROM q2; SELECT @corpo"), "olá");
}

#[test]
fn send_de_variavel_mantem_os_bytes_do_tipo() {
    for (tipo, literal, esperado) in [("varchar(10)", "'ab'", "6162"), ("nvarchar(10)", "N'ab'", "61006200")] {
        let b = Banco::novo();
        b.ver(&format!("DECLARE @c {tipo} = {literal}; {DIALOGO} SEND ON CONVERSATION @h (@c)"));
        let chegou = b.ver("SELECT message_body FROM q2");
        assert_eq!(chegou, esperado, "{tipo}");
    }
}

#[test]
fn get_conversation_group_com_variavel_recem_declarada() {
    let b = Banco::novo();
    b.enviar("CAST('a' AS varbinary(max))");
    let grupo = b.ver("SELECT conversation_group_id FROM q2");
    assert!(!grupo.is_empty());
    assert_eq!(b.ver("DECLARE @g uniqueidentifier; GET CONVERSATION GROUP @g FROM q2; SELECT @g"), grupo);
}

#[test]
fn begin_dialog_com_variavel_int_da_8402() {
    let b = Banco::novo();
    let sql = "DECLARE @h int; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 's2' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF";
    let erro = b.engine.execute_in_session_strict(&mut b.sessao(), sql).expect_err("deveria falhar");
    assert!(format!("{erro:?}").contains("8402"), "{erro:?}");
}

#[test]
fn waitfor_recebe_o_que_foi_confirmado_pouco_antes_do_prazo() {
    let b = Banco::novo();
    let mut emissor = b.sessao();
    b.run(&mut emissor, &format!("BEGIN TRAN; {DIALOGO} SEND ON CONVERSATION @h (CAST('tarde' AS varbinary(max)))"));
    std::thread::scope(|escopo| {
        let leitor = escopo.spawn(|| {
            let inicio = Instant::now();
            let corpo = b.ver("DECLARE @c varchar(max); WAITFOR (RECEIVE TOP (1) @c = CAST(message_body AS varchar(max)) FROM q2), TIMEOUT 3000; SELECT @c");
            (corpo, inicio.elapsed())
        });
        std::thread::sleep(Duration::from_millis(2600));
        b.run(&mut emissor, "COMMIT");
        let (corpo, espera) = leitor.join().unwrap();
        assert_eq!(corpo, "tarde", "esperou {espera:?}");
    });
}

#[test]
fn waitfor_no_limite_do_prazo_recebe_ou_deixa_na_fila() {
    let b = Banco::novo();
    let mut emissor = b.sessao();
    for atraso in [300, 450, 480, 490, 500, 510, 520, 550, 700] {
        let corpo = format!("m{atraso}");
        b.run(&mut emissor, &format!("BEGIN TRAN; {DIALOGO} SEND ON CONVERSATION @h (CAST('{corpo}' AS varchar(max)))"));
        let recebido = std::thread::scope(|escopo| {
            let leitor = escopo.spawn(|| {
                b.ver("DECLARE @c varchar(max); WAITFOR (RECEIVE TOP (1) @c = CAST(message_body AS varchar(max)) FROM q2), TIMEOUT 500; SELECT @c")
            });
            std::thread::sleep(Duration::from_millis(atraso));
            b.run(&mut emissor, "COMMIT");
            leitor.join().unwrap()
        });
        let sobra = b.ver("RECEIVE TOP (10) CAST(message_body AS varchar(max)) FROM q2");
        let esperado = if recebido == corpo { ("", corpo.as_str()) } else { (corpo.as_str(), "NULL") };
        assert_eq!((sobra.as_str(), recebido.as_str()), esperado, "atraso {atraso} ms");
    }
}

fn ligada(b: &Banco) -> String {
    cassql_exec::broker::tick(&b.engine);
    b.ver("SELECT is_receive_enabled FROM sys.service_queues WHERE name = 'q2'")
}

fn desfazer(b: &Banco, vezes: usize) {
    let mut s = b.sessao();
    for _ in 0..vezes {
        b.run(&mut s, "BEGIN TRAN; RECEIVE TOP (1) message_body FROM q2; ROLLBACK");
    }
}

#[test]
fn cinco_rollbacks_seguidos_desligam_a_fila() {
    let b = Banco::novo();
    b.enviar("CAST('a' AS varbinary(max))");
    let antes = ligada(&b);
    desfazer(&b, 4);
    assert_eq!(ligada(&b), antes, "quatro não desligam");
    desfazer(&b, 1);
    assert_ne!(ligada(&b), antes, "a fila continuou ligada");
}

#[test]
fn commit_no_meio_zera_a_contagem() {
    let b = Banco::novo();
    b.enviar("CAST('a' AS varbinary(max))");
    b.enviar("CAST('b' AS varbinary(max))");
    let antes = ligada(&b);
    desfazer(&b, 4);
    b.ver("BEGIN TRAN; RECEIVE TOP (1) message_body FROM q2; COMMIT");
    desfazer(&b, 4);
    assert_eq!(ligada(&b), antes);
}

#[test]
fn numeros_de_sequencia_comecam_em_zero() {
    let b = Banco::novo();
    b.ver("ALTER QUEUE q2 WITH STATUS = OFF");
    b.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); SEND ON CONVERSATION @h (0x02); SEND ON CONVERSATION @h (0x03)"));
    b.ver("ALTER QUEUE q2 WITH STATUS = ON");
    cassql_exec::broker::tick(&b.engine);
    assert_eq!(b.ver("SELECT COUNT(*) FROM q1"), "0");
    assert_eq!(b.ver("SELECT message_sequence_number FROM q2 ORDER BY queuing_order"), "0;1;2");
    b.ver("DECLARE @h uniqueidentifier = (SELECT TOP (1) conversation_handle FROM q2); SEND ON CONVERSATION @h (0x04)");
    assert_eq!(b.ver("SELECT message_sequence_number FROM q1"), "0");
}

#[test]
fn receive_pula_grupo_travado_e_preserva_retencao_e_filtros() {
    let b = Banco::novo();
    b.ver("ALTER QUEUE q2 WITH RETENTION = ON");
    b.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); SEND ON CONVERSATION @h (0x02)"));
    b.enviar("0x03");
    let grupo = b.ver("SELECT TOP (1) conversation_group_id FROM q2 ORDER BY queuing_order");
    let conversa = b.ver("SELECT TOP (1) conversation_handle FROM q2 ORDER BY queuing_order");
    let mut leitor = b.sessao();
    b.run(&mut leitor, "BEGIN TRAN; SAVE TRAN antes");
    assert_eq!(b.run(&mut leitor, &format!("RECEIVE TOP (1) status, message_sequence_number FROM q2 WHERE conversation_group_id = '{grupo}'")), "1,0");
    assert_eq!(b.ver(&format!("RECEIVE TOP (1) status FROM q2 WHERE conversation_handle = '{conversa}'")), "");
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "03");
    b.run(&mut leitor, "ROLLBACK TRAN antes");
    assert_eq!(b.run(&mut leitor, &format!("RECEIVE message_sequence_number FROM q2 WHERE conversation_handle = '{conversa}'")), "0;1");
    b.run(&mut leitor, "ROLLBACK");
    assert_eq!(b.ver("RECEIVE message_sequence_number FROM q2"), "0;1");
    assert_eq!(b.ver("SELECT status FROM q2 ORDER BY queuing_order"), "0;0;0");
}

#[test]
fn receive_nao_ve_envio_alheio_nem_em_read_uncommitted() {
    let b = Banco::novo();
    b.enviar("0x01");
    let mut emissor = b.sessao();
    let mut leitor = b.sessao();
    b.run(&mut emissor, &format!("BEGIN TRAN; {DIALOGO} SEND ON CONVERSATION @h (0x02)"));
    b.run(&mut leitor, "SET TRANSACTION ISOLATION LEVEL READ UNCOMMITTED");
    assert_eq!(b.run(&mut leitor, "RECEIVE TOP (1) message_body FROM q2"), "01");
    assert_eq!(b.run(&mut leitor, "RECEIVE TOP (1) message_body FROM q2"), "");
    assert_eq!(b.run(&mut emissor, "RECEIVE TOP (1) message_body FROM q2"), "02");
    b.run(&mut emissor, "ROLLBACK");
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "");
}

#[test]
fn indice_da_fila_reconstroi_na_reabertura_no_restore_e_na_recriacao() {
    let mut b = Banco::novo();
    b.enviar("0x01");
    let backup = b.dir.join("broker.bak").display().to_string();
    b.ver(&format!("BACKUP DATABASE d TO DISK = '{backup}'"));
    let caminho = b.dir.clone();
    let substituto = b.dir.join("substituto");
    let Banco { engine, .. } = &mut b;
    drop(std::mem::replace(engine, Engine::open(substituto).unwrap()));
    b.engine = Engine::open(caminho).unwrap();
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "01");
    b.ver(&format!("RESTORE DATABASE d FROM DISK = '{backup}' WITH REPLACE, ENABLE_BROKER"));
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "01");
    b.ver("DROP SERVICE s2; DROP QUEUE q2; CREATE QUEUE q2; CREATE SERVICE s2 ON QUEUE q2 ([DEFAULT])");
    b.enviar("0x03");
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "03");
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "");
    b.enviar("0x04");
    let mut sessao = b.sessao();
    b.run(&mut sessao, "USE master; ALTER DATABASE d MODIFY NAME = d_novo; USE d_novo");
    assert_eq!(b.run(&mut sessao, "RECEIVE TOP (1) message_body FROM q2"), "04");
}

#[test]
fn receive_top_um_visita_paginas_em_custo_linear() {
    for distintas in [false, true] {
        let ler = |total| {
            let b = Banco::novo();
            b.carregar(total, distintas);
            let antes = b.paginas_visitadas();
            b.esvaziar(total);
            b.paginas_visitadas() - antes
        };
        let n = ler(100);
        let quatro_n = ler(400);
        assert!((3 * n..=5 * n).contains(&quatro_n), "distintas={distintas}: N={n} 4N={quatro_n}");
    }
}

#[test]
fn receive_apos_queda_reabre_sem_indice_persistido() {
    let filho = std::env::var_os("CASSQL_TESTE_QUEDA_BROKER");
    if let Some(dir) = filho {
        let b = Banco { engine: Engine::open(PathBuf::from(&dir)).unwrap(), dir: dir.into() };
        let mut leitor = b.sessao();
        assert_eq!(b.run(&mut leitor, "BEGIN TRAN; RECEIVE TOP (1) message_body FROM q2"), "01");
        // Persiste o WAL e as páginas sem fechar a sessão nem executar ROLLBACK.
        let mut cat = b.engine.catalog.lock().unwrap();
        b.engine.wal.lock().unwrap().flush().unwrap();
        cat.storage().commit_flush().unwrap();
        std::process::exit(0);
    }

    let mut b = Banco::novo();
    b.enviar("0x01");
    let dir = b.dir.clone();
    let substituto = Engine::open(dir.join("substituto")).unwrap();
    drop(std::mem::replace(&mut b.engine, substituto));
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "receive_apos_queda_reabre_sem_indice_persistido"])
        .env("CASSQL_TESTE_QUEDA_BROKER", &dir).status().unwrap();
    assert!(status.success());
    b.engine = Engine::open(dir).unwrap();
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "01");
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q2"), "");
}

#[test]
#[ignore = "medição manual em release"]
fn mede_receive_top_um_com_vinte_mil_mensagens() {
    for distintas in [false, true] {
        let b = Banco::novo();
        b.carregar(20_000, distintas);
        let inicio = Instant::now();
        b.esvaziar(20_000);
        eprintln!("20 mil mensagens em {} conversas: {:?}", if distintas { 20_000 } else { 1 }, inicio.elapsed());
    }
}

fn outro_banco(b: &Banco, db: &str) {
    b.ver(&format!("CREATE DATABASE {db}; USE {db}; CREATE QUEUE chegada; CREATE SERVICE externo ON QUEUE chegada ([DEFAULT]); GRANT CONNECT TO public;"));
}

#[test]
fn entrega_entre_bancos_e_atomica_em_rollback_e_savepoint() {
    let b = Banco::novo();
    outro_banco(&b, "destino");
    b.ver("USE destino; GRANT SEND ON SERVICE::externo TO public;");
    b.ver("GRANT CONNECT TO public; GRANT SEND ON SERVICE::s1 TO public;");
    let mut origem = b.sessao();
    b.run(&mut origem, &format!("BEGIN TRAN; {ENTRE_BANCOS} SEND ON CONVERSATION @h (0x01); SELECT @h"));
    assert_eq!(b.ver("USE destino; RECEIVE TOP (1) message_body FROM chegada"), "");
    b.run(&mut origem, "ROLLBACK");
    assert_eq!(b.ver("USE destino; SELECT COUNT(*) FROM sys.conversation_endpoints"), "0");
    let h = b.run(&mut origem, &format!("BEGIN TRAN; {ENTRE_BANCOS} SELECT @h"));
    b.run(&mut origem, &format!("SAVE TRAN ponto; DECLARE @h uniqueidentifier = '{h}'; SEND ON CONVERSATION @h (0x02); ROLLBACK TRAN ponto; SEND ON CONVERSATION @h (0x03); COMMIT"));
    assert_eq!(b.ver("USE destino; DECLARE @h uniqueidentifier; RECEIVE TOP (1) @h = conversation_handle FROM chegada; SEND ON CONVERSATION @h (0x04);"), "");
    assert_eq!(b.ver("RECEIVE TOP (1) message_body FROM q1"), "04");
    b.run(&mut origem, &format!("END CONVERSATION '{h}'"));
    assert!(b.ver("USE destino; RECEIVE TOP (1) message_type_name FROM chegada").ends_with("/EndDialog"));
    b.engine.close_session(&mut origem);
}

#[test]
fn destino_ambiguo_e_permissoes_na_transmissao_entre_bancos() {
    let b = Banco::novo();
    outro_banco(&b, "destino");
    outro_banco(&b, "duplicado");
    b.ver(&format!("{ENTRE_BANCOS} SEND ON CONVERSATION @h (0x01)"));
    assert!(b.ver("SELECT transmission_status FROM sys.transmission_queue").contains("ambíguo"));
    let guid = b.ver("SELECT service_broker_guid FROM sys.databases WHERE name = 'destino'");
    b.ver(&format!("DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE s1 TO SERVICE 'externo', '{guid}' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0x02);"));
    assert!(b.ver("SELECT transmission_status FROM sys.transmission_queue").contains("public não tem SEND"));
    b.ver("USE destino; GRANT SEND ON SERVICE::externo TO public;");
    cassql_exec::broker::tick(&b.engine);
    assert_eq!(b.ver("USE destino; RECEIVE TOP (1) message_body FROM chegada"), "02");
    assert_eq!(b.ver("USE duplicado; RECEIVE TOP (1) message_body FROM chegada"), "");
}

#[test]
fn duas_transacoes_em_bancos_opostos_nao_esperam_em_ciclo() {
    let b = Banco::novo();
    outro_banco(&b, "destino");
    b.ver("USE destino; GRANT SEND ON SERVICE::externo TO public;");
    b.ver("GRANT CONNECT TO public; GRANT SEND ON SERVICE::s1 TO public;");
    // Cada transação mantém o DDL do próprio banco e tenta enviar ao banco preso pela outra.
    let mut a = b.sessao();
    let mut z = b.sessao();
    b.run(&mut a, "BEGIN TRAN; ALTER QUEUE q1 WITH STATUS = ON;");
    b.run(&mut z, "USE destino; BEGIN TRAN; ALTER QUEUE chegada WITH STATUS = ON;");
    std::thread::scope(|threads| {
        let ab = threads.spawn(|| b.run(&mut a, &format!("{ENTRE_BANCOS} SEND ON CONVERSATION @h (0x01)")));
        let ba = threads.spawn(|| b.run(&mut z, "DECLARE @h uniqueidentifier; BEGIN DIALOG @h FROM SERVICE externo TO SERVICE 's1' ON CONTRACT [DEFAULT] WITH ENCRYPTION = OFF; SEND ON CONVERSATION @h (0x02);"));
        ab.join().unwrap();
        ba.join().unwrap();
    });
    assert!(b.run(&mut a, "SELECT transmission_status FROM sys.transmission_queue").contains("destino ocupado"));
    assert!(b.run(&mut z, "SELECT transmission_status FROM sys.transmission_queue").contains("destino ocupado"));
    b.run(&mut a, "COMMIT");
    b.run(&mut z, "COMMIT");
    cassql_exec::broker::tick(&b.engine);
    assert_eq!(b.ver("USE destino; RECEIVE message_body FROM chegada"), "01");
    assert_eq!(b.ver("RECEIVE message_body FROM q1"), "02");
    b.engine.close_session(&mut a);
    b.engine.close_session(&mut z);
}

#[test]
fn ddl_de_rota_e_vinculo_tem_catalogo_e_rollback() {
    let b = Banco::novo();
    let mut s = b.sessao();
    assert_eq!(b.run(&mut s, "SELECT address FROM sys.routes WHERE name = 'AutoCreatedLocal'"), "LOCAL");
    b.run(&mut s, "BEGIN TRAN; DROP ROUTE AutoCreatedLocal; CREATE ROUTE r WITH SERVICE_NAME = 's2', LIFETIME = 300, ADDRESS = 'LOCAL'; CREATE REMOTE SERVICE BINDING v TO SERVICE 's2' WITH USER = dbo, ANONYMOUS = ON;");
    assert_eq!(b.run(&mut s, "SELECT name FROM sys.routes"), "r");
    assert_eq!(b.run(&mut s, "SELECT remote_service_name FROM sys.remote_service_bindings"), "s2");
    b.run(&mut s, "ROLLBACK");
    assert_eq!(b.run(&mut s, "SELECT name FROM sys.routes"), "AutoCreatedLocal");
    assert_eq!(b.run(&mut s, "SELECT name FROM sys.remote_service_bindings"), "");
    b.run(&mut s, "CREATE ROUTE r WITH SERVICE_NAME = 's2', LIFETIME = 300, ADDRESS = 'LOCAL'; ALTER ROUTE r WITH LIFETIME = 0; DROP ROUTE AutoCreatedLocal;");
    b.run(&mut s, &format!("{DIALOGO} SEND ON CONVERSATION @h (0x01)"));
    assert!(b.run(&mut s, "SELECT transmission_status FROM sys.transmission_queue").contains("Nenhuma rota ativa"));
    b.run(&mut s, "ALTER ROUTE r WITH LIFETIME = 300");
    cassql_exec::broker::tick(&b.engine);
    assert_eq!(b.run(&mut s, "RECEIVE TOP (1) message_body FROM q2"), "01");
    b.engine.close_session(&mut s);
}

#[test]
fn ddl_do_endpoint_so_e_publicado_no_commit() {
    let b = Banco::vazio();
    let mut s = b.engine.new_session();
    b.run(&mut s, "BEGIN TRAN; CREATE ENDPOINT broker STATE = STARTED AS TCP (LISTENER_PORT = 4022) FOR SERVICE_BROKER (AUTHENTICATION = CERTIFICATE local_tls, ENCRYPTION = REQUIRED ALGORITHM AES)");
    assert!(cassql_exec::broker::network_endpoint(&b.engine).is_none());
    b.run(&mut s, "COMMIT");
    assert_eq!(b.run(&mut s, "SELECT state_desc FROM sys.service_broker_endpoints"), "STARTED");
    assert!(cassql_exec::broker::network_endpoint(&b.engine).is_some());
    b.run(&mut s, "BEGIN TRAN; ALTER ENDPOINT broker STATE = DISABLED; ROLLBACK");
    assert_eq!(b.run(&mut s, "SELECT state_desc FROM sys.service_broker_endpoints"), "STARTED");
    b.run(&mut s, "DROP ENDPOINT broker");
    assert!(cassql_exec::broker::network_endpoint(&b.engine).is_none());
}

#[test]
fn dois_motores_reenviam_sem_duplicar_apos_perder_confirmacao() {
    use cassql_exec::broker::{acknowledge_remote, incoming_remote, outgoing_remote};
    let origem = Banco::novo();
    let mut destino = Banco::novo();
    for banco in [&origem, &destino] {
        banco.ver("USE master; CREATE ENDPOINT e STATE = STARTED AS TCP (LISTENER_PORT = 4022) FOR SERVICE_BROKER (AUTHENTICATION = CERTIFICATE teste, ENCRYPTION = REQUIRED)");
    }
    destino.ver("GRANT CONNECT TO public; GRANT SEND ON SERVICE::s2 TO public;");
    let guid = destino.ver("SELECT service_broker_guid FROM sys.databases WHERE name = 'd'");
    origem.ver(&format!("CREATE ROUTE r WITH SERVICE_NAME = 's2', BROKER_INSTANCE = '{guid}', ADDRESS = 'TCP://127.0.0.1:4022'"));
    origem.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); SEND ON CONVERSATION @h (0x02);"));
    let first = outgoing_remote(&origem.engine, "teste").unwrap().pop().unwrap();
    let receber = |engine: &Engine, bytes: &[u8]| incoming_remote(engine, "teste", first.from, first.to, bytes);
    let mut adiantada: serde_json::Value = serde_json::from_slice(&first.frame).unwrap();
    adiantada["sequence"] = 1.into();
    assert!(receber(&destino.engine, &serde_json::to_vec(&adiantada).unwrap()).is_err());
    assert!(receber(&destino.engine, &first.frame[..first.frame.len() - 1]).is_err());
    assert!(receber(&destino.engine, &vec![b' '; 1024 * 1024 + 1]).is_err());
    destino.ver("DENY SEND ON SERVICE::s2 TO public");
    assert!(receber(&destino.engine, &first.frame).is_err());
    destino.ver("REVOKE SEND ON SERVICE::s2 FROM public; GRANT SEND ON SERVICE::s2 TO public;");
    assert_eq!(destino.ver("SELECT COUNT(*) FROM q2"), "0");
    receber(&destino.engine, &first.frame).unwrap();
    let dir = destino.dir.clone();
    drop(std::mem::replace(&mut destino.engine, Engine::open(dir.join("substituto")).unwrap()));
    destino.engine = Engine::open(dir).unwrap();
    receber(&destino.engine, &first.frame).unwrap();
    acknowledge_remote(&origem.engine, &first, true).unwrap();
    let second = outgoing_remote(&origem.engine, "teste").unwrap().pop().unwrap();
    receber(&destino.engine, &second.frame).unwrap();
    acknowledge_remote(&origem.engine, &second, true).unwrap();
    assert_eq!(destino.ver("RECEIVE message_sequence_number, message_body FROM q2"), "0,01;1,02");
    assert!(outgoing_remote(&origem.engine, "teste").unwrap().is_empty());
}

fn par_remoto() -> (Banco, Banco) {
    let origem = Banco::novo();
    let destino = Banco::novo();
    for (local, outro, alvo) in [(&origem, &destino, "s2"), (&destino, &origem, "s1")] {
        local.ver("USE master; CREATE ENDPOINT e STATE = STARTED AS TCP (LISTENER_PORT = 4022) FOR SERVICE_BROKER (AUTHENTICATION = CERTIFICATE teste, ENCRYPTION = REQUIRED)");
        let guid = outro.ver("SELECT service_broker_guid FROM sys.databases WHERE name = 'd'");
        local.ver(&format!("GRANT CONNECT TO public; GRANT SEND ON SERVICE::s1 TO public; GRANT SEND ON SERVICE::s2 TO public;
            CREATE ROUTE r WITH SERVICE_NAME = '{alvo}', BROKER_INSTANCE = '{guid}', ADDRESS = 'TCP://127.0.0.1:4022'"));
    }
    (origem, destino)
}

#[test]
fn outbox_indexado_nao_le_corpos_em_espera_de_reenvio() {
    use cassql_exec::broker::outgoing_remote_where;
    let (a, _b) = par_remoto();
    a.ver(&format!("{DIALOGO} DECLARE @i int = 0; WHILE @i < 64 BEGIN
        SEND ON CONVERSATION @h (CAST(REPLICATE('x', 9000) AS varbinary(max))); SET @i += 1; END;"));
    assert_eq!(outgoing_remote_where(&a.engine, "teste", 1, |_, _| true).unwrap().len(), 1);
    let antes = a.paginas_visitadas();
    assert!(outgoing_remote_where(&a.engine, "teste", 1, |_, _| false).unwrap().is_empty());
    assert_eq!(a.paginas_visitadas(), antes);
    let sent = outgoing_remote_where(&a.engine, "teste", 1, |_, _| true).unwrap().pop().unwrap();
    assert!(a.paginas_visitadas() - antes < 12, "A leitura deveria buscar só a primeira mensagem e seu endpoint.");
    let antes = a.paginas_visitadas();
    cassql_exec::broker::acknowledge_remote(&a.engine, &sent, true).unwrap();
    assert!(a.paginas_visitadas() - antes < 24, "Confirmar uma mensagem não deveria ler as demais.");
}

#[test]
fn recibo_indexado_bloqueia_replay_depois_da_limpeza_da_conversa() {
    use cassql_exec::broker::{incoming_remote, outgoing_remote};
    let (a, b) = par_remoto();
    let h = a.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); SELECT @h"));
    let first = outgoing_remote(&a.engine, "teste").unwrap().pop().unwrap();
    assert_eq!(drenar_remoto(&a, &b), 1);
    let peer = b.ver("RECEIVE TOP (1) conversation_handle FROM q2");
    a.ver(&format!("END CONVERSATION '{h}'"));
    assert_eq!(drenar_remoto(&a, &b), 1);
    b.ver(&format!("END CONVERSATION '{peer}' WITH CLEANUP"));
    incoming_remote(&b.engine, "teste", first.from, first.to, &first.frame).unwrap();
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.conversation_endpoints"), "0");
    assert_eq!(b.ver("SELECT COUNT(*) FROM q2"), "0");
}

#[test]
fn rejeicao_remota_definitiva_aparece_na_fila_e_transitoria_no_outbox() {
    use cassql_exec::broker::{acknowledge_remote_code, incoming_remote, outgoing_remote};
    for code in [8408, 8430] {
        let (a, b) = par_remoto();
        for (banco, servico) in [(&a, "s1"), (&b, "s2")] {
            banco.ver(&format!("CREATE MESSAGE TYPE m VALIDATION = {}; CREATE CONTRACT c (m SENT BY ANY); {}",
                if code == 8430 && servico == "s2" { "EMPTY" } else { "NONE" },
                if code == 8408 && servico == "s2" { String::new() } else { format!("ALTER SERVICE {servico} (ADD CONTRACT c)") }));
        }
        a.ver(&format!("{} SEND ON CONVERSATION @h MESSAGE TYPE m (0x01); SEND ON CONVERSATION @h MESSAGE TYPE m (0x02);", DIALOGO.replace("[DEFAULT]", "c")));
        let msg = outgoing_remote(&a.engine, "teste").unwrap().pop().unwrap();
        b.ver("DENY SEND ON SERVICE::s2 TO public");
        let receive = || incoming_remote(&b.engine, "teste", msg.from, msg.to, &msg.frame);
        assert!(format!("{:?}", receive().unwrap_err()).contains("229"));
        acknowledge_remote_code(&a.engine, &msg, 229).unwrap();
        assert!(a.ver("SELECT TOP (1) transmission_status FROM sys.transmission_queue ORDER BY message_sequence_number").contains("229: A função public"));
        b.ver("REVOKE SEND ON SERVICE::s2 FROM public; GRANT SEND ON SERVICE::s2 TO public;");
        assert!(format!("{:?}", receive().unwrap_err()).contains(&code.to_string()));
        acknowledge_remote_code(&a.engine, &msg, code).unwrap();
        assert_eq!(a.ver("SELECT COUNT(*) FROM sys.transmission_queue"), "0");
        assert_eq!(a.ver("SELECT state FROM sys.conversation_endpoints"), "ER");
        assert!(a.ver("RECEIVE TOP (1) CAST(message_body AS nvarchar(max)) FROM q1").contains(&format!("<Code>-{code}</Code>")));
        assert_eq!(b.ver("SELECT COUNT(*) FROM q2"), "0");
    }
}

fn drenar_remoto(origem: &Banco, destino: &Banco) -> usize {
    use cassql_exec::broker::{acknowledge_remote, incoming_remote, outgoing_remote};
    for total in 0..10 {
        let Some(msg) = outgoing_remote(&origem.engine, "teste").unwrap().pop() else { return total };
        incoming_remote(&destino.engine, "teste", msg.from, msg.to, &msg.frame).unwrap();
        acknowledge_remote(&origem.engine, &msg, true).unwrap();
    }
    panic!("O outbox não esvaziou");
}

#[test]
fn encerramento_remoto_confirma_sem_reabrir_a_conversa() {
    use cassql_exec::broker::{incoming_remote, outgoing_remote};
    for caso in 0..3 {
        let (a, b) = par_remoto();
        let handle = a.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); SELECT @h"));
        let first = outgoing_remote(&a.engine, "teste").unwrap().pop().unwrap();
        if caso == 2 {
            a.ver(&format!("END CONVERSATION '{handle}' WITH ERROR = 50001 DESCRIPTION = 'fim'"));
            let msg = outgoing_remote(&a.engine, "teste").unwrap().pop().unwrap();
            assert!(matches!(incoming_remote(&b.engine, "teste", msg.from, msg.to, &msg.frame),
                Err(cassql_core::CasError::Sql { number: 8426, .. })));
            cassql_exec::broker::acknowledge_remote_code(&a.engine, &msg, 8426).unwrap();
            let mut wrong: serde_json::Value = serde_json::from_slice(&first.frame).unwrap();
            wrong["dialog"] = uuid::Uuid::new_v4().to_string().into();
            assert!(incoming_remote(&b.engine, "teste", first.from, first.to, &serde_json::to_vec(&wrong).unwrap()).is_err());
            incoming_remote(&b.engine, "teste", first.from, first.to, &first.frame).unwrap();
            assert_eq!(b.ver("SELECT COUNT(*) FROM sys.conversation_endpoints"), "0");
        } else {
            assert_eq!(drenar_remoto(&a, &b), 1);
            let peer = b.ver("RECEIVE TOP (1) conversation_handle FROM q2");
            b.ver(&format!("END CONVERSATION '{peer}'"));
            if caso == 1 {
                a.ver(&format!("SEND ON CONVERSATION '{handle}' (0x02)"));
                assert_eq!(drenar_remoto(&a, &b), 1);
            }
            a.ver(&format!("END CONVERSATION '{handle}'"));
            assert_eq!(drenar_remoto(&a, &b), 1);
            assert_eq!(drenar_remoto(&b, &a), 1);
        }
        assert_eq!(a.ver("SELECT COUNT(*) FROM sys.transmission_queue"), "0");
        assert_eq!(b.ver("SELECT COUNT(*) FROM sys.transmission_queue"), "0");
        assert_eq!(b.ver("SELECT COUNT(*) FROM q2"), "0");
    }
}

#[test]
fn fim_entre_bancos_descarta_pendencias_apos_cleanup_do_destino() {
    let b = Banco::novo();
    outro_banco(&b, "destino");
    b.ver("USE destino; GRANT SEND ON SERVICE::externo TO public;");
    let h = b.ver(&format!("{ENTRE_BANCOS} SEND ON CONVERSATION @h (0x01); SELECT @h"));
    let peer = b.ver("USE destino; RECEIVE TOP (1) conversation_handle FROM chegada");
    b.ver(&format!("USE destino; END CONVERSATION '{peer}' WITH CLEANUP"));
    b.ver(&format!("SEND ON CONVERSATION '{h}' (0x02); END CONVERSATION '{h}'"));
    cassql_exec::broker::tick(&b.engine);
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.transmission_queue"), "0");
}

#[test]
fn erro_e_fim_entram_na_ordem_da_fila_e_alteram_o_estado() {
    for (fim, estado) in [("", "DI"), ("WITH ERROR = 77 DESCRIPTION = 'fim'", "ER")] {
        let b = Banco::novo();
        b.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); END CONVERSATION @h {fim};"));
        assert_eq!(b.ver("SELECT state FROM sys.conversation_endpoints WHERE is_initiator = 0"), estado);
        assert_eq!(b.ver("RECEIVE message_sequence_number FROM q2"), if estado == "ER" { "0;-1" } else { "0;1" });
        if estado == "ER" {
            let b = Banco::novo();
            b.ver(&format!("{DIALOGO} SEND ON CONVERSATION @h (0x01); END CONVERSATION @h {fim};"));
            assert!(b.ver("SELECT CAST(message_body AS nvarchar(max)) FROM q2 WHERE message_sequence_number = -1").contains("<Code>77</Code>"));
        }
    }
}

#[test]
fn mensagem_recusada_notifica_as_duas_pontas_abertas() {
    let b = Banco::novo();
    let h = b.ver(&format!("CREATE MESSAGE TYPE m VALIDATION = NONE; CREATE CONTRACT c (m SENT BY ANY);
        ALTER SERVICE s1 (ADD CONTRACT c); ALTER SERVICE s2 (ADD CONTRACT c); {} SEND ON CONVERSATION @h MESSAGE TYPE m (0x01); SELECT @h",
        DIALOGO.replace("[DEFAULT]", "c")));
    b.ver(&format!("ALTER MESSAGE TYPE m VALIDATION = EMPTY; SEND ON CONVERSATION '{h}' MESSAGE TYPE m (0x02)"));
    assert_eq!(b.ver("SELECT state FROM sys.conversation_endpoints ORDER BY is_initiator"), "ER;ER");
    assert!(b.ver("RECEIVE TOP (1) CAST(message_body AS nvarchar(max)) FROM q1").contains("<Code>-8430</Code>"));
    assert_eq!(b.ver("RECEIVE TOP (1) message_sequence_number FROM q2"), "0");
    assert!(b.ver("RECEIVE TOP (1) CAST(message_body AS nvarchar(max)) FROM q2").contains("<Code>-8499</Code>"));
}

#[test]
fn erro_de_validacao_em_rede_sobrevive_a_perda_da_resposta() {
    use cassql_exec::broker::{acknowledge_remote_code, incoming_remote, outgoing_remote};
    let (a, b) = par_remoto();
    for banco in [&a, &b] {
        banco.ver("CREATE MESSAGE TYPE m VALIDATION = NONE; CREATE CONTRACT c (m SENT BY ANY);
            ALTER SERVICE s1 (ADD CONTRACT c); ALTER SERVICE s2 (ADD CONTRACT c);");
    }
    let h = a.ver(&format!("{} SEND ON CONVERSATION @h MESSAGE TYPE m (0x01); SELECT @h", DIALOGO.replace("[DEFAULT]", "c")));
    assert_eq!(drenar_remoto(&a, &b), 1);
    b.ver("ALTER MESSAGE TYPE m VALIDATION = EMPTY");
    a.ver(&format!("SEND ON CONVERSATION '{h}' MESSAGE TYPE m (0x02)"));
    let msg = outgoing_remote(&a.engine, "teste").unwrap().pop().unwrap();
    for _ in 0..2 {
        assert!(matches!(incoming_remote(&b.engine, "teste", msg.from, msg.to, &msg.frame),
            Err(cassql_core::CasError::Sql { number: 8430, .. })));
    }
    acknowledge_remote_code(&a.engine, &msg, 8430).unwrap();
    for (banco, fila, codigo) in [(&a, "q1", -8430), (&b, "q2", -8499)] {
        assert_eq!(banco.ver("SELECT state FROM sys.conversation_endpoints"), "ER");
        assert_eq!(banco.ver(&format!("SELECT COUNT(*) FROM {fila} WHERE message_sequence_number = -1")), "1");
        assert!(banco.ver(&format!("SELECT CAST(message_body AS nvarchar(max)) FROM {fila} WHERE message_sequence_number = -1"))
            .contains(&format!("<Code>{codigo}</Code>")));
    }
}

#[test]
fn xml_invalido_ou_contrato_inexistente_na_primeira_entrega_so_gera_erro_na_origem() {
    for (aceito, code) in [(true, 9615), (false, 8408)] {
        let b = Banco::novo();
        b.ver(&format!("CREATE MESSAGE TYPE m VALIDATION = WELL_FORMED_XML; CREATE CONTRACT c (m SENT BY ANY);
            ALTER SERVICE s1 (ADD CONTRACT c); {} {} SEND ON CONVERSATION @h MESSAGE TYPE m (N'<a>');",
            if aceito { "ALTER SERVICE s2 (ADD CONTRACT c);" } else { "" }, DIALOGO.replace("[DEFAULT]", "c")));
        assert_eq!(b.ver("SELECT state FROM sys.conversation_endpoints"), "ER");
        assert_eq!(b.ver("SELECT COUNT(*) FROM q2"), "0");
        assert!(b.ver("SELECT CAST(message_body AS nvarchar(max)) FROM q1 WHERE message_sequence_number = -1").contains(&format!("<Code>-{code}</Code>")));
    }
}

#[test]
fn timer_e_prazo_usam_sequencias_de_sistema_distintas() {
    let b = Banco::novo();
    b.ver(&format!("{} SEND ON CONVERSATION @h (0x01); BEGIN CONVERSATION TIMER (@h) TIMEOUT = 0;",
        DIALOGO.replace("ENCRYPTION = OFF", "ENCRYPTION = OFF, LIFETIME = 2")));
    cassql_exec::broker::tick(&b.engine);
    std::thread::sleep(Duration::from_millis(2100));
    cassql_exec::broker::tick(&b.engine);
    assert_eq!(b.ver("RECEIVE TOP (1) message_sequence_number FROM q1"), "-2");
    assert!(b.ver("SELECT CAST(message_body AS nvarchar(max)) FROM q1 WHERE message_sequence_number = -1").contains("<Code>-8489</Code>"));
}

#[test]
fn permissao_de_rota_e_so_de_banco_como_a_de_fila() {
    let b = Banco::novo();
    b.ver("CREATE USER u WITHOUT LOGIN; CREATE TABLE dbo.t (id int)");
    for p in ["CREATE QUEUE", "CREATE ROUTE", "ALTER ANY ROUTE", "CREATE REMOTE SERVICE BINDING", "ALTER ANY REMOTE SERVICE BINDING"] {
        b.ver(&format!("GRANT {p} TO u"));
        let erro = b.engine.execute_in_session_strict(&mut b.sessao(), &format!("GRANT {p} ON dbo.t TO u")).unwrap_err();
        assert!(matches!(erro, cassql_core::CasError::Sql { number: 4606, .. }), "{p}: {erro}");
    }
}
