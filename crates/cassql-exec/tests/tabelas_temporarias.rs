use cassql_exec::{classify_error, Engine, SessionState};
use std::path::PathBuf;

struct Pasta(PathBuf);

impl Drop for Pasta {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn banco() -> (Pasta, Engine) {
    let pasta = Pasta(std::env::temp_dir().join(format!("cassql_temp_{}", uuid::Uuid::new_v4())));
    let engine = Engine::open(pasta.0.clone()).unwrap();
    (pasta, engine)
}

#[track_caller]
fn rodar(e: &Engine, s: &mut SessionState, sql: &str) -> Vec<Vec<String>> {
    e.execute_in_session_strict(s, sql).unwrap_or_else(|erro| panic!("{sql}: {erro}")).rows
}

#[track_caller]
fn erro(e: &Engine, s: &mut SessionState, sql: &str, numero: i32) {
    let erro = e.execute_in_session_strict(s, sql).unwrap_err();
    assert_eq!(classify_error(&erro).0, numero, "{sql}: {erro}");
}

#[test]
fn update_confere_restricoes_sem_mudar_as_linhas() {
    let (_pasta, e) = banco();
    for inicio in ["", "BEGIN TRAN;"] {
        for (restricao, valor, numero) in [("PRIMARY KEY", 3, 2627), ("UNIQUE", 3, 2627), ("CHECK(i<10)", 99, 547)] {
            let mut s = e.new_session();
            rodar(&e, &mut s, &format!("CREATE TABLE #t(i int {restricao}); INSERT #t VALUES(1),(2); {inicio}"));
            erro(&e, &mut s, &format!("UPDATE #t SET i={valor}"), numero);
            assert_eq!(rodar(&e, &mut s, "SELECT i FROM #t ORDER BY i"), [["1"], ["2"]]);
            let sql = format!("DECLARE @t TABLE(i int {restricao}); INSERT @t VALUES(1),(2); \
                BEGIN TRY UPDATE @t SET i={valor}; END TRY BEGIN CATCH \
                  SELECT ERROR_NUMBER(), MIN(i), MAX(i) FROM @t; END CATCH");
            assert_eq!(rodar(&e, &mut s, &sql), [[numero.to_string(), "1".into(), "2".into()]]);
            e.close_session(&mut s);
        }
    }
}

#[test]
fn output_into_e_atomico_com_e_sem_transacao() {
    let (_pasta, e) = banco();
    for (inicio, contagem) in [("", "0"), ("BEGIN TRAN;", "1")] {
        let mut s = e.new_session();
        rodar(&e, &mut s, "CREATE TABLE origem(i int); INSERT origem VALUES(1),(2); \
            CREATE TABLE #o(i int PRIMARY KEY); INSERT #o VALUES(9); CREATE TABLE #c(i int CHECK(i<3)); \
            CREATE TABLE #origem(i int); INSERT #origem VALUES(1),(2)");
        if !inicio.is_empty() { rodar(&e, &mut s, inicio); }
        erro(&e, &mut s, "UPDATE origem SET i=3 OUTPUT inserted.i INTO #o", 2627);
        erro(&e, &mut s, "UPDATE #origem SET i=9 OUTPUT inserted.i INTO #o WHERE i=1", 2627);
        erro(&e, &mut s, "DELETE origem OUTPUT deleted.i INTO #c WHERE 1=0", 333);
        let sql = "DECLARE @o TABLE(i int PRIMARY KEY); INSERT @o VALUES(9); \
            BEGIN TRY UPDATE origem SET i=3 OUTPUT inserted.i INTO @o; END TRY \
            BEGIN CATCH SELECT ERROR_NUMBER(), COUNT(*), MAX(i) FROM @o; END CATCH";
        assert_eq!(rodar(&e, &mut s, sql), [["2627", "1", "9"]]);
        let sql = "DECLARE @o TABLE(i int CHECK(i<3)); \
            BEGIN TRY DELETE origem OUTPUT deleted.i INTO @o; END TRY \
            BEGIN CATCH SELECT ERROR_NUMBER(), COUNT(*) FROM @o; END CATCH";
        assert_eq!(rodar(&e, &mut s, sql), [["333", "0"]]);
        assert_eq!(rodar(&e, &mut s, "SELECT @@TRANCOUNT, COUNT(*), SUM(i) FROM origem"), [[contagem, "2", "3"]]);
        assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*), SUM(i) FROM #origem"), [["2", "3"]]);
        assert_eq!(rodar(&e, &mut s, "SELECT i FROM #o"), [["9"]]);
        if !inicio.is_empty() { rodar(&e, &mut s, "ROLLBACK"); }
        rodar(&e, &mut s, "DROP TABLE origem");
        e.close_session(&mut s);
    }
}

