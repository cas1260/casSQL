//! O 1205 encerra a transação da vítima, como no SQL Server 2025: quem repete a transação não perde o que grava depois.

use cassql_exec::{finalize_error, Engine, ExecEvent, ExecResult, SessionState};
use cassql_types::SqlValue;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn pasta(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("cassql_deadlock_{tag}_{}", uuid::Uuid::new_v4()))
}

fn copiar(de: &Path, para: &Path) {
    std::fs::create_dir_all(para).unwrap();
    for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        let destino = para.join(item.file_name());
        if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
    }
}

/// O que o cliente recebe: linhas e números de erro, na ordem. O 3621 só acompanha outro erro.
fn recebido(s: &mut SessionState, r: cassql_core::CasResult<ExecResult>) -> (String, Vec<i32>) {
    let r = r.unwrap_or_else(|e| finalize_error(s, &e));
    let linhas = r.result_sets.iter().flat_map(|set| &set.rows).map(|row| row.iter().map(SqlValue::to_string_repr).collect::<Vec<_>>().join(","));
    let erros = r.events.iter().filter_map(|e| match e {
        ExecEvent::Error(e) if e.number != 3621 => Some(e.number),
        _ => None,
    });
    (linhas.collect::<Vec<_>>().join("|"), erros.collect())
}

fn lote(e: &Engine, s: &mut SessionState, sql: &str) -> (String, Vec<i32>) {
    let r = e.execute_in_session(s, sql);
    recebido(s, r)
}

fn ok(e: &Engine, s: &mut SessionState, sql: &str) -> String {
    let (linhas, erros) = lote(e, s, sql);
    assert!(erros.is_empty(), "{sql}: {erros:?}");
    linhas
}

#[test]
fn xact_abort_em_try_condena() {
    let dir = pasta("xact_abort_try");
    let e = Engine::open(dir.clone()).unwrap();
    let mut s = e.new_session();
    ok(&e, &mut s, "CREATE TABLE t(id int); CREATE TABLE u(id int PRIMARY KEY NOT NULL); INSERT u VALUES(1); \
        CREATE TABLE f(id int REFERENCES u(id)); CREATE TABLE g(id int)");
    ok(&e, &mut s, "CREATE TRIGGER falha_g ON g AFTER INSERT AS RAISERROR('gatilho',16,1)");
    ok(&e, &mut s, "CREATE PROCEDURE liga AS SET XACT_ABORT ON; INSERT u VALUES(1)");
    ok(&e, &mut s, "CREATE PROCEDURE dup AS INSERT u VALUES(1)");
    let catch = "BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE(); \
        BEGIN TRY INSERT t VALUES(2); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; \
        BEGIN TRY COMMIT; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; ROLLBACK; END CATCH";
    for (cmd, numero, xact_abort) in [
        ("INSERT u VALUES(1)", 2627, "ON"), ("INSERT u VALUES(NULL)", 515, "ON"), ("INSERT f VALUES(9)", 547, "ON"),
        ("SELECT 1/0", 8134, "ON"), ("SELECT CAST('x' AS int)", 245, "ON"),
        ("THROW 50001,'x',1", 50001, "ON"), ("RAISERROR('x',16,1)", 50000, "ON"),
        ("EXEC('INSERT u VALUES(1)')", 2627, "ON"), ("EXEC sp_executesql N'INSERT u VALUES(1)'", 2627, "ON"),
        ("EXEC dup", 2627, "ON"), ("EXEC liga", 2627, "OFF"), ("INSERT g VALUES(1)", 50000, "ON"),
        ("BEGIN TRY INSERT u VALUES(1); END TRY BEGIN CATCH THROW; END CATCH", 2627, "ON"),
    ] {
        let texto = format!("SET XACT_ABORT {xact_abort}; BEGIN TRAN; INSERT t VALUES(1); BEGIN TRY {cmd}; END TRY {catch}");
        assert_eq!(lote(&e, &mut s, &texto), (format!("{numero},-1|3930|3930"), vec![]), "{cmd}");
        assert_eq!(ok(&e, &mut s, "SELECT COUNT(*) FROM t"), "0");
    }
    assert_eq!(lote(&e, &mut s, "SET XACT_ABORT ON; BEGIN TRAN; BEGIN TRY INSERT u VALUES(1); END TRY BEGIN CATCH SELECT XACT_STATE(); END CATCH"),
        ("-1".into(), vec![3998]));
    assert_eq!(ok(&e, &mut s, "BEGIN TRY INSERT u VALUES(1); END TRY BEGIN CATCH SELECT XACT_STATE(); END CATCH"), "0");
    assert_eq!(ok(&e, &mut s, "SET XACT_ABORT OFF; BEGIN TRAN; BEGIN TRY INSERT u VALUES(1); END TRY BEGIN CATCH SELECT XACT_STATE(); END CATCH; COMMIT"), "1");
    ok(&e, &mut s, "INSERT t VALUES(9)");
    let copia = pasta("xact_abort_try_copia");
    copiar(&dir, &copia);
    let recuperado = Engine::open(copia.clone()).unwrap();
    assert_eq!(ok(&recuperado, &mut recuperado.new_session(), "SELECT id FROM t"), "9");
    drop((e, recuperado));
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(copia);
}

