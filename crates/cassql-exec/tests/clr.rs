//! CLR: funções escalares em C#, de ponta a ponta.

use cassql_core::{CasError, config::ClrConfig};
use cassql_exec::{Engine, ExecEvent, SessionState, finalize_error};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

fn dotnet(args: &[&str], saida: Option<&Path>) {
    let raiz = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut cmd = Command::new("dotnet");
    cmd.current_dir(raiz).args(args);
    if let Some(pasta) = saida {
        cmd.arg("-o").arg(pasta);
    }
    assert!(cmd.status().unwrap().success(), "dotnet {args:?}");
}

/// Publica o auxiliar ao lado do executável de teste e compila o exemplo, uma vez.
fn exemplo() -> &'static [u8] {
    static DLL: OnceLock<Vec<u8>> = OnceLock::new();
    DLL.get_or_init(|| {
        let clr = std::env::current_exe().unwrap().parent().unwrap().join("clr");
        dotnet(&["publish", "tools/cassql-clr/cassql-clr.csproj", "-c", "Release", "--no-self-contained", "-p:UseAppHost=false"], Some(&clr));
        // Como o instalador: o AppContainer só lê a pasta do auxiliar.
        #[cfg(windows)]
        assert!(Command::new("icacls").arg(&clr).args(["/grant:r", "*S-1-15-2-1:(OI)(CI)RX", "/T"]).status().unwrap().success(), "icacls");
        compilar("tools/cassql-clr/tests/Exemplo.csproj")
    })
}

fn compilar(projeto: &str) -> Vec<u8> {
    let saida = std::env::temp_dir().join(format!("cassql_clr_exemplo_{}", uuid::Uuid::new_v4()));
    dotnet(&["build", projeto, "-c", "Release"], Some(&saida));
    let bytes = std::fs::read(saida.join("Exemplo.dll")).unwrap();
    let _ = std::fs::remove_dir_all(saida);
    bytes
}

struct Banco {
    dir: PathBuf,
    logs: PathBuf,
    engine: Engine,
    sessao: SessionState,
}

impl Banco {
    fn novo() -> Self {
        Self::com(exemplo())
    }

    fn com(dll: &[u8]) -> Self {
        Self::configurado(dll, None)
    }

    fn configurado(dll: &[u8], config: Option<ClrConfig>) -> Self {
        let dll: String = dll.iter().map(|b| format!("{b:02X}")).collect();
        let mut b = Self::vazio(config);
        b.ver("EXEC sp_configure 'clr enabled', 1; RECONFIGURE;");
        b.ver(&format!("CREATE ASSEMBLY Exemplo FROM 0x{dll} WITH PERMISSION_SET = SAFE"));
        let hash = b.ver("SELECT HASHBYTES('SHA2_512', content) FROM sys.assembly_files WHERE file_id = 1");
        let hash = hash.trim_start_matches("0x");
        b.ver(&format!("EXEC sys.sp_add_trusted_assembly @hash = 0x{hash}, @description = N'Exemplo'"));
        b.ver("CREATE FUNCTION dbo.Dobro(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Funcoes].Dobro");
        b.ver("CREATE FUNCTION dbo.Saudacao(@nome nvarchar(100)) RETURNS nvarchar(200) AS EXTERNAL NAME Exemplo.[Funcoes].Saudacao");
        b
    }

    fn vazio(config: Option<ClrConfig>) -> Self {
        let dir = std::env::temp_dir().join(format!("cassql_clr_{}", uuid::Uuid::new_v4()));
        let mut engine = Engine::open_with_buffer_pool(dir.clone(), 256).unwrap_or_else(|e| panic!("abrir: {e}"));
        // Como o servidor: logs fora da pasta de dados (exigência do CLR).
        let logs = dir.with_extension("logs");
        std::fs::create_dir_all(&logs).unwrap();
        engine.configure_clr(config, logs.clone());
        let sessao = engine.new_session();
        let mut b = Self { dir, logs, engine, sessao };
        b.ver("CREATE DATABASE ClrDemo");
        b.ver("USE ClrDemo");
        b
    }

    #[track_caller]
    fn ver(&mut self, sql: &str) -> String {
        let r = self.engine.execute_in_session_strict(&mut self.sessao, sql).unwrap_or_else(|e| panic!("{sql:.120}: {e}"));
        r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";")
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_dir_all(&self.logs);
    }
}

#[test]
fn conversoes_explicitas_proibidas_de_udt_dao_529() {
    use cassql_catalog::{ClrUserTypeMeta, UserTypeMeta};
    let mut b = Banco::vazio(None);
    // Só os metadados de Ponto: a conversão proibida independe do binário e até do valor.
    b.engine.catalog.lock().unwrap().create_user_type_in_db("ClrDemo", UserTypeMeta {
        object_id: 0, table_object_id: 0, database: "ClrDemo".into(), schema: "dbo".into(), name: "Ponto".into(),
        base_type: String::new(), not_null: false, is_table_type: false, columns: Vec::new(), constraints: Vec::new(), created_at_ms: 0,
        clr: Some(ClrUserTypeMeta { assembly_id: 1024, class: "Ponto".into(),
            assembly_qualified_name: "Ponto, Exemplo, Version=1.0.0.0, Culture=neutral, PublicKeyToken=null".into(),
            maximum: 9, fixed_length: true, byte_ordered: true, native: true }),
    }).unwrap();
    b.ver("CREATE TABLE dbo.pontos (p dbo.Ponto); INSERT dbo.pontos VALUES (NULL)");
    for target in ["sql_variant", "int", "bigint", "smallint", "tinyint", "bit", "decimal(9,2)", "float", "real", "money",
        "date", "datetime", "datetime2", "time", "uniqueidentifier", "text", "ntext", "image", "rowversion"] {
        for expr in [format!("CAST(p AS {target})"), format!("CONVERT({target}, p)"), format!("TRY_CAST(p AS {target})")] {
            let sql = format!("SELECT {expr} FROM dbo.pontos");
            let result = b.engine.execute_in_session_strict(&mut b.sessao, &sql);
            assert!(matches!(result, Err(CasError::Sql { number: 529, .. })), "{sql}: {result:?}");
        }
    }
    for sql in ["SELECT CAST(1 AS dbo.Ponto)", "SELECT CAST(GETDATE() AS dbo.Ponto)", "SELECT TRY_CAST(1 AS dbo.Ponto)"] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number: 529, .. })), "{sql}: {result:?}");
    }
    for (target, expected) in [("char(20)", 257), ("varchar(20)", 257), ("nchar(20)", 257), ("nvarchar(20)", 257),
        ("int", 206), ("bigint", 206), ("datetime", 206), ("sql_variant", 206), ("xml", 206), ("rowversion", 206),
        ("text", 206), ("ntext", 206), ("image", 206), ("binary(9)", 257), ("varbinary(9)", 257)] {
        let sql = format!("DECLARE @p dbo.Ponto; DECLARE @x {target} = @p");
        let result = b.engine.execute_in_session_strict(&mut b.sessao, &sql);
        assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
    }
}