#[test]
fn gatilho_com_throw_desfaz_output_into_do_comando() {
    let (_pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE TABLE origem(i int); INSERT origem VALUES(1),(2); \
        CREATE TABLE #o(i int); INSERT #o VALUES(9)");
    rodar(&e, &mut s, "CREATE TRIGGER erro_output ON origem AFTER UPDATE AS THROW 50001,'falha',1;");
    for (inicio, contagem) in [("", "0"), ("BEGIN TRAN; INSERT #o VALUES(8);", "1")] {
        let sql = format!("{inicio} DECLARE @o TABLE(i int); INSERT @o VALUES(9); \
            BEGIN TRY UPDATE origem SET i=i+10 OUTPUT inserted.i INTO @o; END TRY \
            BEGIN CATCH SELECT ERROR_NUMBER(), COUNT(*), MAX(i) FROM @o; END CATCH");
        assert_eq!(rodar(&e, &mut s, &sql), [["50001", "1", "9"]]);
        assert_eq!(rodar(&e, &mut s, "BEGIN TRY UPDATE origem SET i=i+10 OUTPUT inserted.i INTO #o; END TRY \
            BEGIN CATCH SELECT ERROR_NUMBER(), @@TRANCOUNT, COUNT(*), MAX(i) FROM #o; END CATCH"),
            [["50001", contagem, if inicio.is_empty() { "1" } else { "2" }, "9"]]);
        assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*), SUM(i) FROM origem"), [["2", "3"]]);
        if !inicio.is_empty() { rodar(&e, &mut s, "ROLLBACK"); }
    }
}

#[test]
fn rollback_devolve_dml_ddl_e_savepoints_de_temporarias() {
    let (_pasta, e) = banco();
    for sql in ["INSERT #t VALUES(3)", "UPDATE #t SET i=i+10", "DELETE #t", "TRUNCATE TABLE #t",
        "ALTER TABLE #t ADD c int", "DROP TABLE #t", "MERGE #t AS t USING (SELECT 3 AS i) AS s ON t.i=s.i \
        WHEN NOT MATCHED THEN INSERT VALUES(s.i);"] {
        let mut s = e.new_session();
        rodar(&e, &mut s, "CREATE TABLE #t(i int); INSERT #t VALUES(1),(2); BEGIN TRAN; \
            INSERT #t VALUES(4); SAVE TRAN s; INSERT #t VALUES(5); SAVE TRAN S");
        rodar(&e, &mut s, sql);
        rodar(&e, &mut s, "ROLLBACK TRAN s");
        assert_eq!(rodar(&e, &mut s, "SELECT * FROM #t ORDER BY i"), [["1"], ["2"], ["4"], ["5"]], "{sql}");
        rodar(&e, &mut s, sql);
        rodar(&e, &mut s, "ROLLBACK TRAN S; CREATE TABLE #nova (i int); ROLLBACK");
        assert_eq!(rodar(&e, &mut s, "SELECT * FROM #t ORDER BY i"), [["1"], ["2"]], "{sql}");
        erro(&e, &mut s, "SELECT i FROM #nova", 208);
        rodar(&e, &mut s, sql);
        e.close_session(&mut s);
    }
    let mut s = e.new_session();
    assert_eq!(rodar(&e, &mut s, "DECLARE @t TABLE(i int); INSERT @t VALUES(1),(2); \
        BEGIN TRAN; DELETE @t WHERE i=1; ROLLBACK; SELECT i FROM @t"), [["2"]]);
    rodar(&e, &mut s, "CREATE TABLE #t(i int PRIMARY KEY); INSERT #t VALUES(1); SET XACT_ABORT ON; \
        BEGIN TRAN; INSERT #t VALUES(2)");
    erro(&e, &mut s, "INSERT #t VALUES(2)", 2627);
    assert_eq!(rodar(&e, &mut s, "SELECT @@TRANCOUNT, COUNT(*), MAX(i) FROM #t"), [["0", "1", "1"]]);
}

