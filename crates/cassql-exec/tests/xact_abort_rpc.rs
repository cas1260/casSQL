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
        ("OFF", "e245", 245, "0,0", ""),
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

#[test]
fn erro_de_conversao_encerra_o_lote() {
    let dir = std::env::temp_dir().join(format!("cassql_xact_conversao_{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(dir.clone()).unwrap();
    let mut s = engine.new_session();
    ver(&engine, &mut s, "CREATE TABLE t (id int); CREATE TABLE g (id int)");
    ver(&engine, &mut s, "CREATE PROCEDURE interna AS SELECT CAST('abc' AS int); INSERT t VALUES (90)");
    ver(&engine, &mut s, "CREATE PROCEDURE externa AS EXEC interna; INSERT t VALUES (91)");
    ver(&engine, &mut s, "CREATE TRIGGER g_erro ON g AFTER INSERT AS SELECT CAST('abc' AS int)");
    for (cmd, numero) in [("SELECT CAST('abc' AS int)", 245), ("SELECT CAST('abc' AS date)", 241), ("EXEC externa", 245), ("INSERT g VALUES (1)", 245)] {
        let sql = format!("BEGIN TRAN; INSERT t VALUES (1); {cmd}; INSERT t VALUES (2); COMMIT");
        let r = engine.execute_in_session(&mut s, &sql);
        assert_eq!(r.map_or_else(|e| classify_error(&e).0, |_| 0), numero, "{cmd}");
        assert_eq!(ver(&engine, &mut s, "SELECT @@TRANCOUNT,XACT_STATE()"), "0,0");
        assert_eq!(ver(&engine, &mut s, "SELECT COUNT(*) FROM t"), "0");
        assert_eq!(ver(&engine, &mut s, "SELECT COUNT(*) FROM g"), "0");
    }
    let sem_txn = engine.execute_in_session(&mut s, "SELECT CAST('abc' AS int); INSERT t VALUES(1)");
    assert_eq!(sem_txn.map_or_else(|e| classify_error(&e).0, |_| 0), 245);
    let tentativa = engine.execute_in_session_strict(&mut s, "SELECT TRY_CAST('abc' AS int),TRY_CONVERT(date,'abc'); SELECT COUNT(*) FROM t").unwrap();
    assert!(tentativa.result_sets[0].rows[0].iter().all(|v| v.is_null()));
    assert_eq!(tentativa.result_sets[1].rows[0][0].to_i64().unwrap(), 0);
    let r = engine.execute_in_session(&mut s, "BEGIN TRAN; BEGIN TRY SELECT CAST('abc' AS int); END TRY BEGIN CATCH \
        SELECT XACT_STATE(); BEGIN TRY COMMIT; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; ROLLBACK; END CATCH").unwrap();
    assert_eq!(r.result_sets.iter().map(|rs| rs.rows[0][0].to_i64().unwrap()).collect::<Vec<_>>(), [-1, 3930]);
    let erro = engine.execute_in_session(&mut s, "BEGIN TRAN; BEGIN TRY SELECT CAST('abc' AS int); END TRY BEGIN CATCH SELECT XACT_STATE(); END CATCH").unwrap_err();
    assert_eq!(classify_error(&erro).0, 3998);
    assert!(s.current_txn.is_none());
    engine.close_session(&mut s);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn erro_de_conversao_em_sql_dinamico_dentro_de_try() {
    let dir = std::env::temp_dir().join(format!("cassql_xact_dinamico_{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(dir.clone()).unwrap();
    let mut s = engine.new_session();
    ver(&engine, &mut s, "CREATE TABLE t(id int)");
    for (index, cmd) in ["EXEC('SELECT CAST(''abc'' AS int)')", "EXEC sp_executesql N'SELECT CAST(''abc'' AS int)'",
        "EXEC('EXEC sp_executesql N''SELECT CAST(''''abc'''' AS int)''')"].into_iter().enumerate() {
        let parte = format!("BEGIN TRY {cmd}; END TRY BEGIN CATCH SELECT XACT_STATE(); \
            BEGIN TRY INSERT t VALUES(2); END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; ROLLBACK; END CATCH");
        let nome = format!("p{index}");
        ver(&engine, &mut s, &format!("CREATE PROCEDURE {nome} AS {parte}"));
        for rpc in [false, true] {
            ver(&engine, &mut s, "BEGIN TRAN; INSERT t VALUES(1)");
            let r = if rpc { engine.execute_rpc(&mut s, &nome, &[]) } else { engine.execute_in_session(&mut s, &parte) }.unwrap();
            assert_eq!(r.result_sets.iter().map(|rs| rs.rows[0][0].to_i64().unwrap()).collect::<Vec<_>>(), [-1, 3930], "{cmd}, RPC={rpc}");
            assert_eq!(ver(&engine, &mut s, "SELECT COUNT(*) FROM t"), "0");
        }
    }
    engine.close_session(&mut s);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn conversao_de_expressao_e_de_argumento_tem_efeitos_distintos() {
    let dir = std::env::temp_dir().join(format!("cassql_xact_parametro_{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(dir.clone()).unwrap();
    let mut s = engine.new_session();
    ver(&engine, &mut s, "CREATE PROCEDURE p @v numeric(10,2) AS SELECT @v");
    for (expressao, codigo) in [("CAST('abc' AS numeric(10,2))", 8114), ("CAST('abc' AS uniqueidentifier)", 8169), ("SQRT(-1)", 3623)] {
        let sql = format!("BEGIN TRAN; SELECT {expressao}; SELECT 99");
        assert_eq!(classify_error(&engine.execute_in_session(&mut s, &sql).unwrap_err()).0, codigo);
        assert_eq!(ver(&engine, &mut s, "SELECT @@TRANCOUNT"), "0");
    }
    let r = engine.execute_in_session(&mut s, "BEGIN TRAN; EXEC p 'abc'; SELECT @@TRANCOUNT").unwrap();
    assert!(r.events.iter().any(|ev| matches!(ev, cassql_exec::ExecEvent::Error(e) if e.number == 8114)));
    assert_eq!(r.rows, [["1"]]);
    let r = engine.execute_in_session(&mut s, "BEGIN TRY EXEC p 'abc'; END TRY BEGIN CATCH SELECT ERROR_NUMBER(), XACT_STATE(); END CATCH").unwrap();
    assert_eq!(r.rows, [["8114", "1"]]);
    ver(&engine, &mut s, "ROLLBACK");
    let r = engine.execute_in_session(&mut s, "BEGIN TRAN; SAVE TRAN s; BEGIN TRY SELECT CAST('abc' AS int); END TRY BEGIN CATCH \
        BEGIN TRY ROLLBACK TRAN s; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH; ROLLBACK; END CATCH").unwrap();
    assert_eq!(r.rows, [["3931"]]);
    engine.close_session(&mut s);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn r3_sp_executesql_rejeita_parametros_inconversiveis() {
    let dir = std::env::temp_dir().join(format!("cassql_xact_sp_executesql_param_{}", uuid::Uuid::new_v4()));
    let engine = Engine::open(dir.clone()).unwrap();
    let mut s = engine.new_session();
    ver(&engine, &mut s, "CREATE TABLE t(id int)");

    for (tipo, valor) in [
        ("int", "N'abc'"),
        ("tinyint", "300"),
        ("date", "N'2026-02-31'"),
        ("decimal(4,2)", "12345.6"),
    ] {
        let sql = format!("DECLARE @e int; BEGIN TRAN; EXEC sp_executesql N'INSERT t VALUES (1)', \
            N'@p {tipo}', @p={valor}; SET @e=@@ERROR; INSERT t VALUES (2); \
            SELECT @e,@@TRANCOUNT,XACT_STATE(),(SELECT COUNT(*) FROM t); ROLLBACK");
        let result = engine.execute_in_session(&mut s, &sql).unwrap();
        assert_eq!(result.rows, [["8114", "1", "1", "1"]], "@p {tipo}={valor}");
        assert!(result.events.iter().any(|event| matches!(event, cassql_exec::ExecEvent::Error(error) if error.number == 8114)), "@p {tipo}={valor}: {:?}", result.events);
    }

    let result = engine.execute_in_session(&mut s, "SET XACT_ABORT OFF; BEGIN TRAN; BEGIN TRY \
        EXEC sp_executesql N'SELECT @p', N'@p int', @p=N'abc'; END TRY BEGIN CATCH \
        SELECT ERROR_NUMBER(),XACT_STATE(); END CATCH; ROLLBACK").unwrap();
    assert_eq!(result.rows, [["8114", "1"]]);

    let result = engine.execute_in_session(&mut s, "DECLARE @p nvarchar(20)=N'abc'; BEGIN TRY \
        EXEC sp_executesql N'SET @p=1', N'@p int OUTPUT', @p=@p OUTPUT; END TRY BEGIN CATCH END CATCH; SELECT @p").unwrap();
    assert_eq!(result.rows, [["abc"]]);

    let result = engine.execute_in_session(&mut s, "DECLARE @r int=99; EXEC @r=sp_executesql \
        N'SELECT 1', N'@p int', @p=N'abc'; SELECT @r").unwrap();
    assert_eq!(result.rows, [["8114"]]);

    let result = engine.execute_in_session(&mut s, "EXEC sp_executesql N'SELECT @a,@b,@c', \
        N'@a int,@b varchar(3),@c int', @a=N'',@b=N'abcdef',@c=NULL").unwrap();
    assert_eq!(result.rows, [["0", "abc", "NULL"]]);

    let args = [
        (Some("@stmt".into()), cassql_types::SqlValue::String("SELECT 1".into()), false),
        (Some("@params".into()), cassql_types::SqlValue::String("@p int".into()), false),
        (Some("@p".into()), cassql_types::SqlValue::String("abc".into()), false),
    ];
    let error = engine.execute_rpc(&mut s, "sp_executesql", &args).unwrap_err();
    assert_eq!(classify_error(&error).0, 8114);
    assert_eq!(classify_error(&error).3, "Error converting data type nvarchar to int.");

    let prepared = engine.execute_rpc(&mut s, "sp_prepare", &[
        (Some("@handle".into()), cassql_types::SqlValue::Null, true),
        (Some("@params".into()), cassql_types::SqlValue::String("@p int".into()), false),
        (Some("@stmt".into()), cassql_types::SqlValue::String("SELECT @p".into()), false),
    ]).unwrap();
    let handle = prepared.output_params[0].1.clone();
    let execute_error = engine.execute_rpc(&mut s, "sp_execute", &[
        (None, handle, false),
        (Some("@p".into()), cassql_types::SqlValue::String("abc".into()), false),
    ]).unwrap_err();
    assert_eq!(classify_error(&execute_error).0, 8114);

    let prepexec_error = engine.execute_rpc(&mut s, "sp_prepexec", &[
        (Some("@handle".into()), cassql_types::SqlValue::Null, true),
        (Some("@params".into()), cassql_types::SqlValue::String("@p int".into()), false),
        (Some("@stmt".into()), cassql_types::SqlValue::String("SELECT @p".into()), false),
        (Some("@p".into()), cassql_types::SqlValue::String("abc".into()), false),
    ]).unwrap_err();
    assert_eq!(classify_error(&prepexec_error).0, 8114);

    let result = engine.execute_in_session(&mut s, "SET XACT_ABORT ON; BEGIN TRAN; BEGIN TRY \
        EXEC sp_executesql N'SELECT 1', N'@p int', @p=N'abc'; END TRY BEGIN CATCH \
        SELECT ERROR_NUMBER(),XACT_STATE(); END CATCH; ROLLBACK").unwrap();
    assert_eq!(result.rows, [["8114", "-1"]]);

    let error = engine.execute_in_session(&mut s, "SET XACT_ABORT ON; BEGIN TRAN; \
        EXEC sp_executesql N'SELECT 1', N'@p int', @p=N'abc'; INSERT t VALUES (3)").unwrap_err();
    assert_eq!(classify_error(&error).0, 8114);
    assert!(s.current_txn.is_none());
    assert_eq!(ver(&engine, &mut s, "SELECT COUNT(*) FROM t"), "0");
    engine.close_session(&mut s);
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn xact_abort_em_try_condena_por_rpc() {
    let dir = std::env::temp_dir().join(format!("cassql_xact_try_rpc_{}", uuid::Uuid::new_v4()));
    let e = Engine::open(dir.clone()).unwrap();
    let mut s = e.new_session();
    ver(&e, &mut s, "CREATE TABLE t(id int PRIMARY KEY); INSERT t VALUES(1)");
    ver(&e, &mut s, "CREATE PROCEDURE interna AS SET XACT_ABORT ON; RAISERROR('x',16,1)");
    ver(&e, &mut s, "CREATE PROCEDURE externa AS BEGIN TRY EXEC interna; END TRY BEGIN CATCH SELECT XACT_STATE(); ROLLBACK; END CATCH");
    ver(&e, &mut s, "BEGIN TRAN; INSERT t VALUES(2)");
    let r = e.execute_rpc(&mut s, "externa", &[]).unwrap();
    assert_eq!(r.result_sets[0].rows[0][0].to_i64().unwrap(), -1);
    assert_eq!(ver(&e, &mut s, "SELECT id FROM t ORDER BY id"), "1");
    e.close_session(&mut s);
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}