#[test]
#[ignore = "exige o .NET 10"]
fn erros_de_membros_tamanhos_e_declaracoes_clr() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.pontos (p dbo.Ponto); INSERT dbo.pontos VALUES (N'1,2')");
    for (sql, expected) in [
        ("SELECT p.x FROM dbo.pontos", 6592),
        ("SELECT p.NaoHa FROM dbo.pontos", 6592),
        ("UPDATE dbo.pontos SET p.x = 5", 6592),
        ("SELECT p.NaoHa() FROM dbo.pontos", 6506),
        ("SELECT p.tostring() FROM dbo.pontos", 6506),
        ("SELECT CAST(0x00 AS dbo.Ponto)", 6235),
        ("SELECT CAST(0x0080000001800000020000 AS dbo.Ponto)", 6234),
        ("SELECT CAST(p AS binary(4)) FROM dbo.pontos", 9801),
        ("SELECT CONVERT(varbinary(4), p) FROM dbo.pontos", 9801),
        ("SELECT CAST(p AS binary(12)) FROM dbo.pontos", 6207),
        ("SELECT CAST(p AS xml) FROM dbo.pontos", 40517),
        ("DECLARE @p dbo.Ponto = N'1,2'; DECLARE @i int = @p", 206),
        ("DECLARE @p dbo.Ponto = 1", 206),
        ("DECLARE @p dbo.Ponto = N'1,2'; IF @p = 1 PRINT 1", 206),
        ("DECLARE @p dbo.Ponto = N'1,2'; SET @p = 1", 206),
        ("DECLARE @p dbo.Ponto = N'1,2'; SELECT @p + 1", 403),
        ("DECLARE @p dbo.Ponto = N'1,2'; DECLARE @v nvarchar(20) = @p", 257),
        ("SELECT p FROM dbo.pontos UNION ALL SELECT 0x00", 6235),
        ("CREATE AGGREGATE dbo.ag9(@p dbo.Ponto) RETURNS int EXTERNAL NAME Exemplo.[Funcoes]", 6255),
        ("CREATE FUNCTION dbo.f9(@p dbo.Ponto) RETURNS int AS EXTERNAL NAME Exemplo.[NaoHa].EcoPonto", 6505),
        ("CREATE FUNCTION dbo.f9(@p dbo.Ponto) RETURNS dbo.Ponto AS EXTERNAL NAME Exemplo.[Funcoes].NaoHa", 6506),
        ("CREATE PROCEDURE dbo.p9 AS EXTERNAL NAME Exemplo.[NaoHa].EcoPonto", 6505),
        ("CREATE PROCEDURE dbo.p9 AS EXTERNAL NAME Exemplo.[Procedimentos].NaoHa", 6506),
    ] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
    }
    for sql in ["CREATE AGGREGATE dbo.ag9(@p dbo.Ponto) RETURNS int EXTERNAL NAME Exemplo.[NaoHa]",
        "CREATE TYPE dbo.NaoHa9 EXTERNAL NAME Exemplo.[NaoHa]"] {
        let error = b.engine.execute_in_session(&mut b.sessao, sql).unwrap_err();
        let result = finalize_error(&mut b.sessao, &error);
        assert!(matches!(result.events.as_slice(), [ExecEvent::Error(first), ExecEvent::Error(second)]
            if first.number == 6556 && second.number == 6597), "{sql}: {:?}", result.events);
    }
    assert_eq!(b.ver("SELECT CAST(p AS binary(9)), CAST(p AS varbinary(9)), CAST(p AS varbinary(12)) FROM dbo.pontos"),
        "008000000180000002,008000000180000002,008000000180000002");
    assert_eq!(b.ver("DECLARE @p dbo.Ponto = N'1,2'; DECLARE @b binary(9) = CAST(@p AS binary(9)), @v varbinary(9) = CONVERT(varbinary(9), @p); SELECT @b, @v"),
        "008000000180000002,008000000180000002");
    assert_eq!(b.ver("SELECT CAST(p AS char(5)), CAST(p AS nvarchar(max)) FROM dbo.pontos"), "1,2  ,1,2");
    b.ver("CREATE AGGREGATE dbo.UltimoPonto(@p dbo.Ponto) RETURNS dbo.Ponto EXTERNAL NAME Exemplo.[UltimoPonto]");
    assert_eq!(b.ver("SELECT dbo.UltimoPonto(p).X, CAST(dbo.UltimoPonto(p) AS nvarchar(20)) FROM dbo.pontos"), "1,1,2");
    b.ver("INSERT dbo.pontos VALUES (NULL)");
    assert_eq!(b.ver("SELECT CAST(p AS binary(9)), CAST(p AS varbinary(9)) FROM dbo.pontos WHERE p IS NULL"), "NULL,NULL");
    assert_eq!(b.ver("SELECT dbo.UltimoPonto(p).X, CAST(dbo.UltimoPonto(p) AS nvarchar(20)) FROM dbo.pontos WHERE p IS NULL"), "NULL,NULL");
    assert_eq!(b.ver("SELECT TRY_CAST(0x00 AS dbo.Ponto), TRY_CAST(0x0080000001800000020000 AS dbo.Ponto)"), "NULL,NULL");
}

#[test]
#[ignore = "exige o .NET 10"]
fn conversao_implicita_de_udt_recusa_variaveis_colunas_e_parametros() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]; \
        CREATE TABLE dbo.origem (id int, p dbo.Ponto); INSERT dbo.origem VALUES (1, N'1,2'), (2, NULL); \
        CREATE TABLE dbo.destino (id int, i int, n nvarchar(20), v varbinary(9), x xml); INSERT dbo.destino(id) VALUES (1)");
    b.ver("CREATE PROCEDURE dbo.p6i @x int AS SELECT @x");
    b.ver("CREATE PROCEDURE dbo.p6n @x nvarchar(20) AS SELECT @x");
    for value in ["N'1,2'", "NULL"] {
        for (cmd, expected) in [
            ("DECLARE @x int; SET @x = @p", 206), ("DECLARE @x nvarchar(20); SET @x = @p", 257),
            ("DECLARE @x sql_variant; SET @x = @p", 206), ("DECLARE @x binary(9); SET @x = @p", 257),
            ("DECLARE @x int; SELECT @x = @p", 206), ("DECLARE @x nvarchar(20); SELECT @x = p FROM dbo.origem WHERE id = 2", 257),
            ("INSERT dbo.destino(i) VALUES(@p)", 206), ("INSERT dbo.destino(n) VALUES(@p)", 257),
            ("INSERT dbo.destino(v) VALUES(@p)", 257), ("INSERT dbo.destino(x) VALUES(@p)", 40517),
            ("INSERT dbo.destino(i) SELECT @p", 206), ("INSERT dbo.destino(n) SELECT p FROM dbo.origem WHERE id = 2", 257),
            ("INSERT dbo.destino(n) SELECT p FROM (VALUES (@p)) s(p)", 257),
            ("DECLARE @x nvarchar(20); SET @x = (SELECT CAST(NULL AS dbo.Ponto))", 257),
            ("INSERT dbo.destino(v) SELECT p FROM dbo.origem WHERE id = -1", 257),
            ("UPDATE dbo.destino SET i = @p", 206), ("UPDATE dbo.destino SET n = @p WHERE id = -1", 257),
            ("UPDATE d SET n = o.p FROM dbo.destino d JOIN dbo.origem o ON d.id = o.id", 257),
            ("MERGE dbo.destino d USING dbo.origem o ON d.id = o.id WHEN MATCHED THEN UPDATE SET n = o.p;", 257),
            ("MERGE dbo.destino d USING dbo.origem o ON d.id = o.id WHEN NOT MATCHED THEN INSERT(n) VALUES(o.p);", 257),
            ("EXEC dbo.p6i @p", 206), ("EXEC dbo.p6n @x = @p", 257),
        ] {
            let sql = format!("DECLARE @p dbo.Ponto = {value}; {cmd}");
            let result = b.engine.execute_in_session_strict(&mut b.sessao, &sql);
            assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
        }
    }
    assert_eq!(b.ver("SELECT COUNT(i), COUNT(n), COUNT(v), COUNT(x), COUNT(*) FROM dbo.destino"), "0,0,0,0,1");
    b.ver("INSERT dbo.destino(n, v) SELECT CAST(p AS nvarchar(20)), CONVERT(varbinary(9), p) FROM dbo.origem WHERE id = 1");
    assert_eq!(b.ver("SELECT n, v FROM dbo.destino WHERE n IS NOT NULL"), "1,2,008000000180000002");
}