#[test]
fn alter_calcula_colunas_existentes() {
    let (_pasta, e) = banco();
    for inicio in ["", "BEGIN TRAN;"] {
        let mut s = e.new_session();
        rodar(&e, &mut s, &format!("CREATE TABLE #t(i int); INSERT #t VALUES(2),(3); {inicio} \
            ALTER TABLE #t ADD c AS (i*2) PERSISTED, d AS (i+1)"));
        assert_eq!(rodar(&e, &mut s, "SELECT c,d FROM #t ORDER BY i"), [["4", "3"], ["6", "4"]]);
        if !inicio.is_empty() {
            rodar(&e, &mut s, "ROLLBACK");
            assert_eq!(rodar(&e, &mut s, "SELECT * FROM #t ORDER BY i"), [["2"], ["3"]]);
        }
    }
}

#[test]
fn rollback_preserva_identity_apenas_da_mesma_tabela() {
    let (_pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE TABLE #t(id int IDENTITY, v int); BEGIN TRAN; INSERT #t(v) VALUES(1); \
        ROLLBACK; INSERT #t(v) VALUES(2)");
    assert_eq!(rodar(&e, &mut s, "SELECT id FROM #t"), [["2"]]);
    rodar(&e, &mut s, "BEGIN TRAN; SAVE TRAN antes; INSERT #t(v) VALUES(3); DROP TABLE #t; \
        CREATE TABLE #t(id int IDENTITY(100,1), v int); INSERT #t(v) VALUES(100); ROLLBACK TRAN antes; \
        INSERT #t(v) VALUES(4); COMMIT");
    assert_eq!(rodar(&e, &mut s, "SELECT id FROM #t ORDER BY id"), [["2"], ["4"]]);
}

#[test]
fn rollback_respeita_temporarias_homonimas_da_procedure() {
    let (_pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE PROCEDURE p_temp AS BEGIN CREATE TABLE #t(i int); INSERT #t VALUES(3); SELECT i FROM #t; END");
    rodar(&e, &mut s, "CREATE PROCEDURE p_temp_rollback AS BEGIN CREATE TABLE #t(i int); INSERT #t VALUES(4); \
        ROLLBACK; SELECT i FROM #t; END");
    rodar(&e, &mut s, "CREATE TABLE #t(i int); INSERT #t VALUES(1); BEGIN TRAN; INSERT #t VALUES(2)");
    assert_eq!(rodar(&e, &mut s, "EXEC p_temp"), [["3"]]);
    assert_eq!(rodar(&e, &mut s, "SELECT i FROM #t ORDER BY i"), [["1"], ["2"]]);
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(rodar(&e, &mut s, "SELECT i FROM #t"), [["1"]]);
    rodar(&e, &mut s, "BEGIN TRAN; INSERT #t VALUES(2)");
    let sql = "BEGIN TRY EXEC p_temp_rollback; END TRY BEGIN CATCH SELECT ERROR_NUMBER(); END CATCH";
    let resultado = e.execute_in_session_strict(&mut s, sql).unwrap();
    assert!(resultado.result_sets.iter().any(|rs| rs.rows.first().is_some_and(|row| row[0].to_string_repr() == "1")));
    assert_eq!(rodar(&e, &mut s, "SELECT i, @@TRANCOUNT FROM #t"), [["1", "0"]]);
}
