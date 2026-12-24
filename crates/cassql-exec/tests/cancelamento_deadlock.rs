//! Vítima de deadlock (1205) cancelada pelo cliente dentro do CATCH: nada mais do lote roda, a transação é desfeita e a outra sessão segue.
//!
//! Diferença aceita: no SQL Server 2025, com XACT_ABORT OFF e a transação ainda condenada, o cliente recebe o 3998 e o cancelamento. Aqui
//! recebe só o cancelamento. O `@@TRANCOUNT` depois e o que fica gravado são iguais.

use cassql_exec::{classify_error, Engine};
use cassql_types::cancel;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn vitima_de_deadlock_cancelada_no_catch() {
    let dir = std::env::temp_dir().join(format!("cassql_cor57_cruzado_{}", uuid::Uuid::new_v4()));
    let engine = Arc::new(Engine::open(dir.clone()).unwrap());
    let run = |sql: &str| engine.execute_in_session_strict(&mut engine.new_session(), sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    run("CREATE TABLE a(id int NOT NULL PRIMARY KEY, v int NOT NULL); CREATE TABLE b(id int NOT NULL PRIMARY KEY, v int NOT NULL); CREATE TABLE t(id int NOT NULL); CREATE TABLE peso(id int NOT NULL)");
    const W: &str = "WAITFOR DELAY '00:00:20'";
    let mut errados = Vec::new();
    for (xact_abort, no_catch, numero, gravado) in [
        ("OFF", W.to_string(), 3617, ""),
        ("OFF", format!("{W}; ROLLBACK; INSERT t VALUES (2)"), 3617, ""),
        ("OFF", format!("ROLLBACK; INSERT t VALUES (2); {W}"), 3617, "2"),
        ("ON", W.to_string(), 3617, ""),
        ("ON", format!("{W}; ROLLBACK; INSERT t VALUES (2)"), 3617, ""),
        ("ON", format!("ROLLBACK; INSERT t VALUES (2); {W}"), 3617, "2"),
    ] {
        run("DELETE a; DELETE b; DELETE t; INSERT a VALUES (1, 0); INSERT b VALUES (1, 0)");
        // A outra sessão gravou mais: a vítima é a que gravou menos.
        let mut outra = engine.new_session();
        engine.execute_in_session_strict(&mut outra, "BEGIN TRAN; INSERT peso SELECT value FROM GENERATE_SERIES(1, 50); UPDATE b SET v = 1").unwrap();
        let mut vitima = engine.new_session();
        let spid = vitima.session_id;
        cancel::clear(spid);
        engine.execute_in_session_strict(&mut vitima, &format!("SET XACT_ABORT {xact_abort}")).unwrap();
        let lote = format!("BEGIN TRY BEGIN TRAN; INSERT t VALUES (1); UPDATE a SET v = 2; UPDATE b SET v = 2; COMMIT END TRY BEGIN CATCH {no_catch} END CATCH; INSERT t VALUES (3)");
        let motor = engine.clone();
        let thread = std::thread::spawn(move || {
            let inicio = Instant::now();
            let r = motor.execute_in_session(&mut vitima, &lote);
            (vitima, r, inicio.elapsed())
        });
        std::thread::sleep(Duration::from_millis(300));
        // Fecha o ciclo. No CATCH que não desfaz antes de esperar, só segue quando o cancelamento desfaz a transação da vítima.
        let motor = engine.clone();
        let fecha = std::thread::spawn(move || motor.execute_in_session_strict(&mut outra, "UPDATE a SET v = 1; COMMIT").map(|_| ()));
        std::thread::sleep(Duration::from_millis(1500));
        cancel::request(spid);
        let (mut vitima, r, levou) = thread.join().unwrap();
        cancel::clear(spid);
        let outra = fecha.join().unwrap();
        let ver = |s: &mut _, sql: &str| engine.execute_in_session_strict(s, sql).unwrap().rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";");
        let ficou = (
            r.as_ref().map_or_else(|e| classify_error(e).0, |_| 0),
            ver(&mut vitima, "SELECT @@TRANCOUNT, XACT_STATE()"),
            ver(&mut engine.new_session(), "SELECT id FROM t ORDER BY id"),
            ver(&mut engine.new_session(), "SELECT v FROM a UNION ALL SELECT v FROM b"),
        );
        if ficou != (numero, "0,0".to_string(), gravado.to_string(), "1;1".to_string()) || outra.is_err() || levou > Duration::from_secs(10) {
            errados.push(format!("XACT_ABORT {xact_abort}, CATCH {no_catch}: {ficou:?}, outra {outra:?}, {levou:?}"));
        }
        engine.close_session(&mut vitima);
    }
    assert!(errados.is_empty(), "{}", errados.join("\n"));
    let _ = std::fs::remove_dir_all(&dir);
}