#[test]
#[ignore = "exige o .NET 10"]
fn conversoes_clr_em_output_default_funcoes_e_cursor_rejeitam_destino_incompativel() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.origem (id int, p dbo.Ponto); CREATE TABLE dbo.destino (i int, n nvarchar(20), v varbinary(9)); \
        CREATE TABLE #origem(p dbo.Ponto); CREATE TABLE #destino(n nvarchar(20)); DECLARE @destino TABLE(n nvarchar(20)); \
        DECLARE @origem TABLE(p dbo.Ponto)");
    b.ver("CREATE FUNCTION dbo.fn_retorno() RETURNS int AS BEGIN DECLARE @p dbo.Ponto; RETURN ISNULL(@p, @p); END");
    b.ver("CREATE FUNCTION dbo.fn_retorno_texto() RETURNS nvarchar(20) AS BEGIN DECLARE @p dbo.Ponto = N'1,2'; RETURN ISNULL(@p, @p); END");
    b.ver("CREATE FUNCTION dbo.fn_ponto() RETURNS dbo.Ponto AS BEGIN RETURN CAST(N'1,2' AS dbo.Ponto); END");
    for (sql, expected) in [
        ("CREATE FUNCTION dbo.fn_nao() RETURNS int AS BEGIN DECLARE @p dbo.Ponto; RETURN @p; END", 206),
        ("CREATE FUNCTION dbo.fn_nao(@p dbo.Ponto) RETURNS nvarchar(20) AS BEGIN IF 1 = 0 BEGIN RETURN @p; END RETURN N''; END", 257),
        ("CREATE FUNCTION dbo.fn_nao() RETURNS varbinary(9) AS BEGIN WHILE 1 = 0 RETURN CONVERT(dbo.Ponto, N'1,2'); RETURN 0x; END", 257),
        ("CREATE FUNCTION dbo.fn_nao() RETURNS int AS BEGIN IF 1 = 0 RETURN 1; ELSE RETURN dbo.fn_ponto(); RETURN 1; END", 206),
        ("ALTER FUNCTION dbo.fn_retorno() RETURNS int AS BEGIN DECLARE @p dbo.Ponto; RETURN @p; END", 206),
    ] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
    }
    assert_eq!(b.ver("SELECT OBJECT_ID('dbo.fn_nao')"), "NULL");
    b.ver("CREATE FUNCTION dbo.fn_texto(@n nvarchar(20)) RETURNS nvarchar(20) AS BEGIN RETURN @n; END");
    b.ver("CREATE FUNCTION dbo.fn_tabela(@n int) RETURNS TABLE AS RETURN (SELECT @n AS n)");
    b.ver("CREATE PROCEDURE dbo.p_saida @p dbo.Ponto OUTPUT AS SET @p = N'1,2'");
    for (sql, expected) in [
        ("INSERT dbo.origem OUTPUT inserted.p INTO dbo.destino(i) VALUES (1,N'1,2')", 206),
        ("INSERT dbo.origem OUTPUT inserted.p INTO dbo.destino(n) VALUES (1,NULL)", 257),
        ("INSERT dbo.origem OUTPUT inserted.p INTO dbo.destino(v) VALUES (1,N'1,2')", 257),
        ("INSERT dbo.origem OUTPUT inserted.p INTO dbo.destino(n) SELECT id, p FROM dbo.origem WHERE id = -1", 257),
        ("INSERT dbo.origem OUTPUT inserted.p INTO #destino VALUES (1,N'1,2')", 257),
        ("INSERT dbo.origem OUTPUT inserted.p INTO @destino VALUES (1,N'1,2')", 257),
        ("INSERT #origem OUTPUT inserted.p INTO #destino VALUES (N'1,2')", 257),
        ("INSERT @origem OUTPUT inserted.p INTO @destino VALUES (N'1,2')", 257),
        ("CREATE TABLE dbo.nao_criada(n nvarchar(20) DEFAULT CONVERT(dbo.Ponto,N'1,2'))", 257),
        ("CREATE TABLE dbo.nao_criada(i int DEFAULT CONVERT(dbo.Ponto,NULL))", 206),
        ("ALTER TABLE dbo.destino ADD novo nvarchar(20) NULL DEFAULT CONVERT(dbo.Ponto,N'1,2')", 257),
        ("ALTER TABLE dbo.destino ADD CONSTRAINT df_n DEFAULT CONVERT(dbo.Ponto,NULL) FOR n", 257),
        ("ALTER TABLE #destino ADD novo int NULL DEFAULT CONVERT(dbo.Ponto,NULL)", 206),
        ("SELECT dbo.fn_retorno()", 206), ("SELECT dbo.fn_retorno_texto()", 257),
        ("DECLARE @p dbo.Ponto; SELECT dbo.fn_texto(@p)", 257),
        ("DECLARE @p dbo.Ponto = N'1,2'; SELECT n FROM dbo.fn_tabela(@p)", 206),
        ("DECLARE @n nvarchar(20) = N'2,3'; EXEC dbo.p_saida @n OUTPUT", 257),
        ("DECLARE @i int; EXEC dbo.p_saida @i OUTPUT", 206),
    ] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
    }
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.origem"), "0");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.destino"), "0");
    assert_eq!(b.ver("SELECT COUNT(*) FROM #origem"), "0");
    assert_eq!(b.ver("SELECT COUNT(*) FROM #destino"), "0");
    assert_eq!(b.ver("SELECT COUNT(*) FROM @destino"), "0");
    assert_eq!(b.ver("SELECT COUNT(*) FROM @origem"), "0");
    assert_eq!(b.ver("SELECT @n, @i"), "NULL,NULL");
    assert_eq!(b.ver("SELECT OBJECT_ID('dbo.nao_criada'), COL_LENGTH('dbo.destino','novo')"), "NULL,NULL");
    b.ver("SET @n = N'antes'; INSERT dbo.origem VALUES (9,N'1,2'); DECLARE c CURSOR LOCAL FOR SELECT p FROM dbo.origem; OPEN c");
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "FETCH c INTO @n");
    assert!(matches!(&result, Err(CasError::Sql { number: 16922, message }) if message ==
        "Cursor Fetch: Implicit conversion from data type Ponto to nvarchar is not allowed."), "{result:?}");
    assert_eq!(b.ver("SELECT @n"), "NULL");
    assert_eq!(b.ver("DECLARE @p dbo.Ponto; FETCH FIRST FROM c INTO @p; SELECT @p.ToString()"), "1,2");
    b.ver("CLOSE c; DEALLOCATE c");
    b.ver("INSERT dbo.origem OUTPUT CONVERT(nvarchar(20), inserted.p) INTO dbo.destino(n) VALUES (10,N'1,2')");
    assert_eq!(b.ver("SELECT n FROM dbo.destino"), "1,2");
}

#[test]
#[ignore = "exige o .NET 10"]
fn return_clr_incompativel_em_try_catch_e_recusado_na_criacao() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    for body in ["BEGIN TRY RETURN @p; END TRY BEGIN CATCH RETURN 0; END CATCH",
        "BEGIN TRY RETURN 0; END TRY BEGIN CATCH RETURN @p; END CATCH"] {
        let sql = format!("CREATE FUNCTION dbo.fn_try() RETURNS int AS BEGIN DECLARE @p dbo.Ponto; {body}; RETURN 0; END");
        let result = b.engine.execute_in_session_strict(&mut b.sessao, &sql);
        assert!(matches!(result, Err(CasError::Sql { number: 206, .. })), "{sql}: {result:?}");
    }
    assert_eq!(b.ver("SELECT OBJECT_ID('dbo.fn_try')"), "NULL");
}

#[test]
#[ignore = "exige o .NET 10"]
fn banco_com_funcao_clr_defeituosa_ja_gravada_abre_e_faz_backup_e_restore() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE FUNCTION dbo.fn_antiga() RETURNS int AS BEGIN DECLARE @p dbo.Ponto; RETURN ISNULL(@p, @p); END");
    // Fecha o motor (e a sessão dele) antes de trocar o texto gravado.
    let vazia = b.dir.with_extension("vazia");
    b.engine = Engine::open_with_buffer_pool(vazia.clone(), 16).unwrap();
    let meta = b.dir.join("catalog_meta.json");
    let texto = std::fs::read_to_string(&meta).unwrap();
    assert!(texto.contains("RETURN ISNULL(@p, @p)"));
    std::fs::write(&meta, texto.replace("RETURN ISNULL(@p, @p)", "RETURN @p")).unwrap();
    b.engine = Engine::open_with_buffer_pool(b.dir.clone(), 256).unwrap_or_else(|e| panic!("reabrir: {e}"));
    let _ = std::fs::remove_dir_all(vazia);
    b.engine.configure_clr(None, b.logs.clone());
    b.sessao = b.engine.new_session();
    let copia = b.logs.join("clr.bak");
    let confere = |b: &mut Banco| {
        b.ver("USE ClrDemo");
        let result = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT dbo.fn_antiga()");
        assert!(matches!(result, Err(CasError::Sql { number: 206, .. })), "{result:?}");
    };
    confere(&mut b);
    b.ver(&format!("BACKUP DATABASE ClrDemo TO DISK = '{}'", copia.display()));
    b.ver("DROP FUNCTION dbo.fn_antiga");
    b.ver("USE master");
    b.ver(&format!("RESTORE DATABASE ClrDemo FROM DISK = '{}' WITH REPLACE", copia.display()));
    confere(&mut b);
}

#[test]
#[ignore = "exige o .NET 10"]
fn banco_clr_restaurado_com_outro_nome_cria_objetos_sem_repetir_object_id() {
    let mut b = Banco::novo();
    b.ver("CREATE AGGREGATE dbo.Soma(@v int) RETURNS int EXTERNAL NAME Exemplo.[Soma]");
    let copia = b.logs.join("clr.bak");
    b.ver(&format!("BACKUP DATABASE ClrDemo TO DISK = '{}'", copia.display()));
    b.ver("USE master");
    b.ver(&format!("RESTORE DATABASE ClrCopia FROM DISK = '{}'", copia.display()));
    b.ver("USE ClrCopia");
    b.ver("CREATE TABLE dbo.nova (v int)");
    b.ver("CREATE FUNCTION dbo.Dobro2(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Funcoes].Dobro");
    b.ver("CREATE AGGREGATE dbo.Soma2(@v int) RETURNS int EXTERNAL NAME Exemplo.[Soma]");
    b.ver("INSERT dbo.nova VALUES (1), (2)");
    assert_eq!(b.ver("SELECT dbo.Soma2(dbo.Dobro2(v)), dbo.Soma(dbo.Dobro(v)) FROM dbo.nova"), "6,6");
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.objects WHERE name IN ('nova', 'Dobro', 'Dobro2', 'Soma', 'Soma2')"), "5");
    assert_eq!(b.ver("SELECT object_id FROM sys.objects GROUP BY object_id HAVING COUNT(*) > 1"), "");
}

#[test]
#[ignore = "exige o .NET 10"]
fn nome_qualificado_tem_precedencia_sobre_membro_clr() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.origem (p dbo.Ponto, X int)");
    b.ver("INSERT dbo.origem VALUES (N'1,2', 9), (NULL, NULL)");
    assert_eq!(b.ver("SELECT p.X FROM dbo.origem AS p WHERE p.X = 9"), "9");
    assert_eq!(b.ver("SELECT dbo.origem.X, origem.p.X FROM dbo.origem WHERE X = 9"), "9,1");
    assert_eq!(b.ver("SELECT p.X FROM dbo.origem AS p WHERE p.X IS NULL"), "NULL");
}

#[test]
#[ignore = "exige o .NET 10"]
fn inferencia_de_membro_propaga_falha_do_clr() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.pontos (p dbo.Ponto)");
    b.ver("EXEC sp_configure 'clr enabled', 0; RECONFIGURE;");
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT p FROM dbo.pontos ORDER BY p.Deslocado(1)");
    assert!(matches!(result, Err(CasError::Sql { number: 6263, .. })), "{result:?}");
}

#[test]
#[ignore = "exige o .NET 10"]
fn membros_e_conversoes_clr_em_varias_linhas() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.textos (id int PRIMARY KEY, valor nvarchar(30))");
    b.ver("INSERT dbo.textos VALUES (1, N'1,2'), (2, N'6,8'), (3, N'9,3')");
    b.ver("CREATE TABLE dbo.pontos (id int PRIMARY KEY, p dbo.Ponto)");
    b.ver("INSERT dbo.pontos SELECT id, valor FROM dbo.textos");
    assert_eq!(b.ver("SELECT id FROM dbo.pontos WHERE p.X > 5 ORDER BY id"), "2;3");
    b.ver("UPDATE dbo.pontos SET p = N'3,4'");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.pontos WHERE p.X = 3"), "3");
}

