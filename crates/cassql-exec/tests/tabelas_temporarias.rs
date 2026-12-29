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

// Resultados do SQL Server 2025.
#[test]
fn funcao_com_tabela_temporaria_e_recusada_na_criacao() {
    let (_pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE TABLE t(id int, [#c] int); INSERT t VALUES(1,1); CREATE TABLE #t(id int); INSERT #t VALUES(7)");
    rodar(&e, &mut s, "CREATE FUNCTION f() RETURNS int AS BEGIN RETURN 1 END");
    let escalar = |corpo: &str| format!("() RETURNS int AS BEGIN {corpo}; RETURN 1 END");
    let mut definicoes: Vec<String> = ["DELETE #t", "DELETE a FROM #t a", "UPDATE #t SET id=1", "INSERT #t VALUES(1)", "TRUNCATE TABLE #t",
        "DROP TABLE #t", "CREATE TABLE #x(i int)", "ALTER TABLE #t ADD z int", "CREATE INDEX i ON #t(id)", "SELECT 1 AS a INTO #y",
        "MERGE #t AS d USING t AS s ON d.id=s.id WHEN MATCHED THEN DELETE", "DECLARE @i int; SELECT @i=id FROM [#t]",
        "DECLARE @i int=(SELECT MAX(id) FROM tempdb..#t)", "IF EXISTS(SELECT 1 FROM ##g) RETURN 2", "WHILE 1=0 BEGIN DELETE #t END",
        "DECLARE @x TABLE(i int); INSERT @x OUTPUT inserted.i INTO #t VALUES(1)", "DECLARE @x TABLE(i int); DELETE #a FROM @x #a",
        "DECLARE c CURSOR FOR SELECT id FROM #t", "EXEC #p"].iter().map(|corpo| escalar(corpo)).collect();
    definicoes.push("() RETURNS TABLE AS RETURN SELECT * FROM #t".into());
    definicoes.push("() RETURNS TABLE AS RETURN (SELECT id FROM t WHERE id IN (SELECT id FROM #t))".into());
    definicoes.push("() RETURNS @r TABLE(i int) AS BEGIN INSERT @r SELECT id FROM #t; RETURN END".into());
    for definicao in &definicoes {
        for comando in ["CREATE FUNCTION nova", "CREATE OR ALTER FUNCTION nova", "ALTER FUNCTION f", "CREATE OR ALTER FUNCTION f", "ALTER FUNCTION falta"] {
            erro(&e, &mut s, &format!("{comando}{definicao}"), 2772);
        }
    }
    let falha = e.execute_in_session_strict(&mut s, "CREATE FUNCTION nova() RETURNS int AS BEGIN DELETE #t; RETURN 1 END").unwrap_err();
    assert_eq!(classify_error(&falha), (2772, 1, 16, "Cannot access temporary tables from within a function.".into()));
    assert_eq!(rodar(&e, &mut s, "SELECT dbo.f(), OBJECT_ID('dbo.nova'), (SELECT SUM(id) FROM #t)"), [["1", "NULL", "7"]]);

    // Variável de tabela, coluna, alias, cursor e texto com `#` continuam aceitos.
    for (i, corpo) in ["DECLARE @x TABLE(i int); INSERT @x VALUES(1),(2); UPDATE @x SET i=2; DELETE @x WHERE i=1",
        "DECLARE @x TABLE(i int, [#c] int); INSERT @x(i,#c) SELECT id,#c FROM t; UPDATE @x SET #c=2",
        "DECLARE @i int; SELECT @i=#a.id FROM t #a", "DECLARE @i int=LEN('#t') /* #t */"].iter().enumerate() {
        rodar(&e, &mut s, &format!("CREATE FUNCTION boa{i}{}", escalar(corpo)));
        assert_eq!(rodar(&e, &mut s, &format!("SELECT dbo.boa{i}()")), [["1"]], "{corpo}");
    }
    rodar(&e, &mut s, "CREATE PROCEDURE p AS BEGIN DELETE #t; END");
    rodar(&e, &mut s, "EXEC p");
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*) FROM #t"), [["0"]]);
}

#[test]
fn funcao_antiga_nao_muda_a_temporaria_de_quem_chama() {
    let (pasta, e) = banco();
    let mut s = e.new_session();
    let escritas = ["DELETE #t", "DELETE a FROM #t a", "UPDATE #t SET id=1", "INSERT #t VALUES(1)", "TRUNCATE TABLE #t", "DROP TABLE #t",
        "ALTER TABLE #t ADD z int", "CREATE INDEX i ON #t(id)", "SELECT 1 AS a INTO ##y", "CREATE TABLE ##y(a int)",
        "WITH c AS (SELECT id FROM #t) DELETE c", "MERGE #t AS d USING (SELECT 7 AS id) AS s ON d.id=s.id WHEN MATCHED THEN DELETE",
        "DECLARE @x TABLE(i int); INSERT @x OUTPUT inserted.i INTO #t VALUES(1)", "EXEC('DELETE #t')"];
    let antiga = |nome: &str, cabecalho: &str, corpo: &str| {
        let mut cat = e.catalog.lock().unwrap();
        let mut funcao = cat.get_function_in_db("master", "dbo", nome).unwrap().clone();
        funcao.body_sql = corpo.into();
        funcao.definition_sql = format!("CREATE FUNCTION {nome}() RETURNS {cabecalho} AS {corpo}");
        cat.alter_function_in_db("master", funcao).unwrap();
    };
    for (i, escrita) in escritas.iter().enumerate() {
        rodar(&e, &mut s, &format!("CREATE FUNCTION f{i}() RETURNS int AS BEGIN RETURN 1 END"));
        antiga(&format!("f{i}"), "int", &format!("BEGIN {escrita}; RETURN 1 END"));
    }
    rodar(&e, &mut s, "CREATE FUNCTION le() RETURNS int AS BEGIN RETURN 1 END");
    antiga("le", "int", "BEGIN RETURN (SELECT SUM(id) FROM #t) END");
    rodar(&e, &mut s, "CREATE FUNCTION propria() RETURNS int AS BEGIN RETURN 1 END");
    antiga("propria", "int", "BEGIN DROP TABLE IF EXISTS #y; CREATE TABLE #y(i int); INSERT #y VALUES(1),(2); SELECT 1 AS id INTO #t; \
        DELETE #t; RETURN (SELECT SUM(i) FROM #y)+(SELECT COUNT(*) FROM #t) END");
    rodar(&e, &mut s, "CREATE FUNCTION tabela() RETURNS @r TABLE(i int) AS BEGIN RETURN END");
    antiga("tabela", "@r TABLE(i int)", "BEGIN INSERT @r VALUES(3); DELETE #t; RETURN END");
    e.catalog.lock().unwrap().flush_pending().unwrap();
    e.close_session(&mut s);
    drop(e);

    let e = Engine::open(pasta.0.clone()).unwrap();
    for inicio in ["", "BEGIN TRAN"] {
        let mut s = e.new_session();
        rodar(&e, &mut s, &format!("CREATE TABLE #t(id int); INSERT #t VALUES(7),(8); {inicio}"));
        for (i, escrita) in escritas.iter().enumerate() {
            let falha = e.execute_in_session_strict(&mut s, &format!("SELECT dbo.f{i}()")).unwrap_err();
            assert_eq!(classify_error(&falha).0, 2772, "{escrita}: {falha}");
            assert_eq!(rodar(&e, &mut s, "SELECT * FROM #t ORDER BY id"), [["7"], ["8"]], "{escrita}");
            erro(&e, &mut s, "SELECT * FROM ##y", 208);
        }
        // A `#temp` criada pela própria função existe só dentro dela, mesmo com o nome da de quem chama.
        assert_eq!(rodar(&e, &mut s, "SELECT dbo.propria(), dbo.propria()"), [["3", "3"]]);
        erro(&e, &mut s, "SELECT * FROM #y", 208);
        erro(&e, &mut s, "SELECT * FROM dbo.tabela()", 2772);
        assert_eq!(rodar(&e, &mut s, "SELECT dbo.le(), COUNT(*) FROM #t"), [["15", "2"]]);
        // Quem chama grava na própria `#temp` com o valor da função.
        rodar(&e, &mut s, "INSERT #t SELECT dbo.le()");
        assert_eq!(rodar(&e, &mut s, "SELECT SUM(id) FROM #t"), [["30"]]);
        e.close_session(&mut s);
    }
    let mut s = e.new_session();
    rodar(&e, &mut s, "ALTER FUNCTION f0() RETURNS int AS BEGIN RETURN 5 END");
    assert_eq!(rodar(&e, &mut s, "SELECT dbo.f0()"), [["5"]]);
    rodar(&e, &mut s, "DROP FUNCTION f1");
}

// Resultados do SQL Server 2025.
#[test]
fn subconsulta_no_output_e_recusada_sem_gravar() {
    let (pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE TABLE t(id int, v int); INSERT t VALUES(1,1),(2,2); CREATE TABLE l(a int); \
        CREATE TABLE #t(id int); INSERT #t VALUES(7)");
    for sql in ["INSERT t OUTPUT (SELECT 1) VALUES(3,3)", "INSERT t OUTPUT (SELECT MAX(v) FROM t) AS m INTO l(a) VALUES(3,3)",
        "UPDATE t SET v=5 OUTPUT inserted.id, (SELECT 1)", "DELETE t OUTPUT deleted.id, 1+(SELECT COUNT(*) FROM l)",
        "MERGE t AS d USING (VALUES(9)) s(i) ON d.id=s.i WHEN NOT MATCHED THEN INSERT VALUES(9,9) OUTPUT $action, (SELECT 1);",
        "DELETE t OUTPUT CASE WHEN EXISTS(SELECT 1 FROM l) THEN 1 ELSE 0 END", "DELETE t OUTPUT CASE WHEN deleted.id IN (SELECT a FROM l) THEN 1 ELSE 0 END",
        "DELETE t OUTPUT IIF(deleted.id > ALL(SELECT a FROM l),1,0)", "DELETE #t OUTPUT (SELECT 1)", "DELETE falta OUTPUT (SELECT nada FROM falta)",
        "DECLARE @x TABLE(i int); INSERT @x OUTPUT (SELECT 1) VALUES(1)", "INSERT l VALUES(1); DELETE t OUTPUT (SELECT 1)",
        "IF 1=0 DELETE t OUTPUT (SELECT 1)", "EXEC('DELETE t OUTPUT (SELECT 1)')", "CREATE PROCEDURE nova AS DELETE t OUTPUT (SELECT 1)",
        "CREATE TRIGGER g ON l AFTER INSERT AS DELETE t OUTPUT (SELECT 1)"] {
        erro(&e, &mut s, sql, 10705);
    }
    let falha = e.execute_in_session_strict(&mut s, "DELETE t OUTPUT (SELECT 1)").unwrap_err();
    assert_eq!(classify_error(&falha), (10705, 1, 15, "Subqueries are not allowed in the OUTPUT clause.".into()));
    let linha = "BEGIN TRY EXEC('\nDELETE t\nOUTPUT deleted.id,\n 1 +\n  (SELECT 1)'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(); END CATCH";
    assert_eq!(rodar(&e, &mut s, linha), [["10705", "5"]]);
    const TUDO: &str = "SELECT COUNT(*), SUM(v), (SELECT COUNT(*) FROM l), OBJECT_ID('dbo.nova'), (SELECT COUNT(*) FROM #t) FROM t";
    assert_eq!(rodar(&e, &mut s, TUDO), [["2", "3", "0", "NULL", "1"]]);

    // Fora do OUTPUT, a subconsulta continua aceita.
    assert_eq!(rodar(&e, &mut s, "UPDATE t SET v=(SELECT 4) OUTPUT inserted.v+1 AS n, UPPER('a') WHERE id IN (SELECT 1)"), [["5", "A"]]);
    assert_eq!(rodar(&e, &mut s, "INSERT t OUTPUT inserted.id SELECT id+10, v FROM t WHERE id=(SELECT MAX(id) FROM t)"), [["12"]]);
    rodar(&e, &mut s, "INSERT t OUTPUT inserted.id INTO l VALUES((SELECT 20),6)");
    assert_eq!(rodar(&e, &mut s, "DELETE t OUTPUT deleted.id WHERE id=(SELECT MAX(id) FROM t); SELECT a FROM l"), [["20"]]);

    // Procedure gravada antes da recusa: a pasta abre, e a chamada é recusada sem gravar.
    rodar(&e, &mut s, "CREATE PROCEDURE antiga AS SELECT 1");
    {
        let mut cat = e.catalog.lock().unwrap();
        let mut antiga = cat.get_procedure_in_db("master", "dbo", "antiga").unwrap().clone();
        antiga.body_sql = "INSERT l VALUES(5); DELETE t OUTPUT (SELECT 1)".into();
        antiga.definition_sql = format!("CREATE PROCEDURE antiga AS {}", antiga.body_sql);
        cat.alter_procedure_in_db("master", antiga).unwrap();
        cat.flush_pending().unwrap();
    }
    e.close_session(&mut s);
    drop(e);
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    erro(&e, &mut s, "EXEC antiga", 10705);
    assert_eq!(rodar(&e, &mut s, "SELECT COUNT(*), (SELECT COUNT(*) FROM l) FROM t"), [["3", "1"]]);
}

// Resultados do SQL Server 2025.
#[test]
fn funcao_com_efeito_colateral_e_recusada_na_criacao() {
    let (_pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE TABLE t(id int, v int); INSERT t VALUES(1,1); CREATE TABLE l(a int); CREATE SEQUENCE sq; CREATE SYNONYM sy FOR t");
    rodar(&e, &mut s, "CREATE VIEW vw AS SELECT id, v FROM t");
    rodar(&e, &mut s, "CREATE PROCEDURE p AS SELECT 1 AS a");
    rodar(&e, &mut s, "CREATE FUNCTION f() RETURNS int AS BEGIN RETURN 1 END");
    let escalar = |corpo: &str| format!("() RETURNS int AS BEGIN {corpo}; RETURN 1 END");
    let recusa = |s: &mut SessionState, sql: &str, estado: u8, operador: &str| {
        let falha = e.execute_in_session_strict(s, sql).map(|_| ()).expect_err(sql);
        assert_eq!(classify_error(&falha), (443, estado, 16, format!("Invalid use of a side-effecting operator '{operador}' within a function.")), "{sql}");
    };
    const X: &str = "DECLARE @x TABLE(i int);";
    for (corpo, estado, operador) in [
        ("INSERT t VALUES(1,1)", 15, "INSERT"), ("UPDATE t SET v=1", 15, "UPDATE"), ("DELETE dbo.t", 15, "DELETE"), ("DELETE a FROM t a", 15, "DELETE"),
        ("INSERT vw VALUES(1,1)", 15, "INSERT"), ("UPDATE vw SET v=1", 15, "UPDATE"), ("DELETE sy", 15, "DELETE"), ("DELETE master.dbo.t", 15, "DELETE"),
        ("WITH c AS (SELECT * FROM t) DELETE c", 15, "DELETE"), ("WITH c AS (SELECT * FROM t) UPDATE c SET v=1", 15, "UPDATE"),
        ("WITH c AS (SELECT * FROM t), d AS (SELECT * FROM c) DELETE x FROM d x", 15, "DELETE"), ("DELETE x FROM (SELECT * FROM t) x", 15, "DELETE"),
        ("MERGE t AS d USING (VALUES(1)) s(i) ON d.id=s.i WHEN MATCHED THEN DELETE;", 15, "MERGE"), ("TRUNCATE TABLE t", 15, "TRUNCATE TABLE"),
        ("DECLARE @x TABLE(i int); INSERT @x OUTPUT inserted.i INTO l VALUES(1)", 15, "INSERT"), ("DECLARE @x TABLE(i int); DELETE @x OUTPUT deleted.i INTO l", 15, "DELETE"),
        ("DECLARE @x TABLE(i int); UPDATE t SET v=1 FROM @x a WHERE a.i=t.id", 15, "UPDATE"), ("DECLARE @x TABLE(i int); INSERT @x EXEC p", 14, "INSERT EXEC"),
        ("DECLARE c CURSOR FOR SELECT id FROM t; OPEN c; DELETE t WHERE CURRENT OF c", 14, "DELETE CURSOR"), ("UPDATE t SET v=1 WHERE CURRENT OF c", 14, "UPDATE CURSOR"),
        ("SELECT 1 AS a INTO nova", 15, "SELECT INTO"), ("CREATE TABLE nova(i int)", 15, "CREATE TABLE"), ("ALTER TABLE t ADD z int", 15, "ALTER TABLE"),
        ("DROP TABLE t", 14, "DROP OBJECT"), ("DROP TABLE IF EXISTS falta", 14, "DROP OBJECT"), ("DROP VIEW vw", 14, "DROP OBJECT"), ("DROP PROCEDURE p", 14, "DROP OBJECT"),
        ("DROP SEQUENCE sq", 14, "DROP OBJECT"), ("DROP SYNONYM sy", 14, "DROP OBJECT"), ("CREATE INDEX ix ON t(id)", 14, "CREATE INDEX"), ("DROP INDEX ix ON t", 14, "DROP INDEX"),
        ("ALTER INDEX ALL ON t REBUILD", 14, "ALTER INDEX"), ("CREATE TYPE ty FROM int", 15, "CREATE TYPE"), ("DROP TYPE ty", 15, "DROP TYPE"),
        ("CREATE SEQUENCE s2", 14, "CREATE SEQUENCE"), ("ALTER SEQUENCE sq RESTART", 14, "CREATE SEQUENCE"), ("CREATE SYNONYM s3 FOR t", 14, "CREATE SYNONYM"),
        ("ALTER SCHEMA dbo TRANSFER x.t", 14, "ALTER SCHEMA"), ("DROP SCHEMA x", 14, "DROP SCHEMA"), ("CREATE DATABASE zz", 15, "CREATE DATABASE"),
        ("DROP DATABASE zz", 15, "DROP DATABASE"), ("ALTER DATABASE zz SET READ_ONLY", 15, "ALTER DATABASE"), ("DISABLE TRIGGER ALL ON t", 14, "ENABLE DISABLE TRIGGER"),
        ("CREATE LOGIN lx WITH PASSWORD='Abc!23456'", 14, "CREATE LOGIN"), ("DROP LOGIN lx", 14, "DROP LOGIN"), ("CREATE USER ux WITHOUT LOGIN", 14, "CREATE USER"),
        ("CREATE ROLE rx", 14, "CREATE ROLE"), ("ALTER ROLE rx ADD MEMBER dbo", 14, "ADD/DROP ROLE MEMBER"), ("ALTER ROLE rx WITH NAME=ry", 14, "ALTER ROLE"),
        ("ALTER SERVER ROLE sysadmin ADD MEMBER sa", 14, "ADD/DROP SERVER ROLE MEMBER"), ("GRANT SELECT ON t TO public", 14, "GRANT"), ("REVOKE SELECT ON t TO public", 14, "GRANT"),
        ("ALTER AUTHORIZATION ON DATABASE::master TO sa", 14, "ALTER AUTHORIZATION"), ("CREATE MASTER KEY ENCRYPTION BY PASSWORD='Abc!23456'", 14, "CREATE MASTER KEY"),
        ("DROP SYMMETRIC KEY k", 14, "DROP SYMMETRIC KEY"), ("DROP ASSEMBLY a", 14, "DROP ASSEMBLY"),
        ("BACKUP DATABASE master TO DISK='nul'", 15, "BACKUP DATABASE"), ("RESTORE DATABASE zz FROM DISK='nul'", 15, "RESTORE DATABASE"),
        ("RECONFIGURE", 15, "CONFIGURE"), ("DBCC CHECKIDENT('t')", 15, "DBCC"),
        ("BEGIN TRAN", 15, "BEGIN TRANSACTION"), ("COMMIT", 15, "COMMIT TRANSACTION"), ("ROLLBACK", 15, "ROLLBACK TRANSACTION"), ("SAVE TRAN s", 15, "SAVEPOINT"),
        ("EXEC('DELETE t')", 14, "EXECUTE STRING"), ("IF 1=0 DELETE t", 15, "DELETE"), ("DECLARE @i int; IF 1=1 SET @i=1 ELSE INSERT t VALUES(1,1)", 15, "INSERT"),
        ("WHILE 1=0 BEGIN DELETE t END", 15, "DELETE"), ("DELETE t; BEGIN TRAN", 15, "DELETE"),
    ] {
        let corpo = escalar(corpo);
        for comando in ["CREATE FUNCTION nova", "CREATE OR ALTER FUNCTION f", "ALTER FUNCTION f", "ALTER FUNCTION falta"] {
            recusa(&mut s, &format!("{comando}{corpo}"), estado, operador);
        }
    }
    recusa(&mut s, "CREATE FUNCTION nova() RETURNS @r TABLE(i int) AS BEGIN INSERT @r VALUES(1); DELETE t; RETURN END", 15, "DELETE");
    let linha = "BEGIN TRY EXEC('\nCREATE FUNCTION nova() RETURNS int AS BEGIN\n DECLARE @i int;\n INSERT t\n  VALUES(1,1);\n RETURN 1 END'); END TRY \
        BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(); END CATCH";
    assert_eq!(rodar(&e, &mut s, linha), [["443", "4"]]);
    let repetida = "BEGIN TRY EXEC('CREATE FUNCTION f() RETURNS int AS BEGIN\n DECLARE @i int;\n RETURN 1 END'); END TRY BEGIN CATCH SELECT ERROR_NUMBER(), ERROR_LINE(); END CATCH";
    assert_eq!(rodar(&e, &mut s, repetida), [["2714", "1"]]);
    for (corpo, palavra) in [("CREATE SCHEMA s9", "SCHEMA"), ("CREATE VIEW v9 AS SELECT 1 AS a", "VIEW")] {
        let falha = e.execute_in_session_strict(&mut s, &format!("CREATE FUNCTION nova{}", escalar(corpo))).unwrap_err();
        assert_eq!(classify_error(&falha), (156, 1, 15, format!("Incorrect syntax near the keyword '{palavra}'.")), "{corpo}");
    }
    for corpo in ["DECLARE @i int=NEXT VALUE FOR sq", "DECLARE @i int; SELECT @i=NEXT VALUE FOR sq"] {
        let falha = e.execute_in_session_strict(&mut s, &format!("CREATE FUNCTION nova{}", escalar(corpo))).unwrap_err();
        let (numero, estado, severidade, texto) = classify_error(&falha);
        assert_eq!((numero, estado, severidade), (11719, 1, 15), "{corpo}");
        assert!(texto.starts_with("NEXT VALUE FOR function is not allowed in check constraints, default objects,"), "{texto}");
    }
    // A `#temp` e o parâmetro READONLY são recusados antes.
    erro(&e, &mut s, &format!("CREATE FUNCTION nova{}", escalar("BEGIN TRAN; DELETE #t")), 2772);
    rodar(&e, &mut s, "CREATE TYPE lista AS TABLE(i int)");
    erro(&e, &mut s, "CREATE FUNCTION nova(@p lista READONLY) RETURNS int AS BEGIN DELETE t; DELETE @p; RETURN 1 END", 10700);
    assert_eq!(rodar(&e, &mut s, "SELECT dbo.f(), OBJECT_ID('dbo.nova'), COUNT(*), SUM(v), @@TRANCOUNT FROM t"), [["1", "NULL", "1", "1", "0"]]);

    for (i, corpo) in [&format!("{X} INSERT @x VALUES(1),(2); UPDATE @x SET i=2; DELETE @x WHERE i=2"),
        &format!("{X} WITH c AS (SELECT * FROM @x) DELETE c"), &format!("{X} DELETE t FROM @x t"), &format!("{X} UPDATE a SET i=t.id FROM @x a JOIN t ON t.id=a.i"),
        &format!("{X} MERGE @x AS d USING (VALUES(1)) s(i) ON d.i=s.i WHEN NOT MATCHED THEN INSERT VALUES(1);"),
        &format!("{X} DECLARE @y TABLE(i int); INSERT @x OUTPUT inserted.i INTO @y SELECT id FROM t"),
        "DECLARE @i int; SELECT @i=id FROM t; SET @i=(SELECT MAX(id) FROM t)", "DECLARE @i int=0; IF @i=0 SET @i=1; WHILE @i<3 SET @i+=1",
        "DECLARE @i int; DECLARE c CURSOR LOCAL FOR SELECT id FROM t; OPEN c; FETCH NEXT FROM c INTO @i; CLOSE c; DEALLOCATE c",
        "DECLARE @d datetime=GETDATE()", "GOTO fim; fim: DECLARE @i int"].iter().enumerate() {
        rodar(&e, &mut s, &format!("CREATE FUNCTION boa{i}{}", escalar(corpo)));
        assert_eq!(rodar(&e, &mut s, &format!("SELECT dbo.boa{i}()")), [["1"]], "{corpo}");
    }
    rodar(&e, &mut s, &format!("CREATE FUNCTION aninhada{}", escalar(&format!("{X} DELETE q FROM (SELECT * FROM (SELECT * FROM @x) a) q"))));
    // O SQL Server só confere a procedure e o objeto que ainda não existe quando a função roda.
    for (i, corpo) in ["EXEC p", "DECLARE @r int; EXEC @r=dbo.p", "EXEC sp_executesql N'SELECT 1'", "DELETE falta", "INSERT falta VALUES(1)", "DELETE a FROM falta a",
        "MERGE falta AS d USING (VALUES(1)) s(i) ON d.id=s.i WHEN MATCHED THEN DELETE;", "DECLARE @x TABLE(i int); INSERT @x OUTPUT inserted.i INTO falta VALUES(1)"].iter().enumerate() {
        rodar(&e, &mut s, &format!("CREATE FUNCTION tardia{i}{}", escalar(corpo)));
    }
    rodar(&e, &mut s, "CREATE FUNCTION linhas() RETURNS @r TABLE(i int) AS BEGIN INSERT @r SELECT id FROM t; UPDATE @r SET i=2; RETURN END");
    assert_eq!(rodar(&e, &mut s, "SELECT i FROM dbo.linhas()"), [["2"]]);
}

// Só a criação e a alteração recusam: a função gravada por versão anterior roda como antes.
#[test]
fn funcao_antiga_com_efeito_colateral_continua_rodando() {
    let (pasta, e) = banco();
    let mut s = e.new_session();
    rodar(&e, &mut s, "CREATE TABLE t(id int, v int); INSERT t VALUES(1,1); CREATE SEQUENCE sq START WITH 5");
    let antigas = [("ins", "INSERT t VALUES(2,2); RETURN 1", "1"), ("upd", "UPDATE t SET v=9 WHERE id=1; RETURN 2", "2"),
        ("tran", "BEGIN TRAN; INSERT t VALUES(3,3); COMMIT; RETURN 3", "3"), ("texto", "EXEC('DELETE t WHERE id=2'); RETURN 4", "4"),
        ("seq", "RETURN NEXT VALUE FOR sq", "5")];
    for (nome, corpo, _) in antigas {
        rodar(&e, &mut s, &format!("CREATE FUNCTION {nome}() RETURNS int AS BEGIN RETURN 1 END"));
        let mut cat = e.catalog.lock().unwrap();
        let mut funcao = cat.get_function_in_db("master", "dbo", nome).unwrap().clone();
        funcao.body_sql = format!("BEGIN {corpo} END");
        funcao.definition_sql = format!("CREATE FUNCTION {nome}() RETURNS int AS {}", funcao.body_sql);
        cat.alter_function_in_db("master", funcao).unwrap();
        cat.flush_pending().unwrap();
    }
    e.close_session(&mut s);
    drop(e);
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    for (nome, _, valor) in antigas { assert_eq!(rodar(&e, &mut s, &format!("SELECT dbo.{nome}()")), [[valor]], "{nome}"); }
    assert_eq!(rodar(&e, &mut s, "SELECT id, v, @@TRANCOUNT FROM t ORDER BY id"), [["1", "9", "0"], ["3", "3", "0"]]);
    erro(&e, &mut s, "ALTER FUNCTION ins() RETURNS int AS BEGIN INSERT t VALUES(2,2); RETURN 1 END", 443);
}