fn na_fila(e: &Engine) {
    let limite = Instant::now() + Duration::from_secs(60);
    loop {
        let lm = e.txn.lock().unwrap().lock_manager().clone();
        if lm.active_locks().iter().any(|l| l.status != cassql_txn::LockStatus::Grant) {
            return;
        }
        assert!(Instant::now() < limite, "ninguém esperou");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A outra sessão do ciclo. Mudou mais linhas, então a vítima é sempre quem fecha o ciclo.
struct Outra {
    e: Arc<Engine>,
    espera: std::thread::JoinHandle<(SessionState, (String, Vec<i32>), Instant)>,
}

impl Outra {
    fn nova(e: &Arc<Engine>, preparo: &str, espera: &'static str) -> Self {
        let mut s = e.new_session();
        ok(e, &mut s, preparo);
        let motor = e.clone();
        let espera = std::thread::spawn(move || {
            let r = lote(&motor, &mut s, espera);
            (s, r, Instant::now())
        });
        na_fila(e);
        Self { e: e.clone(), espera }
    }

    /// Anda sem que a vítima feche a conexão. Devolve quando andou.
    fn anda(self, caso: &str) -> Instant {
        let limite = Instant::now() + Duration::from_secs(1);
        while !self.espera.is_finished() {
            assert!(Instant::now() < limite, "{caso}: a outra sessão continua presa depois do lote da vítima");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (mut s, r, quando) = self.espera.join().unwrap();
        assert!(r.1.is_empty(), "{caso}: {:?}", r.1);
        ok(&self.e, &mut s, "COMMIT");
        self.e.close_session(&mut s);
        quando
    }
}

fn base(tag: &str) -> (PathBuf, Arc<Engine>) {
    let dir = pasta(tag);
    let e = Arc::new(Engine::open(dir.clone()).unwrap());
    let mut s = e.new_session();
    for sql in ["CREATE TABLE p(id int NOT NULL PRIMARY KEY)", "CREATE TABLE q(id int)", "CREATE SEQUENCE dbo.sq START WITH 1", "CREATE USER leitor WITHOUT LOGIN",
        "CREATE PROCEDURE dbo.trava AS INSERT p VALUES (1)"] {
        ok(&e, &mut s, sql);
    }
    e.close_session(&mut s);
    (dir, e)
}

const PREPARO: &str = "BEGIN TRANSACTION; INSERT p VALUES (1), (10), (11)";
const ESPERA: &str = "INSERT p VALUES (2)";

#[test]
fn applock_fora_de_transacao_entra_no_ciclo() {
    let (dir, e) = base("applock_sessao");
    let mut s = e.new_session();
    ok(&e, &mut s, "SET DEADLOCK_PRIORITY LOW; BEGIN TRAN; INSERT p VALUES (2)");
    let outra = Outra::nova(&e,
        "EXEC sp_getapplock 'prova', 'Exclusive', 'Session'; BEGIN TRAN",
        "INSERT p VALUES (2)");
    assert_eq!(ok(&e, &mut s, "DECLARE @r int; EXEC @r = sp_getapplock 'prova', 'Exclusive'; SELECT @r"), "-3");
    ok(&e, &mut s, "ROLLBACK");
    outra.anda("applock retido pela sessão");
    e.close_session(&mut s);
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn leitura_que_espera_alter_entra_no_ciclo() {
    let (dir, e) = base("leitura_alter");
    let mut s = e.new_session();
    ok(&e, &mut s, "SET DEADLOCK_PRIORITY LOW; BEGIN TRAN; INSERT p VALUES (2)");
    let outra = Outra::nova(&e, "BEGIN TRAN; ALTER TABLE q ADD v int", "INSERT p VALUES (2)");
    assert_eq!(lote(&e, &mut s, "SELECT COUNT(*) FROM q"), (String::new(), vec![1205]));
    outra.anda("leitura espera ALTER");
    e.close_session(&mut s);
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn prioridade_escolhe_a_vitima() {
    for (prioridade, vitima) in [("", true), ("SET DEADLOCK_PRIORITY LOW", true), ("SET DEADLOCK_PRIORITY HIGH", false)] {
        let (dir, e) = base("prioridade");
        let mut s = e.new_session();
        ok(&e, &mut s, "BEGIN TRAN; INSERT p VALUES (2)");
        ok(&e, &mut s, prioridade);
        let outra = Outra::nova(&e, PREPARO, ESPERA);
        let (_, erros) = lote(&e, &mut s, "INSERT p VALUES (1)");
        if vitima {
            assert_eq!(erros, [1205], "{prioridade}");
            outra.anda(prioridade);
        } else {
            assert!(erros.is_empty(), "{erros:?}");
            let (mut sessao, (_, erros), _) = outra.espera.join().unwrap();
            assert_eq!(erros, [1205]);
            e.close_session(&mut sessao);
            ok(&e, &mut s, "COMMIT");
        }
        e.close_session(&mut s);
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn prioridade_e_exibida_e_restaurada_no_fim_da_procedure() {
    let (dir, e) = base("escopo_prioridade");
    let mut s = e.new_session();
    let mut observador = e.new_session();
    let ver = "SELECT deadlock_priority FROM sys.dm_exec_sessions WHERE session_id = @@SPID";
    ok(&e, &mut s, &format!("CREATE PROCEDURE dbo.prioridade AS SET DEADLOCK_PRIORITY HIGH; {ver}"));
    assert_eq!(ok(&e, &mut s, &format!("DECLARE @p int = -10; SET DEADLOCK_PRIORITY @p; EXEC dbo.prioridade; {ver}")), "5|-10");
    assert_eq!(ok(&e, &mut observador, &format!("SELECT deadlock_priority FROM sys.dm_exec_sessions WHERE session_id = {}", s.session_id)), "-10");
    for invalido in ["ON", "11", "-11", "@inexistente"] {
        assert_eq!(lote(&e, &mut s, &format!("SET DEADLOCK_PRIORITY {invalido}")).1, [102]);
    }
    e.close_session(&mut s);
    e.close_session(&mut observador);
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// O programa recebe o 1205, repete a transação e grava outra linha sem transação. As duas ficam, também depois de fechar a conexão e
/// de uma queda. Dentro do CATCH a transação só lê, e o lote que a deixa aberta termina em 3998. Tudo medido no SQL Server 2025.
#[test]
fn transacao_condenada_nao_grava_por_comando_administrativo() {
    let dir = pasta("xact_abort_admin");
    let e = Engine::open(dir.clone()).unwrap();
    let mut s = e.new_session();
    ok(&e, &mut s, "CREATE TABLE t(id int IDENTITY PRIMARY KEY, v int); INSERT t(v) VALUES(1); CREATE DATABASE d");
    let senha = cassql_auth::AuthManager::generate_random_sa_password().replace('\'', "''");
    let login = format!("EXEC sp_addlogin 'login_prova', '{senha}'");
    let chave = format!("CREATE MASTER KEY ENCRYPTION BY PASSWORD='{senha}'");
    let backup = dir.join("dispositivo.bak").display().to_string().replace('\'', "''");
    let dispositivo = format!("EXEC sp_addumpdevice 'disk', 'dispositivo_prova', '{backup}'");
    let comandos = [
        "ALTER DATABASE d SET READ_ONLY", "EXEC sp_renamedb 'd', 'd_renomeado'", "DBCC CHECKIDENT('t', RESEED, 99)",
        "EXEC sp_addextendedproperty 'propriedade_prova', 'valor'", &dispositivo, &chave, &login,
        "EXEC sp_addrole 'papel_prova'", "EXEC sp_configure 'show advanced options', 1", "RECONFIGURE",
        "EXEC msdb.dbo.sp_add_job @job_name='trabalho_prova'",
    ];
    for cmd in comandos {
        let numero = if cmd.starts_with("ALTER DATABASE ") { 226 } else { 3930 };
        let sql = format!("SET XACT_ABORT ON; BEGIN TRAN; BEGIN TRY THROW 50000,'condenar',1; END TRY BEGIN CATCH \
            BEGIN TRY {cmd}; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE(); END CATCH; ROLLBACK; END CATCH");
        assert_eq!(lote(&e, &mut s, &sql), (format!("{numero},-1"), vec![]), "comando: {}", cmd.split_whitespace().take(2).collect::<Vec<_>>().join(" "));
    }
    let leituras = "SET XACT_ABORT ON; BEGIN TRAN; BEGIN TRY THROW 50000,'condenar',1; END TRY BEGIN CATCH \
        DBCC CHECKIDENT('t', NORESEED); EXEC sp_configure 'show advanced options'; SELECT XACT_STATE(); ROLLBACK; END CATCH";
    assert!(ok(&e, &mut s, leituras).ends_with("|-1"));
    let verificar = |e: &Engine, s: &mut SessionState, identidade| {
        assert_eq!(ok(e, s, "SELECT is_read_only FROM sys.databases WHERE name='d'"), "0");
        assert_eq!(ok(e, s, "SELECT COUNT(*) FROM sys.extended_properties WHERE name='propriedade_prova'"), "0");
        assert_eq!(ok(e, s, "SELECT COUNT(*) FROM sys.server_principals WHERE name='login_prova'"), "0");
        assert_eq!(ok(e, s, "SELECT COUNT(*) FROM sys.database_principals WHERE name='papel_prova'"), "0");
        assert_eq!(ok(e, s, "SELECT COUNT(*) FROM msdb.dbo.sysjobs WHERE name='trabalho_prova'"), "0");
        assert_eq!(ok(e, s, "SELECT IDENT_CURRENT('t')"), identidade);
    };
    verificar(&e, &mut s, "1");
    let copia = pasta("xact_abort_admin_copia");
    copiar(&dir, &copia);
    let recuperado = Engine::open(copia.clone()).unwrap();
    verificar(&recuperado, &mut recuperado.new_session(), "1000");
    for cmd in comandos {
        let sql = if cmd.starts_with("ALTER DATABASE ") { cmd.to_string() } else { format!("BEGIN TRAN; {cmd}; COMMIT") };
        let r = e.execute_in_session_strict(&mut s, &sql);
        assert!(r.is_ok(), "comando saudável: {}: {:?}", cmd.split_whitespace().take(2).collect::<Vec<_>>().join(" "), r.err().map(|err| cassql_exec::classify_error(&err).0));
    }
    drop((e, recuperado));
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(copia);
}

#[test]
fn vitima_que_repete_a_transacao_nao_perde_o_que_grava() {
    let mut errados = Vec::new();
    for (caso, linhas, erros) in [
        ("INSERT p VALUES (1)", "", &[1205][..]),
        ("INSERT p VALUES (1); INSERT q VALUES (1)", "", &[1205]),
        ("SET XACT_ABORT ON; INSERT p VALUES (1)", "", &[1205]),
        ("EXEC dbo.trava; INSERT q VALUES (1)", "", &[1205]),
        ("EXEC ('INSERT p VALUES (1)'); INSERT q VALUES (1)", "", &[1205]),
        ("{T} SELECT ERROR_NUMBER(), @@TRANCOUNT, XACT_STATE() END CATCH", "1205,1,-1", &[3998]),
        ("{T} SELECT ERROR_NUMBER(), @@TRANCOUNT, XACT_STATE() END CATCH; SELECT 6", "1205,1,-1|6", &[3998]),
        ("{T} IF @@TRANCOUNT > 0 ROLLBACK END CATCH", "", &[]),
        ("{T} SELECT COUNT(*) FROM q; ROLLBACK; SELECT @@TRANCOUNT END CATCH", "0|0", &[]),
        ("{T} DECLARE @v int = 3; SET @v = @v + 1; SELECT @v; ROLLBACK END CATCH", "4", &[]),
        ("{T} SELECT NEXT VALUE FOR dbo.sq; ROLLBACK END CATCH", "1", &[]),
        ("{T} EXEC ('SELECT @@TRANCOUNT, XACT_STATE()'); SELECT XACT_STATE(); ROLLBACK END CATCH", "1,-1|-1", &[]),
        ("{T} EXEC sp_executesql N'SELECT XACT_STATE()'; ROLLBACK END CATCH", "-1", &[]),
        ("DECLARE @t TABLE(a int); {T} INSERT @t VALUES (9); SELECT a FROM @t; ROLLBACK END CATCH; SELECT a FROM @t", "9|9", &[]),
        ("{T} THROW END CATCH; SELECT 6", "", &[1205]),
        ("{T} RAISERROR('x', 16, 1); SELECT 5 END CATCH; SELECT 6", "5|6", &[50000, 3998]),
        ("{T} BEGIN TRY INSERT q VALUES (9) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH; SELECT 5 END CATCH; SELECT 6", "3930,-1|5|6", &[3998]),
        ("{T} INSERT q VALUES (9) END CATCH", "", &[3930, 3998]),
        ("{T} INSERT q VALUES (9); SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} UPDATE q SET id = 9; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} DELETE q; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} TRUNCATE TABLE q; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} EXEC ('INSERT q VALUES (9)'); SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} COMMIT; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} BEGIN TRANSACTION; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} SAVE TRANSACTION s; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} CREATE TABLE z(a int); SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} ALTER TABLE q ADD n int; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        // No SQL Server vêm mais dois 3930 e um 15225, de dentro da procedure.
        ("{T} EXEC sp_rename 'q', 'q2'; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} GRANT SELECT ON q TO leitor; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("{T} SELECT 1 AS a INTO #x; SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
        ("CREATE TABLE #t(a int); {T} INSERT #t VALUES (9); SELECT 5 END CATCH; SELECT 6", "5|6", &[3930, 3998]),
    ] {
        let sql = caso.replace("{T}", "BEGIN TRY INSERT p VALUES (1) END TRY BEGIN CATCH");
        let (dir, e) = base("vitima");
        let mut s = e.new_session();
        ok(&e, &mut s, "BEGIN TRANSACTION; INSERT p VALUES (2)");
        let outra = Outra::nova(&e, PREPARO, ESPERA);
        let got = lote(&e, &mut s, &sql);
        if got != (linhas.to_string(), erros.to_vec()) {
            errados.push(format!("{sql}: recebeu {got:?}, esperado {:?}", (linhas, erros)));
        }
        let abertas = ok(&e, &mut s, "SELECT @@TRANCOUNT");
        if abertas != "0" {
            // Sem a correção a outra sessão só anda quando a conexão fecha.
            errados.push(format!("{sql}: @@TRANCOUNT {abertas} depois do lote"));
            lote(&e, &mut s, "BEGIN TRANSACTION; INSERT p VALUES (102); COMMIT");
            e.close_session(&mut s);
            outra.anda(&sql);
        } else {
            outra.anda(&sql);
            ok(&e, &mut s, "BEGIN TRANSACTION; INSERT p VALUES (102); COMMIT");
            ok(&e, &mut s, "INSERT q VALUES (202)");
            // A queda vem com a conexão ainda aberta.
            let queda = pasta("queda");
            copiar(&dir, &queda);
            e.close_session(&mut s);
            let refeito = Engine::open(queda.clone()).unwrap();
            for (onde, motor) in [("fechada", &*e), ("queda", &refeito)] {
                let ficou = ok(motor, &mut motor.new_session(), "SELECT id FROM p ORDER BY id; SELECT id FROM q ORDER BY id; SELECT COUNT(*) FROM sys.tables");
                if ficou != "1|2|10|11|102|202|2" {
                    errados.push(format!("{sql}: ficou {ficou} ({onde})"));
                }
            }
            drop(refeito);
            let _ = std::fs::remove_dir_all(queda);
        }
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }
    assert!(errados.is_empty(), "{} casos errados:\n{}", errados.len(), errados.join("\n"));
}

/// Fora de TRY a outra sessão anda no fim do lote da vítima; no CATCH, só depois do ROLLBACK.
#[test]
fn outra_sessao_anda_quando_a_vitima_e_desfeita() {
    let (dir, e) = base("tempo");
    let mut s = e.new_session();
    ok(&e, &mut s, "BEGIN TRANSACTION; INSERT p VALUES (2)");
    let outra = Outra::nova(&e, PREPARO, ESPERA);
    assert_eq!(lote(&e, &mut s, "INSERT p VALUES (1)"), (String::new(), vec![1205]));
    let fim = Instant::now();
    let andou = outra.anda("fora de TRY");
    assert!(andou.saturating_duration_since(fim) < Duration::from_millis(500), "{:?}", andou.saturating_duration_since(fim));

    ok(&e, &mut s, "DELETE p; BEGIN TRANSACTION; INSERT p VALUES (2)");
    let outra = Outra::nova(&e, PREPARO, ESPERA);
    let inicio = Instant::now();
    ok(&e, &mut s, "BEGIN TRY INSERT p VALUES (1) END TRY BEGIN CATCH WAITFOR DELAY '00:00:01'; ROLLBACK END CATCH");
    let fim = Instant::now();
    let andou = outra.anda("CATCH que demora");
    assert!(andou - inicio >= Duration::from_secs(1), "andou antes do ROLLBACK: {:?}", andou - inicio);
    assert!(andou.saturating_duration_since(fim) < Duration::from_millis(500), "{:?}", andou.saturating_duration_since(fim));
    e.close_session(&mut s);
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// Chamada por RPC: procedure sem TRY, e lote com TRY por sp_executesql. Quem repete a transação não perde o que grava.
#[test]
fn vitima_por_rpc_perde_a_transacao() {
    const TEXTO: &str = "BEGIN TRY INSERT p VALUES (1) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE() END CATCH";
    let texto = || vec![(None, SqlValue::String(TEXTO.into()), false)];
    for (xact_abort, nome, args, esperado) in [
        ("OFF", "dbo.trava", vec![], ("", vec![1205])),
        ("OFF", "sp_executesql", texto(), ("1205,-1", vec![3998])),
        ("ON", "dbo.trava", vec![], ("", vec![1205])),
        ("ON", "sp_executesql", texto(), ("1205,-1", vec![3998])),
    ] {
        let caso = format!("XACT_ABORT {xact_abort}, {nome}");
        let (dir, e) = base("rpc");
        let mut s = e.new_session();
        ok(&e, &mut s, &format!("SET XACT_ABORT {xact_abort}; BEGIN TRANSACTION; INSERT p VALUES (2)"));
        let outra = Outra::nova(&e, PREPARO, ESPERA);
        let r = e.execute_rpc(&mut s, nome, &args);
        assert_eq!(recebido(&mut s, r), (esperado.0.to_string(), esperado.1), "{caso}");
        assert_eq!(ok(&e, &mut s, "SELECT @@TRANCOUNT"), "0", "{caso}");
        outra.anda(&caso);
        ok(&e, &mut s, "BEGIN TRANSACTION; INSERT p VALUES (102); COMMIT");
        e.close_session(&mut s);
        assert_eq!(ok(&e, &mut e.new_session(), "SELECT id FROM p ORDER BY id"), "1|2|10|11|102", "{caso}");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Linha, índice e gatilho do que a vítima já tinha feito voltam, com a conexão aberta e depois de uma queda.
#[test]
fn desfaz_linha_indice_e_gatilho_da_vitima() {
    for espera in ["UPDATE t SET v = v + 1000", "BEGIN TRY UPDATE t SET v = v + 1000 END TRY BEGIN CATCH SELECT ERROR_NUMBER() END CATCH"] {
        let (dir, e) = base("undo");
        let mut s = e.new_session();
        for sql in ["CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int, s varchar(5000))", "CREATE UNIQUE INDEX ix ON t(v)", "CREATE TABLE diario(id int)",
            "CREATE TRIGGER g ON t AFTER UPDATE AS INSERT diario SELECT id FROM inserted", "INSERT t VALUES (1, 1, ''), (2, 2, ''), (3, 3, ''), (4, 4, ''), (5, 5, '')"] {
            ok(&e, &mut s, sql);
        }
        ok(&e, &mut s, "BEGIN TRANSACTION; INSERT p VALUES (2); UPDATE t SET v = v + 100, s = REPLICATE('x', 5000) WHERE id = 1; DELETE t WHERE id = 5");
        let outra = Outra::nova(&e, "BEGIN TRANSACTION; UPDATE t SET v = 40 WHERE id = 4; INSERT p VALUES (1), (10), (11), (12), (13), (14), (15), (16), (17), (18)", ESPERA);
        let erro = if espera.contains("TRY") { 3998 } else { 1205 };
        assert_eq!(lote(&e, &mut s, espera).1, [erro], "{espera}");
        outra.anda(espera);
        let queda = pasta("undo_queda");
        copiar(&dir, &queda);
        let refeito = Engine::open(queda.clone()).unwrap();
        for (onde, motor) in [("aberta", &*e), ("queda", &refeito)] {
            let ver = "SELECT id, v, LEN(s) FROM t ORDER BY id; SELECT id FROM t WHERE v = 1; SELECT id FROM t WHERE v = 101; SELECT id FROM t WHERE v = 5; SELECT id FROM diario";
            assert_eq!(ok(motor, &mut motor.new_session(), ver), "1,1,0|2,2,0|3,3,0|4,40,0|5,5,0|1|5|4", "{espera} ({onde})");
        }
        drop((refeito, e));
        let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(queda));
    }
}

/// Deadlock em `sp_getapplock` só devolve -3: a transação segue aberta, gravável e com as travas.
#[test]
fn deadlock_em_applock_nao_desfaz_a_transacao() {
    let (dir, e) = base("applock");
    let mut s = e.new_session();
    ok(&e, &mut s, "BEGIN TRANSACTION; INSERT q VALUES (7); EXEC sp_getapplock 'r2', 'Exclusive'");
    let outra = Outra::nova(&e, "BEGIN TRANSACTION; INSERT q VALUES (70), (71), (72); EXEC sp_getapplock 'r1', 'Exclusive'",
        "DECLARE @r int; EXEC @r = sp_getapplock 'r2', 'Exclusive', 'Transaction', 15000; SELECT @r");
    // Com prazo 0 ninguém entra na fila: não há deadlock, nem para a outra.
    assert_eq!(ok(&e, &mut s, "DECLARE @r int; EXEC @r = sp_getapplock 'r1', 'Exclusive', 'Transaction', 0; SELECT @r, @@TRANCOUNT, XACT_STATE()"), "-1,1,1");
    let got = ok(&e, &mut s, "DECLARE @r int; EXEC @r = sp_getapplock 'r1', 'Exclusive', 'Transaction', 15000; SELECT @r, @@TRANCOUNT, XACT_STATE()");
    assert_eq!(got, "-3,1,1");
    assert!(!outra.espera.is_finished(), "a trava da vítima não podia sair");
    assert_eq!(ok(&e, &mut s, "INSERT q VALUES (8); COMMIT; SELECT @@TRANCOUNT"), "0");
    outra.anda("applock");
    e.close_session(&mut s);
    assert_eq!(ok(&e, &mut e.new_session(), "SELECT id FROM q ORDER BY id"), "7|8|70|71|72");
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// O mesmo ciclo por linha, com `SET LOCK_TIMEOUT 0`: 1222, e a transação continua.
#[test]
fn prazo_zero_no_ciclo_nao_e_deadlock() {
    let (dir, e) = base("prazo_zero");
    let mut s = e.new_session();
    ok(&e, &mut s, "SET LOCK_TIMEOUT 0; BEGIN TRANSACTION; INSERT p VALUES (2)");
    let outra = Outra::nova(&e, PREPARO, ESPERA);
    assert_eq!(lote(&e, &mut s, "INSERT p VALUES (1)"), (String::new(), vec![1222]));
    assert_eq!(ok(&e, &mut s, "SELECT @@TRANCOUNT, XACT_STATE(); ROLLBACK"), "1,1");
    outra.anda("prazo 0");
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// Oito sessões ao mesmo tempo, cada uma `vezes` vezes. Devolve o que saiu do esperado.
fn oito(e: &Arc<Engine>, vezes: usize, uma: impl Fn(&Engine, &mut SessionState) -> Option<String> + Send + Sync + 'static) -> Vec<String> {
    let uma = Arc::new(uma);
    let sessoes: Vec<_> = (0..8).map(|_| {
        let (e, uma) = (e.clone(), uma.clone());
        std::thread::spawn(move || {
            let mut s = e.new_session();
            let errados: Vec<_> = (0..vezes).filter_map(|_| uma(&e, &mut s)).collect();
            e.close_session(&mut s);
            errados
        })
    }).collect();
    sessoes.into_iter().flat_map(|h| h.join().unwrap()).collect()
}

/// Muitas sessões na mesma trava sem ciclo nenhum: ninguém é recusado antes do prazo, e quem repete depois do prazo não vira vítima.
#[test]
fn applock_disputado_nao_e_recusado_antes_do_prazo() {
    let (dir, e) = base("applock_disputa");
    let mut errados = Vec::new();
    for (abre, fecha) in [("BEGIN TRANSACTION", "COMMIT"), ("SELECT 0 WHERE 1 = 0", "EXEC sp_releaseapplock 'f'")] {
        for (prazo, vezes, segura) in [(30_000, 8, 100), (30, 4, 20)] {
            let saiu = oito(&e, vezes, move |e, s| {
                ok(e, s, abre);
                let r = loop {
                    let r = ok(e, s, &format!("DECLARE @r int; EXEC @r = sp_getapplock 'f', 'Exclusive', 'Transaction', {prazo}; SELECT @r"));
                    if r != "-1" || prazo == 30_000 { break r; }
                };
                std::thread::sleep(Duration::from_millis(segura));
                ok(e, s, fecha);
                (!matches!(r.as_str(), "0" | "1")).then_some(r)
            });
            if !saiu.is_empty() { errados.push(format!("{fecha}, prazo {prazo}: {} de {} recusados: {saiu:?}", saiu.len(), 8 * vezes)); }
        }
    }
    assert!(errados.is_empty(), "{}", errados.join("\n"));
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// A trava é dada na ordem em que foi pedida, por mais que se espere.
#[test]
fn applock_segue_a_ordem_de_chegada() {
    let (dir, e) = base("applock_ordem");
    let mut dona = e.new_session();
    ok(&e, &mut dona, "BEGIN TRANSACTION; EXEC sp_getapplock 'f', 'Exclusive'");
    let ordem = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fila: Vec<_> = (1..=7).map(|i| {
        let (motor, ordem) = (e.clone(), ordem.clone());
        let espera = std::thread::spawn(move || {
            let mut s = motor.new_session();
            let r = ok(&motor, &mut s, "BEGIN TRANSACTION; DECLARE @r int; EXEC @r = sp_getapplock 'f', 'Exclusive', 'Transaction', 30000; SELECT @r");
            ordem.lock().unwrap().push((i, r));
            ok(&motor, &mut s, "COMMIT");
            motor.close_session(&mut s);
        });
        std::thread::sleep(Duration::from_millis(80));
        espera
    }).collect();
    std::thread::sleep(Duration::from_millis(1200));
    ok(&e, &mut dona, "COMMIT");
    fila.into_iter().for_each(|h| h.join().unwrap());
    assert_eq!(*ordem.lock().unwrap(), (1..=7).map(|i| (i, "1".to_string())).collect::<Vec<_>>());
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// O mesmo na espera por linha: só 1222 quando o prazo é curto, nunca 1205, e nenhuma soma se perde.
#[test]
fn linha_disputada_nao_da_deadlock_falso() {
    let (dir, e) = base("linha_disputa");
    ok(&e, &mut e.new_session(), "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT t VALUES (1, 0)");
    let mut errados = Vec::new();
    for (prazo, vezes, segura) in [(30_000, 8, 50), (30, 4, 20)] {
        let saiu = oito(&e, vezes, move |e, s| {
            ok(e, s, &format!("SET LOCK_TIMEOUT {prazo}; BEGIN TRANSACTION"));
            let erros = loop {
                let (_, erros) = lote(e, s, "UPDATE t SET v = v + 1 WHERE id = 1");
                if erros != [1222] || prazo == 30_000 { break erros; }
            };
            std::thread::sleep(Duration::from_millis(segura));
            ok(e, s, "IF @@TRANCOUNT > 0 COMMIT");
            (!erros.is_empty()).then(|| format!("{erros:?}"))
        });
        if !saiu.is_empty() { errados.push(format!("prazo {prazo}: {} de {}: {saiu:?}", saiu.len(), 8 * vezes)); }
    }
    assert!(errados.is_empty(), "{}", errados.join("\n"));
    assert_eq!(ok(&e, &mut e.new_session(), "SELECT v FROM t"), "96");
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// Metade das sessões altera a linha 1 e depois a 2, e a outra metade ao contrário, com travas dadas e soltas o tempo todo: todo ciclo
/// é achado logo, ninguém fica parado até o prazo, e nenhuma soma se perde.
#[test]
fn ciclos_em_disputa_sao_achados_logo() {
    let (dir, e) = base("ciclos");
    ok(&e, &mut e.new_session(), "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NOT NULL); INSERT t VALUES (1, 0), (2, 0)");
    let vitimas = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let conta = vitimas.clone();
    let saiu = oito(&e, 12, move |e, s| {
        let (a, b) = if s.session_id % 2 == 0 { (1, 2) } else { (2, 1) };
        loop {
            let inicio = Instant::now();
            ok(e, s, "SET LOCK_TIMEOUT 30000; BEGIN TRANSACTION");
            let mut erros = lote(e, s, &format!("UPDATE t SET v = v + 1 WHERE id = {a}")).1;
            if erros.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
                erros = lote(e, s, &format!("UPDATE t SET v = v + 1 WHERE id = {b}")).1;
            }
            ok(e, s, if erros.is_empty() { "COMMIT" } else { "IF @@TRANCOUNT > 0 ROLLBACK" });
            let durou = inicio.elapsed();
            if durou >= Duration::from_secs(5) || !matches!(erros[..], [] | [1205]) { return Some(format!("{erros:?} em {durou:?}")); }
            if erros.is_empty() { return None; }
            conta.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    });
    assert!(saiu.is_empty(), "{}", saiu.join("\n"));
    assert!(vitimas.load(std::sync::atomic::Ordering::Relaxed) > 0, "nenhum ciclo se formou");
    assert_eq!(ok(&e, &mut e.new_session(), "SELECT v FROM t ORDER BY id"), "96|96");
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// Pega duas vezes e solta uma: a trava continua, quem a espera também, e o ciclo que passa por ela é achado. Só a segunda solta.
#[test]
fn applock_pego_duas_vezes_so_sai_na_segunda() {
    const SOLTA: &str = "DECLARE @r int; EXEC @r = sp_releaseapplock 'r1', 'Transaction'; SELECT @r";
    let (dir, e) = base("applock_dobro");
    let mut s = e.new_session();
    ok(&e, &mut s, "BEGIN TRANSACTION; EXEC sp_getapplock 'r1', 'Exclusive'; EXEC sp_getapplock 'r1', 'Exclusive'");
    let outra = Outra::nova(&e, "BEGIN TRANSACTION; INSERT q VALUES (70), (71), (72); EXEC sp_getapplock 'r2', 'Exclusive'",
        "DECLARE @r int; EXEC @r = sp_getapplock 'r1', 'Exclusive', 'Transaction', 30000; SELECT @r");
    assert_eq!(ok(&e, &mut s, SOLTA), "0");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!outra.espera.is_finished(), "a trava saiu na primeira");
    let inicio = Instant::now();
    assert_eq!(ok(&e, &mut s, "DECLARE @r int; EXEC @r = sp_getapplock 'r2', 'Exclusive', 'Transaction', 30000; SELECT @r"), "-3");
    assert!(inicio.elapsed() < Duration::from_secs(5), "{:?}", inicio.elapsed());
    assert!(!outra.espera.is_finished(), "o deadlock soltou a trava");
    assert_eq!(ok(&e, &mut s, SOLTA), "0");
    outra.anda("segunda vez");
    ok(&e, &mut s, "COMMIT");
    e.close_session(&mut s);
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// Depois do 1222 a transação continua aberta e pode ser confirmada.
#[test]
fn prazo_esgotado_nao_desfaz_a_transacao() {
    for (espera, linhas, erros) in [
        ("INSERT p VALUES (1)", "", &[1222][..]),
        ("BEGIN TRY INSERT p VALUES (1) END TRY BEGIN CATCH SELECT ERROR_NUMBER(), @@TRANCOUNT, XACT_STATE() END CATCH", "1222,1,1", &[]),
    ] {
        let (dir, e) = base("prazo");
        let (mut outra, mut s) = (e.new_session(), e.new_session());
        ok(&e, &mut outra, "BEGIN TRANSACTION; INSERT p VALUES (1)");
        ok(&e, &mut s, "SET LOCK_TIMEOUT 200; BEGIN TRANSACTION; INSERT q VALUES (7)");
        assert_eq!(lote(&e, &mut s, espera), (linhas.to_string(), erros.to_vec()));
        assert_eq!(ok(&e, &mut s, "SELECT @@TRANCOUNT; COMMIT"), "1");
        e.close_session(&mut s);
        e.close_session(&mut outra);
        assert_eq!(ok(&e, &mut e.new_session(), "SELECT id FROM q"), "7");
        drop(e);
        let _ = std::fs::remove_dir_all(dir);
    }
}