#[test]
#[ignore = "exige o .NET 10"]
fn alter_table_acrescenta_udt_com_default_e_muda_nulidade() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.t (id int PRIMARY KEY)");
    b.ver("INSERT dbo.t VALUES (1)");
    b.ver("ALTER TABLE dbo.t ADD p dbo.Ponto NOT NULL DEFAULT N'1,2'");
    b.ver("ALTER TABLE dbo.t ALTER COLUMN p dbo.Ponto NULL");
    b.ver("INSERT dbo.t (id) VALUES (2)");
    assert_eq!(b.ver("SELECT p.X FROM dbo.t ORDER BY id"), "1;1");
    b.ver("UPDATE dbo.t SET p = NULL WHERE id = 2");
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "ALTER TABLE dbo.t ALTER COLUMN p dbo.Ponto NOT NULL");
    assert!(matches!(result, Err(CasError::Sql { number: 515, .. })), "{result:?}");
    assert_eq!(b.ver("SELECT p.X FROM dbo.t ORDER BY id"), "1;NULL");
    b.ver("CREATE TABLE #t (id int); INSERT #t VALUES (1); ALTER TABLE #t ADD p dbo.Ponto NOT NULL DEFAULT N'7,8'; ALTER TABLE #t ALTER COLUMN p dbo.Ponto NULL");
    assert_eq!(b.ver("SELECT p.X FROM #t"), "7");
}

#[test]
#[ignore = "exige o .NET 10"]
fn with_values_preenche_colunas_anulaveis_existentes() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.t (id int); INSERT dbo.t VALUES (1),(2),(3)");
    b.ver("ALTER TABLE dbo.t ADD q dbo.Ponto NULL CONSTRAINT dq DEFAULT N'5,6' WITH VALUES, n int NULL DEFAULT 7 WITH VALUES");
    assert_eq!(b.ver("SELECT q.ToString(), n FROM dbo.t ORDER BY id"), "5,6,7;5,6,7;5,6,7");
}

#[test]
#[ignore = "exige o .NET 10"]
fn comparacao_e_union_validam_varbinary_como_udt() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.t (p dbo.Ponto PRIMARY KEY)");
    b.ver("INSERT dbo.t VALUES (N'1,2')");
    assert_eq!(b.ver("DECLARE @b varbinary(100)=CONVERT(varbinary(100),CAST(N'1,2' AS dbo.Ponto)); SELECT COUNT(*) FROM dbo.t WHERE p=@b"), "1");
    assert_eq!(b.ver("SELECT v.p.ToString() FROM (SELECT p FROM dbo.t UNION ALL SELECT CONVERT(varbinary(100),CAST(N'0,9' AS dbo.Ponto))) v"), "1,2;0,9");
    assert!(b.engine.execute_in_session_strict(&mut b.sessao, "SELECT p FROM dbo.t UNION ALL SELECT 0x00").is_err());
}

#[test]
#[ignore = "exige o .NET 10"]
fn expressoes_condicionais_e_subconsultas_preservam_udt() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.t (id int, p dbo.Ponto)");
    b.ver("INSERT dbo.t VALUES (1,N'1,2'),(2,N'0,9'),(3,NULL)");
    assert_eq!(b.ver("SELECT (CASE WHEN id=1 THEN p END).ToString(), ISNULL(p,N'7,7').ToString(), COALESCE(p,N'8,8').ToString(), IIF(id=2,p,NULL).ToString() FROM dbo.t ORDER BY id"),
        "1,2,1,2,1,2,NULL;NULL,0,9,0,9,0,9;NULL,7,7,8,8,NULL");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.t WHERE p=(SELECT p FROM dbo.t WHERE id=1)"), "1");
    assert_eq!(b.ver("SELECT NULLIF(p,N'1,2').ToString(), CHOOSE(2,p,N'5,6').ToString() FROM dbo.t WHERE id=1"), "NULL,5,6");
    assert_eq!(b.ver("SELECT CASE p WHEN N'1,2' THEN 'a' ELSE 'b' END FROM dbo.t ORDER BY id"), "a;b;b");
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT COALESCE(p,N'8,8') FROM dbo.t").unwrap();
    assert!(matches!(result.typed_columns[0].sql_type, cassql_types::SqlType::ClrUdt(_)));
}

#[test]
#[ignore = "exige o .NET 10"]
fn extremos_de_udt_ordenado_preservam_o_tipo() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.t (id int, p dbo.Ponto)");
    b.ver("INSERT dbo.t VALUES (1,N'1,2'),(2,N'0,9'),(3,NULL)");
    // O exemplo compilado com .NET 10 ordena X antes de Y; o exemplo medido em .NET 4.8 faz o inverso.
    assert_eq!(b.ver("SELECT MIN(p).ToString(), MAX(p).ToString() FROM dbo.t"), "0,9,1,2");
    assert_eq!(b.ver("SELECT (MAX(p) OVER ()).ToString() FROM dbo.t ORDER BY id"), "1,2;1,2;1,2");
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT MIN(p) FROM dbo.t").unwrap();
    assert!(matches!(result.typed_columns[0].sql_type, cassql_types::SqlType::ClrUdt(_)));
}

#[test]
#[ignore = "exige o .NET 10"]
fn funcao_escalar_recebe_e_devolve_udt() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TYPE dbo.Contador EXTERNAL NAME Exemplo.[Contador]");
    b.ver("CREATE FUNCTION dbo.EcoPonto(@p dbo.Ponto) RETURNS dbo.Ponto AS EXTERNAL NAME Exemplo.[Funcoes].EcoPonto");
    b.ver("CREATE FUNCTION dbo.EcoContador(@c dbo.Contador) RETURNS dbo.Contador AS EXTERNAL NAME Exemplo.[Funcoes].EcoContador");
    assert_eq!(b.ver("DECLARE @p dbo.Ponto = N'1,2'; SELECT dbo.EcoPonto(@p).ToString()"), "1,2");
    assert_eq!(b.ver("SELECT CONVERT(varbinary(max), dbo.EcoContador(CAST(N'12' AS dbo.Contador)))"), "0c000000");
    b.ver("CREATE TABLE dbo.t (id int, p dbo.Ponto, c dbo.Contador)");
    b.ver("INSERT dbo.t VALUES (1, N'1,2', N'1'), (2, NULL, NULL), (3, N'3,4', N'3')");
    assert_eq!(b.ver("SELECT dbo.EcoPonto(p).ToString() FROM dbo.t ORDER BY id"), "1,2;NULL;3,4");
    assert_eq!(b.ver("SELECT dbo.EcoPonto(p).X FROM dbo.t ORDER BY id"), "1;NULL;3");
    assert_eq!(b.ver("SELECT dbo.EcoPonto(N'5,6').X"), "5");
    let invalido = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT dbo.EcoPonto(N'invalido')");
    assert!(matches!(invalido, Err(CasError::Sql { number: 6522, .. })), "{invalido:?}");
    for sql in ["SELECT dbo.EcoPonto(CAST(N'1' AS dbo.Contador))", "SELECT dbo.EcoPonto(c) FROM dbo.t"] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number: 206, .. })), "{sql}: {result:?}");
    }
}

#[test]
#[ignore = "exige o .NET 10"]
fn procedure_devolve_udt_em_output() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE PROCEDURE dbo.MoverPonto @p dbo.Ponto, @dx int, @saida dbo.Ponto OUTPUT AS EXTERNAL NAME Exemplo.[Procedimentos].MoverPonto");
    assert_eq!(b.ver("DECLARE @s dbo.Ponto; EXEC dbo.MoverPonto N'1,2', 3, @s OUTPUT; SELECT @s.ToString();"), "4,2");
}

#[test]
#[ignore = "exige o .NET 10"]
fn funcao_de_tabela_com_coluna_udt() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE FUNCTION dbo.Pontos(@n int) RETURNS TABLE (id int, p dbo.Ponto) AS EXTERNAL NAME Exemplo.[Funcoes].Pontos");
    assert_eq!(b.ver("SELECT id, p.ToString() FROM dbo.Pontos(2) ORDER BY id"), "1,1,2;2,2,4");
}

#[test]
#[ignore = "exige o .NET 10"]
fn agregado_devolve_udt_por_grupo() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE AGGREGATE dbo.UltimoPonto(@p dbo.Ponto) RETURNS dbo.Ponto EXTERNAL NAME Exemplo.[UltimoPonto]");
    b.ver("CREATE TABLE dbo.t (grupo int, p dbo.Ponto)");
    b.ver("INSERT dbo.t VALUES (1, N'1,2'), (1, NULL), (2, N'3,4'), (3, NULL)");
    assert_eq!(b.ver("SELECT grupo, dbo.UltimoPonto(p).ToString() FROM dbo.t GROUP BY grupo ORDER BY grupo"), "1,1,2;2,3,4;3,NULL");
}

#[test]
#[ignore = "exige o .NET 10"]
fn drop_type_so_depois_da_funcao_clr() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE FUNCTION dbo.EcoPonto(@p dbo.Ponto) RETURNS dbo.Ponto AS EXTERNAL NAME Exemplo.[Funcoes].EcoPonto");
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "DROP TYPE dbo.Ponto");
    assert!(matches!(result, Err(CasError::Sql { number: 3732, .. })), "{result:?}");
    b.ver("DROP FUNCTION dbo.EcoPonto");
    b.ver("DROP TYPE dbo.Ponto");
}

