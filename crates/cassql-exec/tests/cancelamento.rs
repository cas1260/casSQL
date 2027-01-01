//! Cancelar do cliente (ATTENTION) no meio de um lote: nada depois dele roda, como no SQL Server 2025.
//! O pedido é por spid no processo inteiro: os testes daqui não rodam ao mesmo tempo, e o arquivo separado os afasta dos outros.

use cassql_core::det;
use cassql_exec::{classify_error, Engine, SessionState};
use cassql_types::cancel;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

static UM_POR_VEZ: Mutex<()> = Mutex::new(());

struct Banco {
    engine: Arc<Engine>,
    dir: std::path::PathBuf,
    _vez: MutexGuard<'static, ()>,
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Banco {
    fn novo() -> Self {
        let vez = UM_POR_VEZ.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("cassql_cancelamento_{}", uuid::Uuid::new_v4()));
        let b = Self { engine: Arc::new(Engine::open(dir.clone()).unwrap()), dir, _vez: vez };
        for sql in ["CREATE TABLE t(id int)", "CREATE TABLE g(id int)", "CREATE TABLE d(id int)", "CREATE PROCEDURE p AS BEGIN INSERT t VALUES (1); WAITFOR DELAY '00:00:20'; INSERT t VALUES (2); END",
            "CREATE TRIGGER td ON d AFTER INSERT AS BEGIN WAITFOR DELAY '00:00:20'; INSERT t VALUES (1); END"] {
            b.engine.execute_in_session_strict(&mut b.engine.new_session(), sql).unwrap();
        }
        b
    }

    fn ver(&self, s: &mut SessionState, sql: &str) -> String {
        self.engine.execute_in_session_strict(s, sql).unwrap().rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";")
    }

    /// Roda o lote, pede o cancelamento quando `pronto` devolve verdadeiro e devolve o número do erro (0: terminou).
    fn cancelar(&self, s: &mut SessionState, sql: &str, pronto: impl Fn(&Engine) -> bool + Send + 'static) -> i32 {
        let (engine, spid) = (self.engine.clone(), s.session_id);
        cancel::clear(spid);
        let quem = std::thread::spawn(move || {
            let inicio = Instant::now();
            while !pronto(&engine) && inicio.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(1));
            }
            cancel::request(spid);
        });
        let inicio = Instant::now();
        let r = self.engine.execute_in_session(s, sql);
        quem.join().unwrap();
        cancel::clear(spid);
        assert!(inicio.elapsed() < Duration::from_secs(15), "{sql}: {:?}", inicio.elapsed());
        r.map_or_else(|e| classify_error(&e).0, |_| 0)
    }
}

fn depois_de(ms: u64) -> impl Fn(&Engine) -> bool + Send + 'static {
    let inicio = Instant::now();
    move |_| inicio.elapsed() >= Duration::from_millis(ms)
}

#[test]
fn cancelamento_desfaz_output_temporario_depois_da_gravacao() {
    let b = Banco::novo();
    let mut admin = b.engine.new_session();
    b.ver(&mut admin, "CREATE TRIGGER td_update ON d AFTER UPDATE AS WAITFOR DELAY '00:00:20'");
    // Coloca uma linha sem disparar o gatilho de INSERT usado pelos demais testes.
    b.ver(&mut admin, "DROP TRIGGER td; INSERT d VALUES(1)");
    for (inicio, contagem) in [("", "0"), ("BEGIN TRAN", "1")] {
        for alvo in ["#o", "@o"] {
            let mut s = b.engine.new_session();
            let criar = if alvo == "#o" { "CREATE TABLE #o(id int)" } else { "DECLARE @o TABLE(id int)" };
            b.ver(&mut s, &format!("{criar}; INSERT {alvo} VALUES(9)"));
            if !inicio.is_empty() { b.ver(&mut s, inicio); }
            let sql = format!("UPDATE d SET id=2 OUTPUT inserted.id INTO {alvo}");
            assert_eq!(b.cancelar(&mut s, &sql, depois_de(150)), 3617);
            let linhas = &s.temp_tables[alvo].1;
            assert_eq!(linhas.len(), 1);
            assert_eq!(linhas[0][0].to_string_repr(), "9");
            assert_eq!(b.ver(&mut s, "SELECT id, @@TRANCOUNT FROM d"), format!("1,{contagem}"));
            b.engine.close_session(&mut s);
        }
    }
}

