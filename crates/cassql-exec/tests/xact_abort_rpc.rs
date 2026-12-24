//! Erro numa procedure chamada por RPC, com a transação já aberta: vale a regra do lote. Esperado medido no SQL Server 2025.

use cassql_exec::{classify_error, Engine, SessionState};

fn ver(engine: &Engine, s: &mut SessionState, sql: &str) -> String {
    engine.execute_in_session_strict(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";")
}

#[test]
fn erro_na_procedure_por_rpc_desfaz_a_transacao() {
    let dir = std::env::temp_dir().join(format!("cassql_xact_rpc_{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(dir.clone()).unwrap();
    let mut s = engine.new_session();
    ver(&engine, &mut s, "CREATE TABLE t(id int NOT NULL); CREATE TABLE u(id int NOT NULL PRIMARY KEY); CREATE TABLE f(id int NOT NULL REFERENCES u(id)); INSERT u VALUES (1)");
    for (nome, comando) in [
        ("e2627", "INSERT u VALUES (1)"),
        ("e515", "INSERT u VALUES (NULL)"),
        ("e547", "INSERT f VALUES (99)"),
        ("e8134", "INSERT t SELECT 1 / z FROM (SELECT 0 AS z) q"),
        ("e245", "INSERT t SELECT CAST(s AS int) FROM (SELECT 'x' AS s) q"),
        ("e208", "INSERT t SELECT id FROM nao_existe"),
        ("lanca", "THROW 50001, 'x', 1"),
        ("avisa", "RAISERROR('x', 16, 1)"),
    ] {
        ver(&engine, &mut s, &format!("CREATE PROCEDURE {nome} AS INSERT t VALUES (1); {comando}; INSERT t VALUES (2)"));
    }
    ver(&engine, &mut s, "CREATE PROCEDURE avisa_no_fim AS INSERT t VALUES (1); RAISERROR('x', 16, 1)");
    ver(&engine, &mut s, "CREATE PROCEDURE liga AS SET XACT_ABORT ON; INSERT t VALUES (1); INSERT u VALUES (1); INSERT t VALUES (2)");
    // Uma sessão só: o que um caso deixa não pode mudar o seguinte.
    let mut errados = Vec::new();
    for (xact_abort, procedure, numero, transacao, gravado) in [
        ("ON", "e2627", 2627, "0,0", ""),
        ("ON", "e515", 515, "0,0", ""),
        ("ON", "e547", 547, "0,0", ""),
        ("ON", "e8134", 8134, "0,0", ""),
        ("ON", "e245", 245, "0,0", ""),
        ("ON", "e208", 208, "0,0", ""),
        ("ON", "lanca", 50001, "0,0", ""),
        ("ON", "avisa", 0, "1,1", "0;1;2"),
        ("ON", "avisa_no_fim", 50000, "1,1", "0;1"),
        ("OFF", "liga", 2627, "0,0", ""),
        ("OFF", "lanca", 50001, "1,1", "0;1"),
        ("OFF", "e2627", 0, "1,1", "0;1;2"),
    ] {
        ver(&engine, &mut s, &format!("DELETE t; SET XACT_ABORT {xact_abort}; BEGIN TRAN; INSERT t VALUES (0)"));
        let r = engine.execute_rpc(&mut s, procedure, &[]).map_or_else(|e| classify_error(&e).0, |_| 0);
        let depois = ver(&engine, &mut s, "SELECT @@TRANCOUNT, XACT_STATE()");
        ver(&engine, &mut s, "IF @@TRANCOUNT > 0 COMMIT");
        let ficou = (r, depois, ver(&engine, &mut s, "SELECT id FROM t ORDER BY id"));
        if ficou != (numero, transacao.to_string(), gravado.to_string()) {
            errados.push(format!("XACT_ABORT {xact_abort}, {procedure}: {ficou:?}"));
        }
    }
    // O THROW de uma chamada não muda o RAISERROR da seguinte, sem nenhum lote entre as duas.
    ver(&engine, &mut s, "DELETE t; SET XACT_ABORT ON; SET IMPLICIT_TRANSACTIONS ON");
    for (procedure, gravado) in [("lanca", ""), ("avisa_no_fim", "1")] {
        assert!(engine.execute_rpc(&mut s, procedure, &[]).is_err(), "{procedure}");
        if s.current_txn.is_some() != !gravado.is_empty() {
            errados.push(format!("em sequência, {procedure}: transação aberta {}", s.current_txn.is_some()));
        }
    }
    ver(&engine, &mut s, "SET IMPLICIT_TRANSACTIONS OFF; IF @@TRANCOUNT > 0 COMMIT");
    assert_eq!(ver(&engine, &mut s, "SELECT id FROM t"), "1", "{errados:?}");
    assert!(errados.is_empty(), "{}", errados.join("\n"));
    engine.close_session(&mut s);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}