#[test]
#[ignore = "exige o .NET 10"]
fn drop_e_transfer_de_tipo_clr_usado_por_coluna_dao_3732() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.pontos (p dbo.Ponto)");
    b.ver("CREATE SCHEMA outro");
    for sql in ["DROP TYPE dbo.Ponto", "ALTER SCHEMA outro TRANSFER TYPE::dbo.Ponto"] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number: 3732, .. })), "{sql}: {result:?}");
    }
}

#[test]
#[ignore = "exige o .NET 10"]
fn parametro_de_outro_udt_nao_casa_com_o_metodo() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TYPE dbo.Contador EXTERNAL NAME Exemplo.[Contador]");
    let result = b.engine.execute_in_session_strict(&mut b.sessao,
        "CREATE FUNCTION dbo.EcoPonto(@p dbo.Contador) RETURNS dbo.Ponto AS EXTERNAL NAME Exemplo.[Funcoes].EcoPonto");
    assert!(matches!(result, Err(CasError::Sql { number: 6551, .. })), "{result:?}");
}

#[test]
#[ignore = "exige o .NET 10"]
fn output_into_conserva_valores_clr() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TABLE dbo.t (id int PRIMARY KEY, p dbo.Ponto)");
    b.ver("CREATE TABLE dbo.log (id int, antigo dbo.Ponto, novo dbo.Ponto DEFAULT N'8,9')");
    b.ver("INSERT dbo.t OUTPUT inserted.id, inserted.p INTO dbo.log (id, antigo) VALUES (1, N'1,2')");
    b.ver("UPDATE dbo.t SET p = N'4,5' OUTPUT inserted.id, deleted.p, inserted.p INTO dbo.log");
    assert_eq!(b.ver("SELECT antigo.X, novo.X FROM dbo.log ORDER BY novo.X"), "1,4;1,8");
}

#[test]
#[ignore = "exige o .NET 10"]
fn rpc_dinamico_e_preparado_confere_tipo_clr_declarado() {
    use cassql_types::{ClrUdtType, SqlType, SqlValue};
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    let udt = |name: &str| SqlType::ClrUdt(Box::new(ClrUdtType { database: "ClrDemo".into(), schema: "dbo".into(), name: name.into(),
        assembly_qualified_name: String::new(), maximum: -1, byte_ordered: false }));
    let sql = (None, SqlValue::String("SELECT @p.X".into()), false);
    let decl = (None, SqlValue::String("@p dbo.Ponto".into()), false);
    let value = (None, SqlValue::Bytes(vec![0, 128, 0, 0, 1, 128, 0, 0, 2]), false);
    let args = [sql.clone(), decl.clone(), value.clone()];
    let result = b.engine.execute_typed_rpc(&mut b.sessao, "sp_executesql", &args, &[SqlType::SqlVariant, SqlType::SqlVariant, udt("Ponto")]).unwrap();
    assert_eq!(result.rows, [["1"]]);
    let wrong = b.engine.execute_typed_rpc(&mut b.sessao, "sp_executesql", &args, &[SqlType::SqlVariant, SqlType::SqlVariant, udt("Outro")]);
    assert!(matches!(wrong, Err(CasError::Sql { number: 206, .. })), "{wrong:?}");
    let handle = (None, SqlValue::Null, true);
    let prep = b.engine.execute_rpc(&mut b.sessao, "sp_prepare", &[handle.clone(), decl.clone(), sql.clone()]).unwrap();
    let exec = b.engine.execute_typed_rpc(&mut b.sessao, "sp_execute", &[(None, prep.output_params[0].1.clone(), false), value.clone()],
        &[SqlType::Int, udt("Ponto")]).unwrap();
    assert_eq!(exec.rows, [["1"]]);
    let merged = b.engine.execute_typed_rpc(&mut b.sessao, "sp_prepexec", &[handle, decl, sql, value],
        &[SqlType::Int, SqlType::SqlVariant, SqlType::SqlVariant, udt("Ponto")]).unwrap();
    assert_eq!(merged.rows, [["1"]]);
}

#[test]
#[ignore = "exige o .NET 10"]
fn tipo_de_tabela_com_udt_em_variavel_e_procedure() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TYPE dbo.Lista AS TABLE (id int PRIMARY KEY, p dbo.Ponto)");
    b.ver("CREATE PROCEDURE dbo.ler @lista dbo.Lista READONLY AS SELECT p.X FROM @lista ORDER BY id");
    assert_eq!(b.ver("DECLARE @itens dbo.Lista; INSERT @itens VALUES (1,N'3,4'),(2,NULL); EXEC dbo.ler @itens"), "3;NULL");
    // TVP pela rede, no formato que o cassql-tds entrega.
    for (tipo, aceito) in [("Ponto", true), ("Outro", false)] {
        let mut tvp = b"\x01CASTVP\x01\x02\x00\x02\x01\x00".to_vec();
        for part in ["", "dbo", tipo] {
            tvp.extend_from_slice(&(part.len() as u16).to_le_bytes());
            tvp.extend_from_slice(part.as_bytes());
        }
        tvp.extend_from_slice(b"\x01\x01\x01\x00\x00\x001\x01\x09\x00\x00\x00\x00\x80\x00\x00\x01\x80\x00\x00\x02\x00");
        let result = b.engine.execute_typed_rpc(&mut b.sessao, "dbo.ler", &[(None, cassql_types::SqlValue::Bytes(tvp), false)],
            &[cassql_types::SqlType::VarBinary { max: None }]);
        if aceito {
            assert_eq!(result.unwrap().rows, [["1"]]);
        } else {
            assert!(matches!(result, Err(CasError::Sql { number: 206, .. })), "{result:?}");
        }
    }
    let result = b.engine.execute_in_session_strict(&mut b.sessao, "DROP TYPE dbo.Ponto");
    assert!(matches!(result, Err(CasError::Sql { number: 3732, .. })), "{result:?}");
}

#[test]
#[ignore = "exige o .NET 10"]
fn comparacoes_clr_coincidem_com_varredura_e_recusam_tipos_incompativeis() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TYPE dbo.Outro EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TYPE dbo.Contador EXTERNAL NAME Exemplo.[Contador]");
    b.ver("CREATE TABLE dbo.t (p dbo.Ponto PRIMARY KEY, n int)");
    b.ver("CREATE TABLE dbo.s (p dbo.Ponto, n int)");
    b.ver("INSERT dbo.t VALUES (N'1,2',1),(N'2,3',2); INSERT dbo.s SELECT p,n FROM dbo.t");
    for table in ["dbo.t", "dbo.s"] {
        assert_eq!(b.ver(&format!("SELECT n FROM {table} WHERE p = N'1,2'")), "1");
        assert_eq!(b.ver(&format!("SELECT n FROM {table} WHERE p IN (N'1,2') AND p BETWEEN N'0,0' AND N'2,3'")), "1");
    }
    assert_eq!(b.ver("SELECT t.n FROM dbo.t t JOIN (SELECT N'1,2' AS p) s ON t.p=s.p"), "1");
    assert_eq!(b.ver("SELECT COUNT(DISTINCT p), MIN(p.X), MAX(p.X) FROM dbo.t"), "2,1,2");
    assert_eq!(b.ver("SELECT ROW_NUMBER() OVER (PARTITION BY p ORDER BY p) FROM dbo.t"), "1;1");
    assert_eq!(b.ver("SELECT p FROM dbo.t EXCEPT SELECT p FROM dbo.s"), "");
    b.ver("CREATE TABLE dbo.filha(p dbo.Ponto, FOREIGN KEY(p) REFERENCES dbo.t(p)); INSERT dbo.filha VALUES (N'1,2')");
    b.ver("MERGE dbo.t AS t USING (SELECT N'1,2' AS p) AS s ON t.p=s.p WHEN MATCHED THEN UPDATE SET n=3;");
    assert_eq!(b.ver("SELECT n FROM dbo.t WHERE p = N'1,2'"), "3");
    for sql in ["SELECT p FROM dbo.t INTERSECT SELECT CAST(N'1,2' AS dbo.Outro)",
        "SELECT n FROM dbo.t WHERE p IN (N'1,2', CAST(N'1,2' AS dbo.Outro))",
        "SELECT t.n FROM dbo.t t JOIN (SELECT CAST(N'1,2' AS dbo.Outro) AS p) s ON t.p=s.p",
        "CREATE TABLE dbo.incompativel(p dbo.Outro, FOREIGN KEY(p) REFERENCES dbo.t(p))",
        "SELECT COUNT(DISTINCT CAST(N'1' AS dbo.Contador))",
        "SELECT MIN(CAST(N'1' AS dbo.Contador))",
        "SELECT ROW_NUMBER() OVER (PARTITION BY CAST(N'1' AS dbo.Contador) ORDER BY n) FROM dbo.t"] {
        assert!(b.engine.execute_in_session_strict(&mut b.sessao, sql).is_err(), "{sql}");
    }
}

