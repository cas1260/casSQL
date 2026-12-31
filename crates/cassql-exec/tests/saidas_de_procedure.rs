//! Parâmetros de saída e código de retorno pertencem à chamada que os produziu.
use cassql_exec::Engine;

#[test]
fn saidas_e_retorno_nao_passam_da_procedure_interna_para_a_externa() {
    let dir = std::env::temp_dir().join(format!("cassql-saidas-{}", std::process::id()));
    let engine = Engine::open(dir.clone()).unwrap();
    let mut s = engine.new_session();
    for sql in [
        "CREATE PROCEDURE dentro @r int OUTPUT AS BEGIN SET @r = 7; RETURN 3 END",
        "CREATE PROCEDURE fora @r int OUTPUT AS BEGIN EXEC dentro @r = @r OUTPUT; SET @r = 50 END",
        "CREATE PROCEDURE sem_retorno AS BEGIN DECLARE @i int; EXEC dentro @r = @i OUTPUT END",
    ] {
        engine.execute_in_session_strict(&mut s, sql).unwrap();
    }
    for (sql, expected) in [
        ("DECLARE @x int; EXEC fora @r = @x OUTPUT; SELECT @x", "50"),
        ("DECLARE @x int; EXEC fora @x OUTPUT; SELECT @x", "50"),
        ("DECLARE @rc int; EXEC @rc = sem_retorno; SELECT @rc", "0"),
        ("DECLARE @rc int, @x int; EXEC @rc = dentro @x OUTPUT; SELECT CONCAT(@rc, ' ', @x)", "3 7"),
        ("DECLARE @x int, @y int, @z int; EXEC sp_executesql N'SELECT @a = 1, @b = 2, @c = 3', N'@a int OUTPUT, @b int OUTPUT, @c int OUTPUT', \
          @x OUTPUT, @y OUTPUT, @z OUTPUT; SELECT CONCAT(@x, @y, @z)", "123"),
        // As variáveis têm o nome dos parâmetros, trocados: vale a posição.
        ("DECLARE @a int, @b int; EXEC sp_executesql N'SELECT @a = 1, @b = 2', N'@a int OUTPUT, @b int OUTPUT', @b OUTPUT, @a OUTPUT; SELECT CONCAT(@a, @b)", "21"),
        ("DECLARE @x int; EXEC sp_executesql N'EXEC dentro @i OUTPUT; SET @o = @i + 1', N'@i int, @o int OUTPUT', 0, @x OUTPUT; SELECT @x", "8"),
    ] {
        assert_eq!(engine.execute_in_session_strict(&mut s, sql).unwrap().rows, [[expected]], "{sql}");
    }
    engine.close_session(&mut s);
    drop(engine);
    std::fs::remove_dir_all(dir).unwrap();
}
