//! C2: funções REGEXP_* do SQL Server 2025 com SQL real sobre `Engine::open` + `execute`.
//! Exemplos de https://learn.microsoft.com/en-us/sql/t-sql/functions/regexp-like-transact-sql?view=sql-server-ver17
//! e páginas irmãs (regexp-matches, regexp-split-to-table).

use cassql_core::CasError;
use cassql_exec::Engine;
use cassql_types::SqlValue;
use std::path::PathBuf;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cassql_c2_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn s(x: &str) -> SqlValue {
    SqlValue::String(x.into())
}

fn sql_err(r: cassql_core::CasResult<cassql_exec::ExecResult>) -> (i32, String) {
    match r {
        Err(CasError::Sql { number, message }) => (number, message),
        Err(other) => panic!("erro inesperado: {other:?}"),
        Ok(res) => panic!("esperava erro, veio {:?}", res.typed_rows),
    }
}

#[test]
fn regexp_like_where_check_case_and_iif() {
    let tmp = TempDir::new("like");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE RxDb").unwrap();
    eng.execute("USE RxDb").unwrap();
    // Exemplo E da página do REGEXP_LIKE
    eng.execute(
        "CREATE TABLE Employees (\
            ID INT IDENTITY (101, 1), [Name] VARCHAR (150), \
            Email VARCHAR (320) CHECK (REGEXP_LIKE (Email, '^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\\.[A-Za-z]{2,}$')), \
            Phone_Number NVARCHAR (20) CHECK (REGEXP_LIKE (Phone_Number, '^(\\d{3})-(\\d{3})-(\\d{4})$')))",
    )
    .unwrap();
    eng.execute(
        "INSERT INTO Employees ([Name], Email, Phone_Number) VALUES \
         ('Ana', 'ana@contoso.com', '555-123-4567'), ('Abby', 'abby@contoso.com', '555-000-1111')",
    )
    .unwrap();
    let (n, msg) = sql_err(eng.execute("INSERT INTO Employees ([Name], Email) VALUES ('X', 'not an email')"));
    assert_eq!(n, 547, "{msg}");
    assert!(msg.contains("CHECK constraint"), "{msg}");
    assert_eq!(n, sql_err(eng.execute("INSERT INTO Employees ([Name], Phone_Number) VALUES ('Y', '5551234567')")).0);

    // Exemplos A e B
    let r = eng.execute("SELECT [Name] FROM Employees WHERE REGEXP_LIKE ([Name], '^A.*Y$')").unwrap();
    assert!(r.typed_rows.is_empty());
    let r = eng.execute("SELECT [Name] FROM Employees WHERE REGEXP_LIKE ([Name], '^A.*Y$', 'i')").unwrap();
    assert_eq!(r.typed_rows, vec![vec![s("Abby")]]);
    let r = eng.execute("SELECT [Name] FROM Employees WHERE NOT REGEXP_LIKE ([Name], 'b') ORDER BY ID").unwrap();
    assert_eq!(r.typed_rows, vec![vec![s("Ana")]]);

    let r = eng
        .execute(
            "SELECT CASE WHEN REGEXP_LIKE(Email, '^ana@') THEN 1 ELSE 0 END, \
                    IIF(REGEXP_LIKE('ABC', 'abc', 'ci'), 1, 0), IIF(REGEXP_LIKE('ABC', 'abc', 'ic'), 1, 0) \
             FROM Employees WHERE ID = 101",
        )
        .unwrap();
    assert_eq!(r.typed_rows, vec![vec![SqlValue::I32(1), SqlValue::I32(1), SqlValue::I32(0)]]);

    // escalares com SQL real
    let r = eng
        .execute(
            "SELECT REGEXP_REPLACE('123-456-7890', '(\\d{3})-(\\d{3})-(\\d{4})', '(\\1) \\2-\\3'), \
                    REGEXP_SUBSTR(Email, '@(.+)$', 1, 1, 'i', 1), REGEXP_INSTR('abcdef', 'cd', 1, 1, 1), \
                    REGEXP_COUNT('Banana', 'a') \
             FROM Employees WHERE ID = 101",
        )
        .unwrap();
    assert_eq!(
        r.typed_rows,
        vec![vec![s("(123) 456-7890"), s("contoso.com"), SqlValue::I32(5), SqlValue::I32(3)]]
    );
    let (n, msg) = sql_err(eng.execute("SELECT REGEXP_COUNT('a', 'a', 1, 'x')"));
    assert_eq!((n, msg.as_str()), (19303, "Invalid flag provided. 'x' are not valid flags. Only {c,i,s,m} flags are valid."));
}