#[test]
#[ignore = "exige o .NET 10"]
fn tipos_clr_serializam_e_modificam_colunas() {
    let mut b = Banco::novo();
    b.ver("CREATE TYPE dbo.Ponto EXTERNAL NAME Exemplo.[Ponto]");
    b.ver("CREATE TYPE dbo.Contador EXTERNAL NAME Exemplo.[Contador]");
    assert_eq!(b.ver("SELECT system_type_id, max_length, is_binary_ordered FROM sys.assembly_types WHERE name = N'Ponto'"), "240,9,1");
    b.ver("CREATE TABLE dbo.pontos (id int NOT NULL, p dbo.Ponto NOT NULL PRIMARY KEY)");
    b.ver("INSERT dbo.pontos VALUES (1, N'-1,3'), (2, N'2,4')");
    assert_eq!(b.ver("SELECT CONVERT(varbinary(max), p) FROM dbo.pontos WHERE id = 1"), "007fffffff80000003");
    assert_eq!(b.ver("SELECT CAST(p AS nvarchar(40)), p.Deslocado(2).X, p.Y FROM dbo.pontos ORDER BY p"), "-1,3,1,3;2,4,4,4");
    b.ver("UPDATE dbo.pontos SET p.X = 4 WHERE id = 1");
    b.ver("UPDATE dbo.pontos SET p.Mover(1) WHERE id = 1");
    assert_eq!(b.ver("SELECT p.X FROM dbo.pontos WHERE id = 1"), "5");
    assert_eq!(b.ver("DECLARE @p dbo.Ponto = N'1,2'; SET @p.Mover(3); SET @p.Y = 8; SELECT CONVERT(nvarchar(30), @p)"), "4,8");
    assert_eq!(b.ver("SELECT dbo.Ponto::De(7, 8).Y"), "8");
    b.ver("SELECT p INTO #copia FROM dbo.pontos");
    assert_eq!(b.ver("SELECT CAST(p AS nvarchar(40)) FROM #copia ORDER BY p"), "2,4;5,3");
    assert_eq!(b.ver("SELECT CONVERT(varbinary(max), CAST(N'12' AS dbo.Contador))"), "0c000000");

    for (sql, expected) in [
        ("INSERT dbo.pontos VALUES (3, 0x00)", 6235),
        ("INSERT dbo.pontos VALUES (3, 0x00800000007FFFFFFF)", 6522),
        ("DROP TYPE dbo.Ponto", 3732),
        ("DROP ASSEMBLY Exemplo", 6590),
        ("SELECT DISTINCT CAST(N'12' AS dbo.Contador)", 421),
        ("CREATE TABLE dbo.sem_indice (c dbo.Contador PRIMARY KEY)", 1919),
    ] {
        let result = b.engine.execute_in_session_strict(&mut b.sessao, sql);
        assert!(matches!(result, Err(CasError::Sql { number, .. }) if number == expected), "{sql}: {result:?}");
    }
    b.ver("BEGIN TRAN; CREATE TYPE dbo.Provisorio EXTERNAL NAME Exemplo.[Ponto]; ROLLBACK");
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.assembly_types WHERE name = N'Provisorio'"), "0");
}

#[test]
#[ignore = "exige o .NET 10"]
fn funcoes_escalares_devolvem_valor_e_null() {
    let mut b = Banco::novo();
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
    assert_eq!(b.ver("SELECT CASE WHEN dbo.Dobro(NULL) IS NULL THEN 1 ELSE 0 END"), "1");
    assert_eq!(b.ver("SELECT dbo.Saudacao(N'Ana')"), "Olá, Ana");
    assert_eq!(b.ver("SELECT CASE WHEN dbo.Saudacao(NULL) IS NULL THEN 1 ELSE 0 END"), "1");
    let esperado = "4f006c00e1002c00200041006e006100";
    for sql in [
        "SELECT CAST(dbo.Saudacao(N'Ana') AS varbinary(max))",
        "SELECT CAST((SELECT dbo.Saudacao(N'Ana')) AS varbinary(max))",
        "SELECT CONVERT(varbinary(max), dbo.Saudacao(N'Ana'), 0)",
    ] {
        assert_eq!(b.ver(sql).to_ascii_lowercase(), esperado, "{sql}");
    }
    assert_eq!(b.ver("SELECT CAST(dbo.Saudacao(N'Ana') AS varbinary(max)) FROM (VALUES (1), (2)) AS t(id)").to_ascii_lowercase(),
        format!("{esperado};{esperado}"));
}

#[test]
#[ignore = "exige o .NET 10"]
fn cem_mil_chamadas() {
    let mut b = Banco::novo();
    b.ver("CREATE TABLE dbo.numeros (n int NOT NULL)");
    b.ver("WITH d AS (SELECT x FROM (VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9)) v(x)) \
           INSERT INTO dbo.numeros (n) SELECT a.x + 10*b.x + 100*c.x + 1000*d1.x + 10000*e.x \
           FROM d a CROSS JOIN d b CROSS JOIN d c CROSS JOIN d d1 CROSS JOIN d e");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.numeros"), "100000");
    b.ver("SELECT dbo.Dobro(1)"); // aquecimento
    medir("em lotes, dentro de SUM", || {
        assert_eq!(b.ver("SELECT SUM(CAST(dbo.Dobro(n) AS bigint)) FROM dbo.numeros"), "9999900000");
    });
    for (nome, sql) in [("projeção com CLR", "SELECT dbo.Dobro(n) FROM dbo.numeros"), ("projeção sem CLR", "SELECT n + n FROM dbo.numeros")] {
        medir(nome, || {
            let r = b.ver(sql);
            let valores: Vec<i64> = r.split(';').map(|v| v.parse().unwrap()).collect();
            assert_eq!((valores.len(), valores.iter().sum::<i64>()), (100_000, 9_999_900_000));
        });
    }
    for (nome, sql) in [("WHERE com CLR", "SELECT COUNT(*) FROM dbo.numeros WHERE dbo.Dobro(n) >= 100000"), ("WHERE sem CLR", "SELECT COUNT(*) FROM dbo.numeros WHERE n + n >= 100000")] {
        medir(nome, || assert_eq!(b.ver(sql), "50000"));
    }
}

#[test]
#[ignore = "exige o .NET 10"]
fn funcao_de_tabela() {
    let mut b = Banco::novo();
    b.ver("CREATE FUNCTION dbo.Numeros(@n int) RETURNS TABLE (n int) AS EXTERNAL NAME Exemplo.[Funcoes].Numeros");
    assert_eq!(b.ver("SELECT n FROM dbo.Numeros(5) ORDER BY n"), "1;2;3;4;5");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.Numeros(0)"), "0");
    b.ver("CREATE TABLE dbo.nomes (id int NOT NULL, nome nvarchar(10) NOT NULL)");
    b.ver("INSERT INTO dbo.nomes (id, nome) VALUES (2, N'dois'), (4, N'quatro'), (9, N'nove')");
    assert_eq!(b.ver("SELECT t.n, x.nome FROM dbo.Numeros(5) t JOIN dbo.nomes x ON x.id = t.n ORDER BY t.n"), "2,dois;4,quatro");
}

#[test]
#[ignore = "exige o .NET 10"]
fn procedure_envia_mensagem_linhas_e_output() {
    let mut b = Banco::novo();
    b.ver("CREATE PROCEDURE dbo.Enviar @n int, @total int OUTPUT AS EXTERNAL NAME Exemplo.[Procedimentos].Enviar");
    let r = b
        .engine
        .execute_in_session_strict(&mut b.sessao, "DECLARE @t int; EXEC dbo.Enviar 2, @t OUTPUT; SELECT @t AS total;")
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(r.info_messages.iter().any(|m| m.contains("enviando 2")), "{:?}", r.info_messages);
    let conjuntos: Vec<_> = r.result_sets.iter().map(|c| c.rows.clone()).collect();
    assert_eq!(conjuntos.len(), 2, "{conjuntos:?}");
    assert_eq!(conjuntos[0].len(), 2, "{conjuntos:?}");
    assert_eq!(r.rows, vec![vec!["2".to_string()]]);
}

#[test]
#[ignore = "exige o .NET 10"]
fn saida_de_procedure_clr_que_falhou_em_try_nao_vai_ao_chamador() {
    use cassql_types::{SqlType, SqlValue};
    let mut b = Banco::novo();
    b.ver("CREATE PROCEDURE dbo.DeixarAberta @valor int OUTPUT AS EXTERNAL NAME Exemplo.[Procedimentos].DeixarAberta");
    // A procedure devolve 7 e deixa uma transação aberta: erro 266, tratado no próprio texto.
    let text = "BEGIN TRY EXEC dbo.DeixarAberta @valor = @x OUTPUT END TRY BEGIN CATCH SET @x = ERROR_NUMBER() END CATCH; IF @@TRANCOUNT > 0 ROLLBACK";
    let args = [(None, SqlValue::String(text.into()), false), (None, SqlValue::String("@x int OUTPUT".into()), false), (None, SqlValue::Null, true)];
    let result = b.engine.execute_typed_rpc(&mut b.sessao, "sp_executesql", &args, &[SqlType::SqlVariant, SqlType::SqlVariant, SqlType::Int]).unwrap();
    assert_eq!(result.output_params, [("@x".into(), SqlValue::I32(266))]);
    assert_eq!(result.output_positions, [Some(2)]);
}

#[test]
#[ignore = "exige o .NET 10"]
fn subconsulta_de_contexto_clr_usa_o_argumento_da_linha() {
    let mut b = Banco::novo();
    b.ver("CREATE TABLE dbo.vendas(valor int); INSERT dbo.vendas VALUES (1),(2),(3)");
    b.ver("CREATE FUNCTION dbo.ContarAte(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Funcoes].ContarAte");
    assert_eq!(b.ver("SELECT valor, dbo.ContarAte(valor) FROM dbo.vendas ORDER BY valor"), "1,1;2,2;3,3");
}