#[test]
fn cancelamento_interrompe_dml_temporario_sem_publicar() {
    let b = Banco::novo();
    let digito = "(VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9))";
    let fonte = ["a", "b", "c", "d", "e"].map(|alias| format!("{digito} AS {alias}(n)")).join(" CROSS JOIN ");
    for inicio in ["", "BEGIN TRAN"] {
        for alvo in ["#t", "@t"] {
            let mut s = b.engine.new_session();
            let criar = if alvo == "#t" { "CREATE TABLE #t(i int)" } else { "DECLARE @t TABLE(i int)" };
            b.ver(&mut s, &format!("{criar}; INSERT {alvo} SELECT CAST(1 AS int) FROM {fonte}"));
            if !inicio.is_empty() { b.ver(&mut s, inicio); }
            let filtro = "ABS(i)+ABS(i)+ABS(i)+ABS(i)=4";
            for sql in [format!("UPDATE {alvo} SET i=i+1 WHERE {filtro}"), format!("DELETE {alvo} WHERE {filtro}"),
                format!("MERGE {alvo} AS t USING (SELECT 2 AS i UNION ALL SELECT 3 UNION ALL SELECT 4 \
                    UNION ALL SELECT 5 UNION ALL SELECT 6) AS s ON t.i=s.i \
                    WHEN MATCHED THEN UPDATE SET i=3;")] {
                assert_eq!(b.cancelar(&mut s, &sql, depois_de(30)), 3617, "{sql}");
                let linhas = &s.temp_tables[alvo].1;
                assert_eq!(linhas.len(), 100_000);
                assert!(linhas.iter().all(|row| row[0].to_i64().unwrap() == 1));
            }
            b.engine.close_session(&mut s);
        }
    }
}

