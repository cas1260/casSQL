//! Identidade SQL Server 2025 RTM (17.0.1000.7, compat 170, versão interna 998) vista por T-SQL real.

use cassql_exec::Engine;
use std::path::PathBuf;

/// Pasta temporária apagada também quando uma asserção falha (o `Drop` roda no unwind).
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::ops::Deref for TempDir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

fn temp_dir(tag: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("cassql_sql2025_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn col(r: &cassql_exec::ExecResult, name: &str) -> usize {
    r.columns.iter().position(|c| c.eq_ignore_ascii_case(name)).unwrap()
}

#[test]
fn versao_e_propriedades_do_servidor() {
    let dir = temp_dir("ident");
    let mut eng = Engine::open(dir.clone()).unwrap();
    let r = eng
        .execute(
            "SELECT @@VERSION, SERVERPROPERTY('ProductVersion'), SERVERPROPERTY('ProductMajorVersion'),
                    SERVERPROPERTY('ProductMinorVersion'), SERVERPROPERTY('ProductBuild'),
                    SERVERPROPERTY('ResourceVersion'), SERVERPROPERTY('ProductLevel'),
                    @@MICROSOFTVERSION, DATABASEPROPERTYEX('master', 'Version'), DATABASEPROPERTY('master', 'version'),
                    SERVERPROPERTY('Edition'), SERVERPROPERTY('EditionID'), SERVERPROPERTY('EngineEdition')",
        )
        .unwrap();
    let row = &r.rows[0];
    assert!(row[0].starts_with("Microsoft SQL Server 2025 (RTM) - 17.0.1000.7"), "{}", row[0]);
    // no 2025 o EditionID -2117995310 é "Developer Enterprise" (Learn: SERVERPROPERTY); "Developer Edition" vale até o 2022
    assert_eq!(
        &row[1..],
        &[
            "17.0.1000.7",
            "17",
            "0",
            "1000",
            "17.00.1000",
            "RTM",
            "285213672",
            "998",
            "998",
            "Enterprise Developer Edition (64-bit)",
            "-2117995310",
            "3"
        ]
    );
    // SQL Server 2025 (Learn: SERVERPROPERTY): 0 = autenticação SQL ligada; antes NULL (R15-E)
    let r = eng.execute("SELECT SERVERPROPERTY('IsExternalAuthenticationOnly')").unwrap();
    assert_eq!(r.rows[0][0], "0");
    drop(eng);
}

#[test]
fn niveis_de_compatibilidade_e_sp_helpdb() {
    let dir = temp_dir("compat");
    {
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE DATABASE NovoDB").unwrap();
        eng.execute("CREATE DATABASE LegadoDB").unwrap();
        eng.execute("ALTER DATABASE LegadoDB SET COMPATIBILITY_LEVEL = 150").unwrap();
        let r = eng
            .execute("SELECT name, compatibility_level FROM sys.databases ORDER BY database_id")
            .unwrap();
        assert_eq!(
            r.rows,
            vec![
                vec!["master", "170"],
                vec!["tempdb", "170"],
                vec!["model", "170"],
                vec!["msdb", "170"],
                vec!["NovoDB", "170"],
                vec!["LegadoDB", "150"],
            ]
        );
        let v = eng.execute("SELECT version FROM sys.sysdatabases WHERE name = 'NovoDB'").unwrap();
        assert_eq!(v.rows, vec![vec!["998"]]);

        let h = eng.execute("EXEC sp_helpdb 'LegadoDB'").unwrap();
        assert_eq!(h.rows[0][col(&h, "compatibility_level")], "150");
        assert!(h.rows[0][col(&h, "status")].contains("Version=998"));
    }
    // Reabrir mantém o nível escolhido.
    let mut eng = Engine::open(dir.clone()).unwrap();
    let r = eng
        .execute("SELECT compatibility_level FROM sys.databases WHERE name IN ('LegadoDB', 'NovoDB') ORDER BY name")
        .unwrap();
    assert_eq!(r.rows, vec![vec!["150"], vec!["170"]]);

    // Revisão de código: `SET <opção>, COMPATIBILITY_LEVEL = <inválido>` dava 15048 DEPOIS de gravar a outra opção (o
    // cliente recebia erro com o banco já em SIMPLE ou OFFLINE). O nível é validado antes de qualquer efeito.
    let rm = |eng: &mut Engine| {
        eng.execute("SELECT recovery_model_desc, state_desc, compatibility_level FROM sys.databases WHERE name = 'LegadoDB'")
            .unwrap()
            .rows
    };
    let antes = rm(&mut eng);
    for ruim in [
        "ALTER DATABASE LegadoDB SET RECOVERY SIMPLE, COMPATIBILITY_LEVEL = 175",
        "ALTER DATABASE LegadoDB SET COMPATIBILITY_LEVEL = 175, OFFLINE",
    ] {
        let e = eng.execute(ruim).unwrap_err();
        assert!(matches!(e, cassql_core::CasError::Sql { number: 15048, .. }), "{ruim}: {e:?}");
        assert_eq!(rm(&mut eng), antes, "{ruim}: o banco mudou apesar do erro");
    }
    drop(eng);
}

#[test]
fn backup_2025_e_backup_da_v011_continuam_restauraveis() {
    let dir = temp_dir("bak");
    let bak = dir.join("app.bak");
    let bak_str = bak.to_string_lossy().replace('\'', "''");
    let mut eng = Engine::open(dir.clone()).unwrap();
    eng.execute("CREATE DATABASE AppDB").unwrap();
    eng.execute("USE AppDB").unwrap();
    eng.execute("CREATE TABLE dbo.t (id INT PRIMARY KEY, nome NVARCHAR(20))").unwrap();
    eng.execute("INSERT INTO dbo.t VALUES (1, N'um'), (2, N'dois')").unwrap();
    eng.execute("USE master").unwrap();
    eng.execute(&format!("BACKUP DATABASE AppDB TO DISK = '{}' WITH INIT, CHECKSUM", bak_str)).unwrap();

    let header = |eng: &mut Engine| {
        let h = eng.execute(&format!("RESTORE HEADERONLY FROM DISK = '{}'", bak_str)).unwrap();
        (
            h.rows[0][col(&h, "DatabaseVersion")].clone(),
            h.rows[0][col(&h, "SoftwareVersionMajor")].clone(),
            h.rows[0][col(&h, "CompatibilityLevel")].clone(),
        )
    };
    let restaura = |eng: &mut Engine| {
        eng.execute("DROP DATABASE AppDB").unwrap();
        eng.execute(&format!("RESTORE DATABASE AppDB FROM DISK = '{}' WITH REPLACE", bak_str)).unwrap();
        let r = eng.execute("SELECT id, nome FROM AppDB.dbo.t ORDER BY id").unwrap();
        assert_eq!(r.rows, vec![vec!["1", "um"], vec!["2", "dois"]]);
    };
    assert_eq!(header(&mut eng), ("998".into(), "17".into(), "170".into()));
    restaura(&mut eng);

    // A v0.1.1 gravava SSET major 16 (SQL Server 2022): o byte 93 do DBLK SSET fica fora do checksum do cabeçalho.
    // O CRC do arquivo inteiro (EOTM + 60) é zerado: zero = não carimbado, e a verificação é pulada.
    let mut raw = std::fs::read(&bak).unwrap();
    let sset = raw.windows(4).position(|w| w == b"SSET").unwrap();
    raw[sset + 93] = 16;
    let eotm = raw.windows(4).rposition(|w| w == b"EOTM").unwrap();
    raw[eotm + 60..eotm + 64].fill(0);
    std::fs::write(&bak, &raw).unwrap();
    assert_eq!(header(&mut eng), ("957".into(), "16".into(), "170".into()));
    restaura(&mut eng);

    drop(eng);
}

/// SSMS 19/20: todos os pontos que informam versão concordam na mesma sessão, também depois do reset do pool, e só a identidade muda.
#[test]
fn sessao_do_ssms_antigo_ve_2022_em_todos_os_pontos() {
    let dir = temp_dir("ssms");
    let eng = Engine::open(dir.clone()).unwrap();
    let mut comum = eng.new_session();
    eng.execute_in_session_strict(&mut comum, "CREATE DATABASE Novo").unwrap();
    let mut ssms = eng.new_session();
    ssms.app_name = "Microsoft SQL Server Management Studio".into();
    ssms.server_version = cassql_core::version::ServerVersion::for_client(&ssms.app_name, Some((5, 15)));

    let confere = |s: &mut cassql_exec::SessionState, produto: &str, major: i32, nivel: &str| {
        let um = |s: &mut cassql_exec::SessionState, sql: &str| eng.execute_in_session_strict(s, sql).unwrap().rows;
        let r = um(s, "SELECT @@VERSION, SERVERPROPERTY('ProductVersion'), SERVERPROPERTY('ProductMajorVersion'), SERVERPROPERTY('ResourceVersion'),
            @@MICROSOFTVERSION / 0x1000000, DATABASEPROPERTYEX('Novo', 'Version')");
        assert!(r[0][0].contains(produto), "{}", r[0][0]);
        assert_eq!(&r[0][1..], &[produto.to_string(), major.to_string(), format!("{major}.00.1000"), major.to_string(), "998".into()]);
        assert_eq!(um(s, "EXEC master.dbo.xp_msver 'ProductVersion'")[0][2..], [(major << 16).to_string(), produto.to_string()]);
        assert_eq!(um(s, "EXEC sp_MSgetversion")[0][0], produto);
        assert!(um(s, "EXEC sp_server_info")[1][2].contains(&format!("{major}.00.1000")));
        assert_eq!(um(s, "SELECT compatibility_level FROM sys.databases WHERE name = 'Novo'")[0][0], nivel);
        assert_eq!(um(s, "SELECT cmptlevel FROM sys.sysdatabases WHERE name = 'Novo'")[0][0], nivel);
        let h = eng.execute_in_session_strict(s, "EXEC sp_helpdb 'Novo'").unwrap();
        assert_eq!(h.rows[0][col(&h, "compatibility_level")], nivel);
    };
    confere(&mut ssms, "16.0.1000.6", 16, "160");
    confere(&mut comum, "17.0.1000.7", 17, "170");
    eng.reset_session(&mut ssms, false, "Novo").unwrap();
    confere(&mut ssms, "16.0.1000.6", 16, "160");
    // O nível gravado continua 170: REGEXP_LIKE, que o exige, funciona também na sessão do SSMS.
    assert_eq!(eng.execute_in_session_strict(&mut ssms, "SELECT 1 WHERE REGEXP_LIKE('abc', 'b')").unwrap().rows, vec![vec!["1"]]);
}

/// Formas de T-SQL que só o designer de tabelas e diagramas do SSMS usa.
#[test]
fn comandos_do_designer_do_ssms() {
    let dir = temp_dir("designer");
    let eng = Engine::open(dir.clone()).unwrap();
    let mut s = eng.new_session();
    let mut run = |sql: &str| eng.execute_in_session_strict(&mut s, sql);
    // Restrição de tabela sem vírgula (sysdiagrams) e dicas sem vírgula (cópia ao recriar a tabela).
    run("CREATE TABLE dbo.diag (name sysname NOT NULL, dono int NOT NULL, id int PRIMARY KEY IDENTITY, texto varchar(max) CONSTRAINT UK_diag UNIQUE (dono, name))").unwrap();
    run("INSERT dbo.diag (name, dono) VALUES (N'a', 1), (N'b', 1)").unwrap();
    assert!(run("INSERT dbo.diag (name, dono) VALUES (N'a', 1)").is_err());
    run("CREATE TABLE dbo.Tmp_diag (name sysname NOT NULL)").unwrap();
    run("IF EXISTS(SELECT * FROM dbo.diag) EXEC('INSERT INTO dbo.Tmp_diag (name) SELECT name FROM dbo.diag WITH (HOLDLOCK TABLOCKX)')").unwrap();
    assert_eq!(run("SELECT COUNT(*) FROM dbo.Tmp_diag").unwrap().rows, vec![vec!["2"]]);
    // EXEC @nome: só o nome de uma procedure, nunca outro comando.
    run("CREATE PROCEDURE dbo.lista @n int = 1 AS SELECT @n").unwrap();
    assert_eq!(run("DECLARE @p nvarchar(300) = N'[master].dbo.lista'; CREATE TABLE #t (n int); INSERT INTO #t EXEC @p 7; SELECT n FROM #t").unwrap().rows, vec![vec!["7"]]);
    for ruim in ["dbo.lista; DROP TABLE dbo.diag", "dbo.lista 1", "@p", "('DROP TABLE dbo.diag')", ""] {
        let e = run(&format!("DECLARE @p nvarchar(300) = N'{}'; EXEC @p", ruim.replace('\'', "''"))).unwrap_err();
        assert!(matches!(e, cassql_core::CasError::Sql { number: 2812, .. }), "{ruim}: {e:?}");
    }
    assert_eq!(run("SELECT COUNT(*) FROM dbo.diag").unwrap().rows, vec![vec!["2"]]);
    // A variável não contorna a permissão: sem EXECUTE, o mesmo 229 da chamada direta.
    run("CREATE LOGIN leitor WITH PASSWORD = 'Senha#Teste1'").unwrap();
    run("CREATE USER leitor FOR LOGIN leitor").unwrap();
    let mut leitor = eng.new_session();
    leitor.login_name = "leitor".into();
    for sql in ["EXEC dbo.lista", "DECLARE @p sysname = N'dbo.lista'; EXEC @p"] {
        let e = eng.execute_in_session_strict(&mut leitor, sql).unwrap_err();
        assert!(matches!(e, cassql_core::CasError::Sql { number: 229, .. }), "{sql}: {e:?}");
    }
    // syscomments segue a regra de sys.sql_modules: sem permissão no módulo, nem a linha nem o texto; VIEW DEFINITION libera os dois.
    run("CREATE VIEW dbo.v_diag AS SELECT id FROM dbo.diag").unwrap();
    run("CREATE TRIGGER dbo.tr_diag ON dbo.diag AFTER INSERT, UPDATE AS SET NOCOUNT ON").unwrap();
    let visiveis = |s: &mut cassql_exec::SessionState, view: &str, id: &str, texto: &str|
        eng.execute_in_session_strict(s, &format!("SELECT {id}, {texto} FROM {view} ORDER BY {id}")).unwrap().rows;
    for (permissao, esperado) in [("", 0), ("GRANT VIEW DEFINITION ON dbo.v_diag TO leitor", 1), ("GRANT VIEW DEFINITION ON dbo.lista TO leitor", 2)] {
        if !permissao.is_empty() { run(permissao).unwrap(); }
        let modulos = visiveis(&mut leitor, "sys.sql_modules", "object_id", "definition");
        assert_eq!(modulos.len(), esperado, "{permissao}");
        for view in ["syscomments", "sys.syscomments", "dbo.syscomments", "master.dbo.syscomments", "master.sys.syscomments"] {
            assert_eq!(visiveis(&mut leitor, view, "id", "text"), modulos, "{view} {permissao}");
        }
    }
    // sp_helptrigger: a tabela invisível responde como inexistente.
    let erro = |s: &mut cassql_exec::SessionState, sql: &str| match eng.execute_in_session_strict(s, sql) {
        Err(cassql_core::CasError::Sql { number, .. }) => number,
        outro => panic!("{sql}: {outro:?}"),
    };
    assert_eq!(erro(&mut leitor, "EXEC sp_helptrigger N'dbo.diag'"), 15009);
    run("ALTER TABLE dbo.diag ADD CONSTRAINT CK_diag CHECK (id > 0)").unwrap();
    assert_eq!(erro(&mut leitor, "EXEC sp_MStablechecks N'dbo.diag'"), 15001);
    assert_eq!(erro(&mut leitor, "EXEC sp_MShelpcolumns N'dbo.diag', NULL"), 15001);
    assert_eq!(erro(&mut leitor, "EXEC sp_MShelpindex N'dbo.diag', NULL, 1"), 15001);
    assert_eq!(eng.execute_in_session_strict(&mut leitor, "SELECT OBJECT_SCHEMA_NAME(OBJECT_ID('dbo.diag'))").unwrap().rows, vec![vec!["NULL"]]);
    run("GRANT SELECT ON dbo.diag TO leitor").unwrap();
    let checks = eng.execute_in_session_strict(&mut leitor, "EXEC sp_MStablechecks N'dbo.diag'").unwrap();
    assert_eq!(checks.rows[0][0], "CK_diag");
    assert!(checks.rows[0][1].contains("id"));
    assert_eq!(&checks.rows[0][2..], ["0", "0"]);
    run("ALTER TABLE dbo.diag NOCHECK CONSTRAINT CK_diag").unwrap();
    assert_eq!(&run("EXEC sp_MStablechecks N'dbo.diag', 1").unwrap().rows[0][2..], ["16384", "1"]);
    let cols = run("EXEC sp_MShelpcolumns N'dbo.diag', NULL, 'id', 1").unwrap();
    assert_eq!((cols.columns.len(), cols.rows.len()), (29, 4));
    assert_eq!(&cols.rows[2][..6], ["id", "3", "int", "4", "10", "0"]);
    assert_eq!(&cols.rows[2][10..14], ["1", "4", "1", "1"]);
    let ix = run("EXEC sp_MShelpindex [dbo.diag], NULL, 1").unwrap();
    assert_eq!((ix.columns.len(), ix.rows.len()), (25, 2));
    assert_eq!(&ix.rows[0][1..5], ["2066", "1", "0", "id"]);
    run("CREATE TABLE dbo.filha_diag (a int CONSTRAINT FK_diag REFERENCES dbo.diag(id) ON DELETE CASCADE)").unwrap();
    let refs = "EXEC sp_MStablerefs N'dbo.diag', N'actualtables', N'both', NULL";
    assert!(eng.execute_in_session_strict(&mut leitor, refs).unwrap().rows.is_empty());
    let fks = run(refs).unwrap();
    assert_eq!((fks.columns.len(), fks.rows.len()), (40, 1));
    assert_eq!(&fks.rows[0][..5], ["diag", "filha_diag", "FK_diag", "2067", "a"]);
    assert_eq!(&fks.rows[0][36..], ["dbo", "dbo", "1", "0"]);
    let grants = run("EXEC sp_MSobjectprivs N'dbo.diag'").unwrap();
    assert_eq!(grants.columns.len(), 9);
    assert_eq!(&grants.rows[0][3..7], ["leitor", "205", "diag", "dbo"]);
    assert_eq!(run("EXEC sp_MSdependencies N'dbo.diag', NULL, 0x60005, NULL, 1").unwrap().rows, vec![vec!["4", "v_diag", "dbo", "1"]]);
    let linha = vec![["tr_diag", "dbo", "1", "0", "1", "1", "0", "dbo"].map(String::from).to_vec()];
    assert_eq!(eng.execute_in_session_strict(&mut leitor, "EXEC sp_helptrigger N'dbo.diag'").unwrap().rows, linha);
    assert_eq!(run("EXEC sp_helptrigger '[dbo].[diag]', 'insert'").unwrap().rows, linha);
    assert!(run("EXEC sp_helptrigger 'dbo.diag', 'delete'").unwrap().rows.is_empty());
    let mut sa = eng.new_session();
    for (sql, numero) in [("EXEC sp_helptrigger 'dbo.diag', 'xx'", 15305), ("EXEC sp_helptrigger 'dbo.nada'", 15009), ("EXEC sp_helptrigger 'msdb.dbo.diag'", 15250),
        ("EXEC sp_helptrigger", 201), ("EXEC sp_help_fulltext_catalogs N'nada'", 7641), ("SELECT * FROM dbo.syspolicy_configuration", 208)] {
        assert_eq!(erro(&mut sa, sql), numero, "{sql}");
    }
    let vazio = run("EXEC sp_help_fulltext_catalogs").unwrap();
    assert_eq!((vazio.columns.join(","), vazio.rows.len()), ("ftcatid,NAME,PATH,STATUS,NUMBER_FULLTEXT_TABLES".into(), 0));
    assert!(run("SELECT ftcatid, name, status, path FROM sysfulltextcatalogs").unwrap().rows.is_empty());
    assert_eq!(run("SELECT CAST((SELECT current_value FROM msdb.dbo.syspolicy_configuration WHERE name = 'Enabled') AS bit)").unwrap().rows, vec![vec!["0"]]);
    // Transfer do SMO.
    assert!(run("SELECT name, delete_referential_action, is_system_named & 4 FROM sys.edge_constraints").unwrap().rows.is_empty());
    assert!(run("SELECT object_id, clause_number, from_object_id, to_object_id FROM sys.edge_constraint_clauses").unwrap().rows.is_empty());
    // Object Explorer, gatilhos de servidor; e o CHECK que o designer confere antes de salvar.
    assert!(run("SELECT tr.name, ssmod.definition FROM master.sys.server_triggers AS tr LEFT OUTER JOIN sys.server_sql_modules AS ssmod ON ssmod.object_id = tr.object_id").unwrap().rows.is_empty());
    assert_eq!(run("select 0 from ( select cast(1 as decimal(12, 2)) as 'Preco', cast('JAN 01 2008 00:00AM' as datetime2(3)) as 'Criado' ) ExprTest where ([Preco] >= 0)").unwrap().rows, vec![vec!["0"]]);
    // Tipo do usuário em parâmetro.
    run("CREATE TYPE dbo.apelido FROM varchar(20)").unwrap();
    run("CREATE TYPE dbo.tt AS TABLE (a int)").unwrap();
    run("CREATE PROCEDURE dbo.p_tipos @a dbo.apelido, @b int, @t dbo.tt READONLY AS SELECT 1").unwrap();
    assert_eq!(run("SELECT TYPE_NAME(user_type_id), max_length FROM sys.parameters WHERE object_id=OBJECT_ID('dbo.p_tipos') AND parameter_id=1").unwrap().rows, vec![vec!["apelido", "20"]]);
    run("CREATE FUNCTION dbo.f_tipos(@a dbo.apelido, @n sysname) RETURNS dbo.apelido AS BEGIN RETURN @a END").unwrap();
    assert_eq!(run("SELECT TYPE_NAME(system_type_id), TYPE_NAME(user_type_id), max_length FROM sys.parameters WHERE object_id=OBJECT_ID('dbo.f_tipos') ORDER BY parameter_id").unwrap().rows,
        [["varchar", "apelido", "20"], ["varchar", "apelido", "20"], ["nvarchar", "sysname", "256"]].map(|l| l.map(String::from).to_vec()));
    // O tipo do usuário sai da coluna quando o designer a muda para um tipo comum, e entra no caminho contrário.
    run("CREATE TABLE dbo.troca(a dbo.apelido, b int)").unwrap();
    run("ALTER TABLE dbo.troca ALTER COLUMN a varchar(30)").unwrap();
    run("ALTER TABLE dbo.troca ALTER COLUMN b dbo.apelido").unwrap();
    assert_eq!(run("SELECT TYPE_NAME(user_type_id), max_length FROM sys.columns WHERE object_id=OBJECT_ID('dbo.troca') ORDER BY column_id").unwrap().rows,
        [["varchar", "30"], ["apelido", "20"]].map(|l| l.map(String::from).to_vec()));
    // Espaço da tabela: a partição do heap ou do índice clustered é o recipiente da unidade de alocação.
    assert_eq!(run("SELECT p.index_id FROM sys.partitions p JOIN sys.allocation_units a ON a.container_id = p.partition_id WHERE p.object_id IN (OBJECT_ID('dbo.diag'), OBJECT_ID('dbo.troca')) ORDER BY 1").unwrap().rows,
        vec![vec!["0"], vec!["1"]]);
    run("CREATE TABLE dbo.sem_linhas(id int IDENTITY(1,1))").unwrap();
    assert_eq!(run("SELECT last_value FROM sys.identity_columns WHERE object_id=OBJECT_ID('dbo.sem_linhas')").unwrap().rows, vec![vec!["NULL"]]);
    run("CREATE TABLE dbo.saldos(Saldo decimal(12,2), Dobro AS (Saldo * 2))").unwrap();
    let calc = run("EXEC sp_MShelpcolumns N'dbo.saldos', NULL, 'id', 1").unwrap();
    assert_eq!(&calc.rows[1][3..6], ["9", "14", "2"]);
    assert_eq!(run("SELECT PARAMETER_NAME, DATA_TYPE, CHARACTER_MAXIMUM_LENGTH, USER_DEFINED_TYPE_CATALOG, USER_DEFINED_TYPE_SCHEMA, USER_DEFINED_TYPE_NAME
        FROM INFORMATION_SCHEMA.PARAMETERS WHERE SPECIFIC_NAME = 'p_tipos' ORDER BY ORDINAL_POSITION").unwrap().rows, [
        ["@a", "varchar", "20", "master", "dbo", "apelido"], ["@b", "int", "NULL", "NULL", "NULL", "NULL"], ["@t", "table type", "NULL", "master", "dbo", "tt"],
    ].map(|linha| linha.map(String::from).to_vec()));
    // Catálogo consultado ao abrir e salvar.
    assert_eq!(run("SELECT groupname FROM sysfilegroups").unwrap().rows, vec![vec!["PRIMARY"]]);
    assert_eq!(run("SELECT lob_data_space_id FROM sys.tables WHERE name IN ('diag', 'Tmp_diag') ORDER BY name").unwrap().rows, vec![vec!["1"], vec!["0"]]);
    assert_eq!(run("SELECT COLUMNPROPERTY(OBJECT_ID('dbo.diag'), 'texto', 'UsesAnsiTrim')").unwrap().rows, vec![vec!["1"]]);
    assert!(run("SELECT text FROM syscomments WHERE id = OBJECT_ID('dbo.lista')").unwrap().rows[0][0].contains("SELECT @n"));
    for sql in ["SELECT * FROM sys.partition_parameters", "SELECT * FROM sys.destination_data_spaces",
        "SELECT data_space_id FROM sys.master_files", "SELECT tdefault, domain, uid FROM systypes", "SELECT altuid, issqlrole FROM sysusers"] {
        run(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}