#[test]
#[ignore = "exige o .NET 10"]
fn procedure_consulta_pela_conexao_de_contexto() {
    let mut b = Banco::novo();
    b.ver("CREATE TABLE dbo.vendas (valor int NOT NULL)");
    b.ver("INSERT INTO dbo.vendas (valor) VALUES (10), (20), (12)");
    b.ver("CREATE PROCEDURE dbo.Somar @soma int OUTPUT AS EXTERNAL NAME Exemplo.[Procedimentos].Somar");
    assert_eq!(b.ver("DECLARE @s int; EXEC dbo.Somar @s OUTPUT; SELECT @s;"), "42");
}

#[test]
#[ignore = "exige o .NET 10"]
fn agregado_soma_por_grupo_e_ignora_null() {
    let mut b = Banco::novo();
    b.ver("CREATE AGGREGATE dbo.Soma(@v int) RETURNS int EXTERNAL NAME Exemplo.[Soma]");
    b.ver("CREATE TABLE dbo.itens (grupo nchar(1) NOT NULL, v int NULL)");
    b.ver("INSERT INTO dbo.itens (grupo, v) VALUES (N'a', 1), (N'a', NULL), (N'a', 2), (N'b', 40), (N'b', 2)");
    assert_eq!(b.ver("SELECT grupo, dbo.Soma(v) FROM dbo.itens GROUP BY grupo ORDER BY grupo"), "a,3;b,42");
}

#[test]
#[ignore = "exige o .NET 10"]
fn funcao_escalar_em_lotes_dentro_de_agregados() {
    let mut b = Banco::novo();
    b.ver("CREATE TABLE dbo.itens (grupo int NOT NULL, n int NULL)");
    b.ver("INSERT INTO dbo.itens (grupo, n) VALUES (1, 2), (2, 7), (1, NULL), (3, NULL), (1, 2), (1, 4)");
    b.ver("CREATE TABLE #valores (grupo int NOT NULL, v int NULL)");
    b.ver("INSERT INTO #valores (grupo, v) SELECT grupo, dbo.Dobro(n) FROM dbo.itens");
    assert_eq!(
        b.ver("SELECT SUM(CAST(dbo.Dobro(n) AS bigint)), COUNT(DISTINCT dbo.Dobro(n)), MIN(dbo.Dobro(n)), AVG(dbo.Dobro(n)) FROM dbo.itens"),
        b.ver("SELECT SUM(CAST(v AS bigint)), COUNT(DISTINCT v), MIN(v), AVG(v) FROM #valores"),
    );
    assert_eq!(
        b.ver("SELECT grupo, SUM(CAST(dbo.Dobro(n) AS bigint)), COUNT(DISTINCT dbo.Dobro(n)), MIN(dbo.Dobro(n)), AVG(dbo.Dobro(n)) \
               FROM dbo.itens GROUP BY grupo ORDER BY grupo"),
        b.ver("SELECT grupo, SUM(CAST(v AS bigint)), COUNT(DISTINCT v), MIN(v), AVG(v) FROM #valores GROUP BY grupo ORDER BY grupo"),
    );

    // Dobro(200) estoura no CAST; Dobro(1073741824) estoura dentro do CLR.
    let erro = b.engine.execute_in_session_strict(&mut b.sessao,
        "SELECT SUM(CAST(dbo.Dobro(n) AS tinyint)) FROM (VALUES (200), (1073741824)) v(n)").unwrap_err();
    assert!(matches!(&erro, CasError::Sql { number: 220, message } if message.contains("tinyint")), "{erro:?}");
}

#[test]
#[ignore = "exige o .NET 10"]
fn excecao_vira_6522_e_a_funcao_seguinte_funciona() {
    let mut b = Banco::novo();
    b.ver("CREATE FUNCTION dbo.Falhar(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Funcoes].Falhar");
    let erro = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT dbo.Falhar(7)").unwrap_err();
    assert!(matches!(&erro, CasError::Sql { number: 6522, message } if message.contains("falha proposital 7")), "{erro:?}");
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
}

#[test]
#[ignore = "exige o .NET 10"]
fn reabrir_a_pasta_mantem_a_funcao() {
    let mut b = Banco::novo();
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
    // O motor antigo precisa fechar antes de reabrir a mesma pasta.
    let outra = b.dir.with_extension("outra");
    drop(std::mem::replace(&mut b.engine, Engine::open_with_buffer_pool(outra.clone(), 256).unwrap()));
    let mut engine = Engine::open_with_buffer_pool(b.dir.clone(), 256).unwrap_or_else(|e| panic!("reabrir: {e}"));
    engine.configure_clr(None, b.logs.clone());
    b.sessao = engine.new_session();
    b.engine = engine;
    let _ = std::fs::remove_dir_all(outra);
    b.ver("USE ClrDemo");
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
    assert_eq!(b.ver("SELECT dbo.Saudacao(N'Ana')"), "Olá, Ana");
}

#[test]
#[ignore = "exige o .NET 10"]
fn drop_assembly_so_depois_dos_objetos() {
    let mut b = Banco::novo();
    let erro = b.engine.execute_in_session_strict(&mut b.sessao, "DROP ASSEMBLY Exemplo").unwrap_err();
    assert!(matches!(erro, CasError::Sql { number: 6590, .. }), "{erro:?}");
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
    b.ver("DROP FUNCTION dbo.Dobro");
    b.ver("DROP FUNCTION dbo.Saudacao");
    b.ver("DROP ASSEMBLY Exemplo");
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.assemblies WHERE name = 'Exemplo'"), "0");
}

#[test]
#[ignore = "exige o .NET 10"]
fn dll_net48_funciona() {
    exemplo(); // publica o auxiliar
    let dll = compilar("tools/cassql-clr/tests/net48/Exemplo.csproj");
    let mut b = Banco::com(&dll);
    assert_eq!(b.ver("SELECT dbo.Dobro(21), dbo.Saudacao(N'Ana')"), "42,Olá, Ana");
    b.ver("CREATE FUNCTION dbo.Numeros(@n int) RETURNS TABLE (n int) AS EXTERNAL NAME Exemplo.[Funcoes].Numeros");
    assert_eq!(b.ver("SELECT n FROM dbo.Numeros(3) ORDER BY n"), "1;2;3");
    b.ver("CREATE PROCEDURE dbo.Enviar @n int, @total int OUTPUT AS EXTERNAL NAME Exemplo.[Procedimentos].Enviar");
    let r = b
        .engine
        .execute_in_session_strict(&mut b.sessao, "DECLARE @t int; EXEC dbo.Enviar 2, @t OUTPUT; SELECT @t AS total;")
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(r.info_messages.iter().any(|m| m.contains("enviando 2")), "{:?}", r.info_messages);
    assert_eq!(r.result_sets[0].rows.len(), 2);
    assert_eq!(r.rows, vec![vec!["2".to_string()]]);
    b.ver("CREATE TABLE dbo.vendas (valor int NOT NULL)");
    b.ver("INSERT INTO dbo.vendas (valor) VALUES (10), (20), (12)");
    b.ver("CREATE PROCEDURE dbo.Somar @soma int OUTPUT AS EXTERNAL NAME Exemplo.[Procedimentos].Somar");
    assert_eq!(b.ver("DECLARE @s int; EXEC dbo.Somar @s OUTPUT; SELECT @s;"), "42");
    b.ver("CREATE AGGREGATE dbo.Soma(@v int) RETURNS int EXTERNAL NAME Exemplo.[Soma]");
    assert_eq!(b.ver("SELECT dbo.Soma(valor) FROM dbo.vendas"), "42");
}

#[test]
#[ignore = "exige o .NET 10"]
fn gatilho_le_inserted_e_excecao_desfaz_o_comando() {
    let mut b = Banco::novo();
    b.ver("CREATE TABLE dbo.t (id int NOT NULL, v int NOT NULL)");
    b.ver("CREATE TABLE dbo.registro (acao nvarchar(10) NOT NULL, id int NOT NULL, v int NOT NULL)");
    b.ver("CREATE TRIGGER dbo.registrar ON dbo.t AFTER INSERT, UPDATE AS EXTERNAL NAME Exemplo.[Gatilhos].Registrar");
    b.ver("INSERT INTO dbo.t (id, v) VALUES (1, 10), (2, 20)");
    b.ver("UPDATE dbo.t SET v = 11 WHERE id = 1");
    assert_eq!(b.ver("SELECT acao, id, v FROM dbo.registro ORDER BY acao, id"), "Insert,1,10;Insert,2,20;Update,1,11");
    b.ver("CREATE TRIGGER dbo.recusar ON dbo.t AFTER INSERT, UPDATE AS EXTERNAL NAME Exemplo.[Gatilhos].Recusar");
    for sql in ["INSERT INTO dbo.t (id, v) VALUES (3, 30)", "UPDATE dbo.t SET v = 99 WHERE id = 2"] {
        let erro = b.engine.execute_in_session_strict(&mut b.sessao, sql).unwrap_err();
        assert!(matches!(&erro, CasError::Sql { number: 6522, message } if message.contains("recusado pelo gatilho")), "{sql}: {erro:?}");
    }
    assert_eq!(b.ver("SELECT id, v FROM dbo.t ORDER BY id"), "1,11;2,20");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.registro"), "3");
}