/// Lote, linhas de `t` que ficam, @@TRANCOUNT e XACT_STATE() no lote seguinte.
#[test]
fn nada_roda_depois_do_cancelamento() {
    let b = Banco::novo();
    const W: &str = "WAITFOR DELAY '00:00:20'";
    let mut errados = Vec::new();
    for (sql, linhas, transacao) in [
        (format!("{W}; INSERT t VALUES (1)"), "", "0,0"),
        (format!("BEGIN TRY {W}; INSERT t VALUES (1) END TRY BEGIN CATCH INSERT t VALUES (2) END CATCH; INSERT t VALUES (3)"), "", "0,0"),
        (format!("BEGIN TRY {W} END TRY BEGIN CATCH INSERT t VALUES (2) END CATCH"), "", "0,0"),
        (format!("BEGIN TRY {W} END TRY BEGIN CATCH END CATCH; INSERT t VALUES (3)"), "", "0,0"),
        (format!("IF 1 = 1 BEGIN {W} END; INSERT t VALUES (1)"), "", "0,0"),
        ("EXEC p; INSERT t VALUES (3)".into(), "1", "0,0"),
        ("EXEC ('WAITFOR DELAY ''00:00:20''; INSERT t VALUES (1)'); INSERT t VALUES (2)".into(), "", "0,0"),
        ("EXEC sp_executesql N'WAITFOR DELAY ''00:00:20''; INSERT t VALUES (1)'; INSERT t VALUES (2)".into(), "", "0,0"),
        ("DECLARE @i int = 0, @j int; WHILE @i < 9000 BEGIN SET @j = 0; WHILE @j < 9000 SET @j += 1; SET @i += 1 END; INSERT t VALUES (1)".into(), "", "0,0"),
        ("INSERT d VALUES (1); INSERT t VALUES (2)".into(), "", "0,0"),
        (format!("BEGIN TRAN; INSERT t VALUES (1); {W}; INSERT t VALUES (2); COMMIT"), "1", "1,1"),
        (format!("SET XACT_ABORT ON; BEGIN TRAN; INSERT t VALUES (1); {W}; INSERT t VALUES (2); COMMIT"), "", "0,0"),
        (format!("BEGIN TRY BEGIN TRAN; INSERT t VALUES (1); {W}; COMMIT END TRY BEGIN CATCH ROLLBACK; INSERT t VALUES (2) END CATCH"), "1", "1,1"),
    ] {
        b.engine.execute_in_session_strict(&mut b.engine.new_session(), "DELETE t").unwrap();
        let mut s = b.engine.new_session();
        let numero = b.cancelar(&mut s, &sql, depois_de(150));
        // O lote seguinte da mesma sessão roda inteiro.
        let ficou = (numero, b.ver(&mut s, "WAITFOR DELAY '00:00:00.060'; SELECT id FROM t ORDER BY id"), b.ver(&mut s, "SELECT @@TRANCOUNT, XACT_STATE()"));
        if ficou != (3617, linhas.to_string(), transacao.to_string()) {
            errados.push(format!("{sql}: {ficou:?}"));
        }
        b.engine.close_session(&mut s);
    }
    // Procedure chamada por RPC, com a transação aberta antes.
    for (liga, linhas, transacao) in [("OFF", "0;1", "1,1"), ("ON", "", "0,0")] {
        b.engine.execute_in_session_strict(&mut b.engine.new_session(), "DELETE t").unwrap();
        let mut s = b.engine.new_session();
        b.ver(&mut s, &format!("SET XACT_ABORT {liga}; BEGIN TRAN; INSERT t VALUES (0)"));
        let spid = s.session_id;
        let quem = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel::request(spid);
        });
        let r = b.engine.execute_rpc(&mut s, "p", &[]);
        quem.join().unwrap();
        cancel::clear(spid);
        let ficou = (r.map_or_else(|e| classify_error(&e).0, |_| 0), b.ver(&mut s, "SELECT id FROM t ORDER BY id"), b.ver(&mut s, "SELECT @@TRANCOUNT, XACT_STATE()"));
        if ficou != (3617, linhas.to_string(), transacao.to_string()) {
            errados.push(format!("RPC, XACT_ABORT {liga}: {ficou:?}"));
        }
        b.engine.close_session(&mut s);
    }
    assert!(errados.is_empty(), "{}", errados.join("\n"));
    assert_eq!(b.ver(&mut b.engine.new_session(), "SELECT COUNT(*) FROM d"), "0");
}

/// Laço sem fim não tem limite de voltas: param o cancelamento e o KILL, e nada mais do lote roda.
#[test]
fn laco_sem_fim_para_por_cancelamento_e_kill() {
    let b = Banco::novo();
    let mut errados = Vec::new();
    for laco in ["DECLARE @i int; WHILE 1 = 1 SET @i = 0", "WHILE 1 = 1 CONTINUE", "volta: GOTO volta", "WHILE 1 = 1 PRINT 'x'", "WHILE 1 = 1 BEGIN BEGIN TRY WHILE 1 = 1 CONTINUE END TRY BEGIN CATCH END CATCH END"] {
        let sql = format!("{laco}; INSERT t VALUES (1)");
        // O laço com PRINT bate no limite de mensagens do lote (701) se o pedido demora.
        let espera = if laco.contains("PRINT") { 300 } else { 1500 };
        for (como, esperado) in [("cancelamento", 3617), ("KILL", 596)] {
            let mut s = b.engine.new_session();
            let numero = if como == "KILL" {
                let (engine, spid) = (b.engine.clone(), s.session_id);
                let quem = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(espera));
                    engine.diag.kill_session(spid.into());
                });
                let r = b.engine.execute_in_session(&mut s, &sql);
                quem.join().unwrap();
                r.map_or_else(|e| classify_error(&e).0, |_| 0)
            } else {
                b.cancelar(&mut s, &sql, depois_de(espera))
            };
            b.engine.close_session(&mut s);
            let linhas = b.ver(&mut b.engine.new_session(), "SELECT COUNT(*) FROM t; DELETE t");
            if (numero, linhas.as_str()) != (esperado, "0") {
                errados.push(format!("{como}, {sql}: {numero}, {linhas} linha(s)"));
            }
        }
    }
    assert!(errados.is_empty(), "{}", errados.join("\n"));
}