#[test]
fn regexp_tvfs_and_compatibility_level() {
    let tmp = TempDir::new("tvf");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE RxTvf").unwrap();
    eng.execute("USE RxTvf").unwrap();

    let r = eng
        .execute("SELECT * FROM REGEXP_MATCHES ('Learning #AzureSQL #AzureSQLDB', '#([A-Za-z0-9_]+)')")
        .unwrap();
    assert_eq!(r.columns, vec!["match_id", "start_position", "end_position", "match_value", "substring_matches"]);
    assert_eq!(
        r.typed_rows,
        vec![
            vec![
                SqlValue::I64(1),
                SqlValue::I32(10),
                SqlValue::I32(18),
                s("#AzureSQL"),
                s(r#"[{"value":"AzureSQL","start":11,"length":8}]"#)
            ],
            vec![
                SqlValue::I64(2),
                SqlValue::I32(20),
                SqlValue::I32(30),
                s("#AzureSQLDB"),
                s(r#"[{"value":"AzureSQLDB","start":21,"length":10}]"#)
            ],
        ]
    );

    let r = eng
        .execute("SELECT value, ordinal FROM REGEXP_SPLIT_TO_TABLE ('the quick brown fox jumps over the lazy dog', '\\s+')")
        .unwrap();
    assert_eq!(r.typed_rows.len(), 9);
    assert_eq!(r.typed_rows[0], vec![s("the"), SqlValue::I64(1)]);
    assert_eq!(r.typed_rows[8], vec![s("dog"), SqlValue::I64(9)]);

    eng.execute("CREATE TABLE Posts (id INT, body NVARCHAR(200))").unwrap();
    eng.execute("INSERT INTO Posts VALUES (1, N'Learning #AzureSQL #AzureSQLDB'), (2, N'sem tags')").unwrap();
    let r = eng
        .execute(
            "SELECT p.id, m.match_id, m.match_value FROM Posts AS p \
             CROSS APPLY REGEXP_MATCHES(p.body, '#([A-Za-z0-9_]+)') AS m ORDER BY p.id, m.match_id",
        )
        .unwrap();
    assert_eq!(
        r.typed_rows,
        vec![
            vec![SqlValue::I32(1), SqlValue::I64(1), s("#AzureSQL")],
            vec![SqlValue::I32(1), SqlValue::I64(2), s("#AzureSQLDB")],
        ]
    );

    // Nível 160: REGEXP_LIKE some (195) e as TVFs viram objeto inexistente (208); REGEXP_COUNT segue valendo.
    eng.execute("ALTER DATABASE RxTvf SET COMPATIBILITY_LEVEL = 160").unwrap();
    let (n, msg) = sql_err(eng.execute("SELECT id FROM Posts WHERE REGEXP_LIKE(body, 'Azure')"));
    assert_eq!((n, msg.as_str()), (195, "'REGEXP_LIKE' is not a recognized built-in function name."));
    assert_eq!(sql_err(eng.execute("SELECT * FROM REGEXP_SPLIT_TO_TABLE('a b', ' ')")).0, 208);
    let r = eng.execute("SELECT REGEXP_COUNT(body, 'Azure') FROM Posts WHERE id = 1").unwrap();
    assert_eq!(r.typed_rows, vec![vec![SqlValue::I32(2)]]);

    eng.execute("ALTER DATABASE RxTvf SET COMPATIBILITY_LEVEL = 170").unwrap();
    let r = eng.execute("SELECT id FROM Posts WHERE REGEXP_LIKE(body, 'Azure')").unwrap();
    assert_eq!(r.typed_rows, vec![vec![SqlValue::I32(1)]]);
}

/// P0 do Neo: padrão > 8000 bytes, replacement > 2 MB, saída do REGEXP_REPLACE sem teto.
#[test]
fn regexp_hostile_inputs_are_bounded() {
    let tmp = TempDir::new("limits");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();

    let r = eng.execute("SELECT REGEXP_COUNT('b', REPLICATE(CAST('a' AS VARCHAR(MAX)), 8000))").unwrap();
    assert_eq!(r.typed_rows, vec![vec![SqlValue::I32(0)]]);
    let (n, msg) = sql_err(eng.execute("SELECT REGEXP_COUNT('b', REPLICATE(CAST('a' AS VARCHAR(MAX)), 8001))"));
    assert_eq!(n, 19300);
    assert!(msg.contains("pattern exceeds the maximum of 8000 bytes"), "{msg}");

    let (n, msg) = sql_err(eng.execute(
        "SELECT REGEXP_REPLACE('abc', 'b', REPLICATE(CAST('x' AS VARCHAR(MAX)), 2097153))",
    ));
    assert_eq!(n, 19311);
    assert!(msg.contains("'string_replacement'"), "{msg}");

    // Caso medido: 2001 inserções de 10 000 'x' = 20 012 000 caracteres.
    let (n, msg) = sql_err(eng.execute(
        "SELECT REGEXP_REPLACE(REPLICATE('a', 2000), '', REPLICATE(CAST('x' AS VARCHAR(MAX)), 10000))",
    ));
    assert_eq!(
        (n, msg.as_str()),
        (8152, "REGEXP_REPLACE output size exceeds maximum allowed limit (16777216 bytes).")
    );
}

/// P1 do Neo: CHECK com REGEXP_LIKE também vale no UPDATE (547) e não altera a linha.
#[test]
fn regexp_check_rejects_update() {
    let tmp = TempDir::new("upd");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE RxUpd").unwrap();
    eng.execute("USE RxUpd").unwrap();
    eng.execute(
        "CREATE TABLE Contato (id INT PRIMARY KEY, \
         Email VARCHAR(320) CONSTRAINT ck_email CHECK (REGEXP_LIKE(Email, '^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\\.[A-Za-z]{2,}$')))",
    )
    .unwrap();
    eng.execute("INSERT INTO Contato VALUES (1, 'ana@contoso.com')").unwrap();
    eng.execute("UPDATE Contato SET Email = 'ana.b@contoso.com.br' WHERE id = 1").unwrap();
    let (n, msg) = sql_err(eng.execute("UPDATE Contato SET Email = 'sem arroba' WHERE id = 1"));
    assert_eq!(n, 547, "{msg}");
    assert!(msg.contains("ck_email"), "{msg}");
    let r = eng.execute("SELECT Email FROM Contato WHERE id = 1").unwrap();
    assert_eq!(r.typed_rows, vec![vec![s("ana.b@contoso.com.br")]]);
}

/// Neo P2: nível de compatibilidade fora de 100..170 (múltiplo de 10) dá 15048 e não muda nada;
/// CREATE DATABASE não tem a opção COMPATIBILITY_LEVEL (erro de sintaxe 102).
#[test]
fn compatibility_level_validation() {
    let tmp = TempDir::new("compat");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE C1").unwrap();
    let nivel = |eng: &mut Engine| {
        eng.execute("SELECT compatibility_level FROM sys.databases WHERE name = 'C1'").unwrap().typed_rows[0][0]
            .to_i64()
            .unwrap()
    };
    eng.execute("ALTER DATABASE C1 SET COMPATIBILITY_LEVEL = 150").unwrap();
    assert_eq!(nivel(&mut eng), 150);
    for ruim in ["256", "1000", "-170", "99", "175", "180", "90", "255"] {
        let (n, msg) = sql_err(eng.execute(&format!("ALTER DATABASE C1 SET COMPATIBILITY_LEVEL = {ruim}")));
        assert_eq!(n, 15048, "{ruim}: {msg}");
        assert_eq!(nivel(&mut eng), 150, "{ruim} não pode alterar o nível");
    }
    let (n, msg) = sql_err(eng.execute("ALTER DATABASE C1 SET COMPATIBILITY_LEVEL = abc"));
    assert_eq!((n, msg.as_str()), (102, "Incorrect syntax near 'ABC'."));
    // R15-I: a mensagem cita o símbolo, não o nome interno do token (`EQ`, `LPAREN`)
    let (n, msg) = sql_err(eng.execute("ALTER DATABASE C1 SET COMPATIBILITY_LEVEL == 170"));
    assert_eq!((n, msg.as_str()), (102, "Incorrect syntax near '='."));
    let (n, msg) = sql_err(eng.execute("ALTER DATABASE C1 SET COMPATIBILITY_LEVEL = (150)"));
    assert_eq!((n, msg.as_str()), (102, "Incorrect syntax near '('."));
    assert_eq!(nivel(&mut eng), 150);
    eng.execute("ALTER DATABASE C1 SET COMPATIBILITY_LEVEL 170").unwrap();
    assert_eq!(nivel(&mut eng), 170);

    let (n, msg) = sql_err(eng.execute("CREATE DATABASE C2 WITH COMPATIBILITY_LEVEL = 180"));
    assert_eq!((n, msg.as_str()), (102, "Incorrect syntax near 'COMPATIBILITY_LEVEL'."));
    let r = eng.execute("SELECT name FROM sys.databases WHERE name = 'C2'").unwrap();
    assert!(r.typed_rows.is_empty());
}

/// Neo P2: `CURRENT_DATE` é niládica na doc; o casSQL aceita os parênteses como já aceita `CURRENT_TIMESTAMP()`.
#[test]
fn current_date_with_and_without_parentheses() {
    let tmp = TempDir::new("curdate");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    let r = eng
        .execute("SELECT CURRENT_DATE, CURRENT_DATE(), CAST(GETDATE() AS DATE), CAST(CURRENT_TIMESTAMP() AS DATE)")
        .unwrap();
    let row = &r.typed_rows[0];
    assert_eq!(row[0], row[1]);
    assert_eq!(row[0], row[2]);
    assert_eq!(row[0], row[3]);
}

/// Teto de trabalho do motor (MAX_WORK real): REGEXP_MATCHES calcula os 1000 grupos e chega ao SQL como 8623;
/// REGEXP_SUBSTR com `group` calcula só 1 grupo e responde.
#[test]
fn regexp_work_limit_is_8623() {
    let tmp = TempDir::new("8623");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    let pat = "'(?:' + REPLICATE('(a)|', 999) + '(a))+'";
    let (n, msg) = sql_err(eng.execute(&format!("SELECT * FROM REGEXP_MATCHES(REPLICATE('a', 1000), {pat})")));
    assert_eq!(n, 8623, "{msg}");
    assert!(msg.starts_with("The query processor ran out of internal resources and could not produce a query plan."), "{msg}");
    let r = eng.execute(&format!("SELECT REGEXP_SUBSTR(REPLICATE('a', 1000), {pat}, 1, 1, 'c', 1)")).unwrap();
    assert_eq!(r.typed_rows, vec![vec![s("a")]]);
}

/// ATTENTION do cliente marca o spid; o motor de regex consulta e o SQL recebe 3617.
#[test]
fn regexp_count_honors_cancel() {
    let tmp = TempDir::new("cancel");
    let eng = Engine::open(tmp.0.clone()).unwrap();
    // A marca de cancelamento é GLOBAL ao processo (`cassql_types::cancel`), e cada `Engine` numera as sessões a partir de 52:
    // um teste com sessão nova (`new_session`) em paralelo poderia receber esta marca. Hoje este é o único teste do binário
    // que cancela e que cria sessão nova; um segundo teste assim precisa de serialização (Mutex estático).
    let mut sess = eng.new_session();
    let spid = sess.session_id;
    cassql_types::cancel::request(spid);
    let r = eng.execute_in_session(&mut sess, "SELECT REGEXP_COUNT(REPLICATE('ab', 1000), 'b')");
    cassql_types::cancel::clear(spid);
    let (n, msg) = sql_err(r);
    assert_eq!((n, msg.as_str()), (3617, "The batch was canceled by the client."));
    let r = eng.execute_in_session(&mut sess, "SELECT REGEXP_COUNT(REPLICATE('ab', 1000), 'b')").unwrap();
    assert_eq!(r.typed_rows, vec![vec![SqlValue::I32(1000)]]);
}