/// Auxiliares vivos do banco `dir`: a linha de comando traz a pasta de dados, e outros testes podem rodar ao mesmo tempo.
#[cfg(windows)]
fn auxiliares(dir: &Path) -> Vec<u32> {
    let filtro = format!("Get-CimInstance Win32_Process -Filter \"ParentProcessId={} AND Name='dotnet.exe'\" | Where-Object {{ $_.CommandLine -like '*{}*' }} | ForEach-Object ProcessId",
        std::process::id(), dir.file_name().unwrap().to_str().unwrap());
    let saida = Command::new("powershell").args(["-NoProfile", "-Command", &filtro]).output().unwrap();
    assert!(saida.status.success(), "{saida:?}");
    String::from_utf8_lossy(&saida.stdout).split_whitespace().map(|pid| pid.parse().unwrap()).collect()
}

#[cfg(windows)]
#[test]
#[ignore = "exige o .NET 10"]
fn laco_sem_fim_estoura_o_prazo_e_mata_o_processo() {
    let mut b = Banco::novo();
    b.ver("CREATE FUNCTION dbo.Girar(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Limites].Girar");
    // O prazo curto entra só depois do preparo; a troca encerra os auxiliares abertos.
    b.engine.configure_clr(Some(ClrConfig { timeout_seconds: 2, ..Default::default() }), b.logs.clone());
    // Com a máquina carregada, a partida do auxiliar pode passar de 2 s: repete só nesse caso.
    let dobro = |b: &mut Banco| {
        for _ in 0..10 {
            match b.engine.execute_in_session_strict(&mut b.sessao, "SELECT dbo.Dobro(21)") {
                Ok(r) => return r.rows[0].join(","),
                Err(e) => assert!(e.to_string().contains("Tempo limite CLR"), "{e:?}"),
            }
        }
        panic!("o auxiliar não partiu em 2 s");
    };
    assert_eq!(dobro(&mut b), "42");
    let antes = auxiliares(&b.dir);
    let inicio = Instant::now();
    let erro = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT dbo.Girar(1)").unwrap_err();
    let durou = inicio.elapsed();
    let depois = auxiliares(&b.dir);
    println!("LACO: {durou:?}, auxiliares {antes:?} -> {depois:?}, {erro:?}");
    assert!(matches!(erro, CasError::Sql { number: 6522, .. }), "{erro:?}");
    assert!(durou.as_secs() < 5, "{durou:?}");
    assert!(!antes.is_empty() && depois.len() == antes.len() - 1 && depois.iter().all(|pid| antes.contains(pid)), "{antes:?} -> {depois:?}");
    assert_eq!(dobro(&mut b), "42");
}

#[test]
#[ignore = "exige o .NET 10"]
fn alocar_sem_parar_falha_e_a_funcao_seguinte_funciona() {
    let mut b = Banco::novo();
    b.ver("CREATE FUNCTION dbo.Encher(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Memoria].Encher");
    let erro = b.engine.execute_in_session_strict(&mut b.sessao, "SELECT dbo.Encher(1)").unwrap_err();
    println!("MEMORIA: {erro:?}");
    assert!(matches!(&erro, CasError::Sql { number, message } if *number == 6532 || (*number == 6522 && message.contains("processo"))), "{erro:?}");
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "exige o .NET 10"]
fn macos_recusa_o_auxiliar_sem_sandbox() {
    exemplo();
    let auxiliar = std::env::current_exe().unwrap().parent().unwrap().join("clr/cassql-clr.dll");
    let pid = std::process::id().to_string();
    let saida = Command::new("dotnet").arg(&auxiliar).args(["macos", "dotnet"])
        .arg(&auxiliar).args([&pid, "/", "/", "134217728", "0"]).output().unwrap();
    assert_eq!(saida.status.code(), Some(1));
    assert_eq!(saida.stdout.get(4..9), Some([9, 122, 25, 0, 0].as_slice()));
    let texto = String::from_utf16(&saida.stdout[9..].as_chunks::<2>().0.iter()
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]])).collect::<Vec<_>>()).unwrap();
    assert!(texto.contains("o sistema não confirmou o sandbox"), "{texto}");
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "exige o .NET 10 oficial e sandbox-exec"]
fn macos_vigia_memoria_nativa_e_threads() {
    for (metodo, limite, memoria, numero, mensagem) in [
        ("MemoriaNativa", 320, 128, 6532, "memória vigiada"),
        ("Threads", 1000, 768, 6522, "limite de threads"),
    ] {
        let mut b = Banco::configurado(exemplo(), Some(ClrConfig { heap_mib: 32, memory_mib: memoria, ..Default::default() }));
        b.ver(&format!("CREATE FUNCTION dbo.Limite(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[LimitesMac].{metodo}"));
        let erro = b.engine.execute_in_session_strict(&mut b.sessao, &format!("SELECT dbo.Limite({limite})")).unwrap_err();
        assert!(matches!(&erro, CasError::Sql { number, message } if *number == numero && message.contains(mensagem)), "{erro:?}");
        assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
    }
}

#[cfg(windows)]
#[test]
#[ignore = "exige o .NET 10"]
fn isolamento_nega_arquivo_rede_processo_e_gravacao() {
    let mut b = Banco::novo();
    b.ver("CREATE FUNCTION dbo.Tentar(@acao nvarchar(10), @alvo nvarchar(400)) RETURNS nvarchar(200) AS EXTERNAL NAME Exemplo.[Isolamento].Tentar");
    let auxiliar = std::env::current_exe().unwrap().parent().unwrap().join("clr");
    let segredo = b.dir.join("segredo.txt");
    std::fs::write(&segredo, "segredo").unwrap();
    let invasao = auxiliar.join(format!("invasao_{}.txt", uuid::Uuid::new_v4()));
    let servidor = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    servidor.set_nonblocking(true).unwrap();
    let porta = servidor.local_addr().unwrap().port().to_string();
    let cmd = std::env::var("ComSpec").unwrap();
    let novo = b.dir.join("invasao.txt");
    let log = b.logs.join("segredo.log");
    std::fs::write(&log, "segredo").unwrap();

    let mut tentar = |acao: &str, alvo: &str| b.ver(&format!("SELECT dbo.Tentar(N'{acao}', N'{alvo}')"));
    // Controle: a função lê de fato o que o isolamento libera (a pasta do auxiliar).
    assert_eq!(tentar("ler", auxiliar.join("cassql-clr.dll").to_str().unwrap()), "OK");
    let resultados = [
        ("ler a pasta de dados", tentar("ler", segredo.to_str().unwrap())),
        ("conexão TCP", tentar("tcp", &porta)),
        ("criar processo", tentar("processo", &cmd)),
        ("gravar na pasta do auxiliar", tentar("gravar", invasao.to_str().unwrap())),
        ("gravar na pasta de dados", tentar("gravar", novo.to_str().unwrap())),
        ("ler a pasta de logs", tentar("ler", log.to_str().unwrap())),
    ];
    for (nome, resultado) in &resultados {
        println!("ISOLAMENTO: {nome}: {resultado}");
    }
    let gravou = invasao.exists() || novo.exists();
    let _ = std::fs::remove_file(&invasao);
    assert!(resultados.iter().all(|(_, r)| r.ends_with("Exception")), "ISOLAMENTO FALHOU: {resultados:?}");
    assert!(!gravou, "ISOLAMENTO FALHOU: o arquivo foi gravado");
    assert_eq!(servidor.accept().map(|_| ()).map_err(|e| e.kind()), Err(std::io::ErrorKind::WouldBlock), "ISOLAMENTO FALHOU: o servidor recebeu a conexão");
}

#[cfg(windows)]
#[test]
#[ignore = "exige o .NET 10"]
fn kill_encerra_o_laco_sem_fim_e_o_auxiliar() {
    let mut b = Banco::novo();
    b.ver("CREATE FUNCTION dbo.Girar(@n int) RETURNS int AS EXTERNAL NAME Exemplo.[Limites].Girar");
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
    let antes = auxiliares(&b.dir);
    let spid = b.sessao.session_id;
    let (engine, sessao) = (&b.engine, &mut b.sessao);
    let (erro, durou) = std::thread::scope(|escopo| {
        let quem = escopo.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let pedido = Instant::now();
            engine.diag.kill_session(spid.into());
            pedido
        });
        let erro = engine.execute_in_session_strict(sessao, "SELECT dbo.Girar(1)").unwrap_err();
        let fim = Instant::now();
        (erro, fim.saturating_duration_since(quem.join().unwrap()))
    });
    let depois = auxiliares(&b.dir);
    println!("KILL: {durou:?}, auxiliares {antes:?} -> {depois:?}, {erro:?}");
    assert!(matches!(erro, CasError::Sql { number: 596, .. }), "{erro:?}");
    assert!(durou.as_secs() < 5, "{durou:?}");
    assert!(!antes.is_empty() && depois.len() == antes.len() - 1 && depois.iter().all(|pid| antes.contains(pid)), "{antes:?} -> {depois:?}");
    b.sessao = b.engine.new_session();
    b.ver("USE ClrDemo");
    assert_eq!(b.ver("SELECT dbo.Dobro(21)"), "42");
}

fn medir(nome: &str, mut consulta: impl FnMut()) {
    let tempos = [(); 3].map(|()| {
        let inicio = Instant::now();
        consulta();
        inicio.elapsed()
    });
    println!("{nome}: {tempos:?}");
}