/// O pedido chega no meio da gravação: ela para na linha seguinte, é desfeita, e o resto do lote não roda.
#[test]
fn cancelamento_durante_gravacao_grande() {
    let b = Banco::novo();
    for (antes, linhas, transacao) in [("INSERT t VALUES (1)", "1", "0,0"), ("BEGIN TRAN; INSERT t VALUES (1)", "1", "1,1")] {
        b.engine.execute_in_session_strict(&mut b.engine.new_session(), "DELETE t").unwrap();
        let mut s = b.engine.new_session();
        let spid = s.session_id as i32;
        // O WAITFOR marca o começo da gravação: o pedido sai com parte das linhas já gravada.
        let sql = format!("{antes}; WAITFOR DELAY '00:00:00.200'; INSERT g SELECT value FROM GENERATE_SERIES(1, 60000); INSERT t VALUES (2)");
        let inicio = Instant::now();
        let numero = b.cancelar(&mut s, &sql, move |e| e.diag.has_session(spid) && inicio.elapsed() > Duration::from_millis(600));
        assert_eq!(numero, 3617);
        assert_eq!(b.ver(&mut s, "SELECT id FROM t ORDER BY id"), linhas, "{antes}");
        assert_eq!(b.ver(&mut s, "SELECT COUNT(*) FROM g"), "0", "{antes}");
        assert_eq!(b.ver(&mut s, "SELECT @@TRANCOUNT, XACT_STATE()"), transacao, "{antes}");
        b.engine.close_session(&mut s);
    }
}

/// UPDATE, DELETE e TRUNCATE parados no meio devolvem as linhas já alteradas.
#[test]
fn cancelamento_desfaz_alteracao_pela_metade() {
    let b = Banco::novo();
    let mut s = b.engine.new_session();
    b.ver(&mut s, "INSERT g SELECT value FROM GENERATE_SERIES(1, 20000)");
    for (inicio, contagem) in [("", "0"), ("BEGIN TRAN", "1")] {
        if !inicio.is_empty() { b.ver(&mut s, inicio); }
        for sql in ["UPDATE g SET id = id + 1", "DELETE g", "TRUNCATE TABLE g"] {
            assert_eq!(b.cancelar(&mut s, sql, depois_de(300)), 3617, "{inicio} {sql}");
            assert_eq!(b.ver(&mut s, "SELECT COUNT(*), SUM(id), @@TRANCOUNT FROM g"), format!("20000,200010000,{contagem}"), "{inicio} {sql}");
        }
    }
    b.engine.close_session(&mut s);
}

/// A aplicação do log do Raft é igual em todos os nós: um pedido local não muda nada nela.
#[test]
fn raft_ignora_o_cancelamento() {
    let b = Banco::novo();
    let mut s = b.engine.new_session();
    cancel::request(s.session_id);
    let r = det::scope(det::DetSeed::fresh(), || b.engine.execute_in_session(&mut s, "INSERT t VALUES (1); BEGIN TRY INSERT t VALUES (2) END TRY BEGIN CATCH INSERT t VALUES (9) END CATCH; INSERT t VALUES (3)"));
    let fora = b.engine.execute_in_session(&mut s, "INSERT t VALUES (4)");
    cancel::clear(s.session_id);
    r.unwrap();
    assert_eq!(classify_error(&fora.unwrap_err()).0, 3617);
    assert_eq!(b.ver(&mut s, "SELECT id FROM t ORDER BY id"), "1;2;3");
}
