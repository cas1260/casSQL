//! PKG-D: funções escalares novas do SQL Server 2025 com SQL real sobre `Engine::open` + `execute`.
//! Exemplos de https://learn.microsoft.com/en-us/sql/t-sql/functions/<nome>-transact-sql?view=sql-server-ver17
//! (base64-encode/decode, unistr, edit-distance*, jaro-winkler-*, substring, dateadd, vector-norm/normalize, vectorproperty)
//! e da visão geral https://learn.microsoft.com/en-us/sql/relational-databases/fuzzy-string-match/overview?view=sql-server-ver17

use cassql_core::CasError;
use cassql_exec::Engine;
use cassql_types::{SqlType, SqlValue};
use std::path::PathBuf;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("cassql_pkgd_{}_{}", tag, std::process::id()));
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

fn sql_err(r: cassql_core::CasResult<cassql_exec::ExecResult>) -> (i32, String) {
    match r {
        Err(CasError::Sql { number, message }) => (number, message),
        Err(other) => panic!("erro inesperado: {other:?}"),
        Ok(res) => match res.events.iter().find_map(|e| match e {
            cassql_exec::ExecEvent::Error(x) => Some((x.number, x.message.clone())),
            _ => None,
        }) {
            Some(e) => e,
            None => panic!("esperava erro, veio {:?}", res.typed_rows),
        },
    }
}

#[test]
fn base64_unistr_substring_dateadd() {
    let tmp = TempDir::new("str");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();

    let r = eng
        .execute(
            "SELECT BASE64_ENCODE(CAST('abc' AS varbinary(10))), BASE64_ENCODE(0xA9), BASE64_ENCODE(0xCAFECAFE, 1), \
                    BASE64_DECODE('yv7K/g=='), BASE64_DECODE(BASE64_ENCODE(CAST('hello world' AS varbinary(20))))",
        )
        .unwrap();
    assert_eq!(
        r.typed_rows[0],
        vec![
            SqlValue::String("YWJj".into()),
            SqlValue::String("qQ==".into()),
            SqlValue::String("yv7K_g".into()),
            SqlValue::Bytes(vec![0xCA, 0xFE, 0xCA, 0xFE]),
            SqlValue::Bytes(b"hello world".to_vec()),
        ]
    );
    assert_eq!(r.typed_columns[0].sql_type, SqlType::VarChar { max: Some(8000) });
    assert_eq!(r.typed_columns[3].sql_type, SqlType::VarBinary { max: Some(8000) });
    assert_eq!(sql_err(eng.execute("SELECT BASE64_DECODE('qQ!!')")), (9803, "Invalid data for type \"Base64Decode\".".into()));

    let r = eng.execute("SELECT UNISTR(N'\\0041\\00e9'), UNISTR(N'ABC#00C0#0181#0187', '#'), UNISTR(N'Hello! \\+01F603')").unwrap();
    assert_eq!(r.rows[0], vec!["Aé", "ABCÀƁƇ", "Hello! 😃"]);
    assert_eq!(r.typed_columns[0].sql_type, SqlType::NVarChar { max: None });
    assert_eq!(sql_err(eng.execute("SELECT UNISTR(N'\\+1F603')")).0, 9841);

    let r = eng.execute("SELECT SUBSTRING('hello', 2), SUBSTRING('123abc', 4), SUBSTRING('123abc', 4, NULL), SUBSTRING('abcdef', 2, 3)").unwrap();
    assert_eq!(r.rows[0], vec!["ello", "abc", "NULL", "bcd"]);
    let r = eng.execute("SELECT SUBSTRING('abc', -9223372036854775808), SUBSTRING('abc', -9223372036854775807), SUBSTRING('abc', -5)").unwrap();
    assert_eq!(r.rows[0], vec!["abc", "abc", "abc"]);

    let r = eng.execute("SELECT UNISTR(N'C:\\\\Logs'), UNISTR(N'a##b#0041', '#')").unwrap();
    assert_eq!(r.rows[0], vec!["C:\\Logs", "a#bA"]);

    // TYPE_ID/TYPE_NAME coerentes com o próprio sys.types (inclui vector=255, text/ntext/image) e sysname=256.
    let r = eng
        .execute(
            "SELECT name, user_type_id FROM sys.types WHERE TYPE_ID(name) IS NULL OR TYPE_ID(name) <> user_type_id \
             OR TYPE_NAME(user_type_id) IS NULL OR TYPE_NAME(user_type_id) <> name",
        )
        .unwrap();
    assert!(r.rows.is_empty(), "{:?}", r.rows);
    let r = eng.execute("SELECT TYPE_ID('sysname'), TYPE_NAME(256), TYPE_ID('vector'), TYPE_NAME(255)").unwrap();
    assert_eq!(r.rows[0], vec!["256", "sysname", "255", "vector"]);
    // a linha `sysname` existe em sys.types (QA SMO r18: `TYPE_ID('sysname')` = 256 não achava linha nenhuma)
    let r = eng
        .execute("SELECT system_type_id, max_length, CAST(is_nullable AS INT) FROM sys.types WHERE user_type_id = TYPE_ID('sysname')")
        .unwrap();
    assert_eq!(r.rows, vec![vec!["231", "256", "0"]]);

    let r = eng.execute("SELECT DATEADD(second, 3000000000, CAST('2000-01-01' AS datetime2)), DATEADD(day, 1, '20240830')").unwrap();
    assert_eq!(r.rows[0][0], "2095-01-24 05:20:00");
    assert!(r.rows[0][1].starts_with("2024-08-31"), "{}", r.rows[0][1]);
    assert_eq!(
        sql_err(eng.execute("SELECT DATEADD(year, 2147483647, '20240731')")),
        (517, "Adding a value to a 'datetime' column caused an overflow.".into())
    );
    assert_eq!(sql_err(eng.execute("SELECT DATEADD(year, -2147483647, '20240731')")).0, 517);
    assert_eq!(sql_err(eng.execute("SELECT DATEADD(day, 3000000000, CAST('2000-01-01' AS datetime2))")).0, 517);
}

#[test]
fn fuzzy_tabela_wordpairs_da_documentacao() {
    let tmp = TempDir::new("fuzzy");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute(
        "CREATE TABLE WordPairs (WordID INT IDENTITY (1, 1) PRIMARY KEY, WordUK NVARCHAR (50), WordUS NVARCHAR (50))",
    )
    .unwrap();
    eng.execute(
        "INSERT INTO WordPairs (WordUK, WordUS) VALUES ('Colour', 'Color'), ('Flavour', 'Flavor'), ('Centre', 'Center'), \
         ('Theatre', 'Theater'), ('Organise', 'Organize'), ('Analyse', 'Analyze'), ('Catalogue', 'Catalog'), \
         ('Programme', 'Program'), ('Metre', 'Meter'), ('Honour', 'Honor'), ('Neighbour', 'Neighbor'), \
         ('Travelling', 'Traveling'), ('Grey', 'Gray'), ('Defence', 'Defense'), ('Practise', 'Practice'), \
         ('Practice', 'Practice'), ('Aluminium', 'Aluminum'), ('Cheque', 'Check')",
    )
    .unwrap();

    // Exemplo B: 17 pares com distância <= 2 (Cheque/Check = 3 fica de fora)
    let r = eng
        .execute("SELECT WordUK, EDIT_DISTANCE(WordUK, WordUS) AS Distance FROM WordPairs WHERE EDIT_DISTANCE(WordUK, WordUS) <= 2 ORDER BY Distance ASC, WordUK")
        .unwrap();
    assert_eq!(r.rows.len(), 17);
    assert_eq!(r.rows[0], vec!["Practice", "0"]);
    let dois: Vec<&str> = r.rows.iter().filter(|x| x[1] == "2").map(|x| x[0].as_str()).collect();
    assert_eq!(dois, vec!["Catalogue", "Centre", "Metre", "Programme", "Theatre"]);
    assert_eq!(r.typed_columns[1].sql_type, SqlType::Int);

    // Exemplo C: similaridade >= 75
    let r = eng
        .execute("SELECT WordUK, EDIT_DISTANCE_SIMILARITY(WordUK, WordUS) AS Similarity FROM WordPairs WHERE EDIT_DISTANCE_SIMILARITY(WordUK, WordUS) >= 75 ORDER BY Similarity DESC, WordUK")
        .unwrap();
    let got: Vec<(String, String)> = r.rows.iter().map(|x| (x[0].clone(), x[1].clone())).collect();
    let want = [
        ("Practice", "100"), ("Travelling", "90"), ("Aluminium", "89"), ("Neighbour", "89"), ("Organise", "88"),
        ("Practise", "88"), ("Analyse", "86"), ("Defence", "86"), ("Flavour", "86"), ("Colour", "83"), ("Honour", "83"),
        ("Catalogue", "78"), ("Programme", "78"), ("Grey", "75"),
    ];
    assert_eq!(got, want.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>());

    // Exemplo D: Jaro-Winkler <= .05 (12 linhas)
    let r = eng
        .execute("SELECT WordUK, JARO_WINKLER_DISTANCE(WordUK, WordUS) AS Distance FROM WordPairs WHERE JARO_WINKLER_DISTANCE(WordUK, WordUS) <= .05 ORDER BY Distance ASC, WordUK")
        .unwrap();
    let names: Vec<&str> = r.rows.iter().map(|x| x[0].as_str()).collect();
    assert_eq!(
        names,
        vec!["Practice", "Travelling", "Aluminium", "Neighbour", "Flavour", "Theatre", "Centre", "Colour", "Honour", "Catalogue", "Programme", "Metre"]
    );
    assert_eq!(r.typed_columns[1].sql_type, SqlType::Float { n: 53 });

    // Exemplo E: similaridade Jaro-Winkler > 90 (16 linhas)
    let r = eng
        .execute("SELECT WordUK, JARO_WINKLER_SIMILARITY(WordUK, WordUS) AS Similarity FROM WordPairs WHERE JARO_WINKLER_SIMILARITY(WordUK, WordUS) > 90 ORDER BY Similarity DESC, WordUK")
        .unwrap();
    assert_eq!(r.rows.len(), 16);
    assert_eq!(r.rows[1], vec!["Aluminium", "98"]);
    assert_eq!(r.rows[15], vec!["Defence", "94"]);

    // Exemplo F e páginas das funções
    let r = eng
        .execute(
            "SELECT EDIT_DISTANCE(T.s, T.t), JARO_WINKLER_DISTANCE(T.s, T.t), EDIT_DISTANCE_SIMILARITY(T.s, T.t), JARO_WINKLER_SIMILARITY(T.s, T.t) \
             FROM (VALUES ('Black', 'Red'), ('Colour', 'Yellow'), ('Microsoft', 'Msft'), ('Regex', 'Regex')) AS T(s, t)",
        )
        .unwrap();
    let ed: Vec<&str> = r.rows.iter().map(|x| x[0].as_str()).collect();
    assert_eq!(ed, vec!["5", "5", "5", "0"]);
    let eds: Vec<&str> = r.rows.iter().map(|x| x[2].as_str()).collect();
    assert_eq!(eds, vec!["0", "17", "44", "100"]);
    // O exemplo F mostra 55 e 50 (truncado: 55,56 e 50,83), mas a página da função e o exemplo E arredondam
    // (Colour/Color 97, Aluminium 98, Catalogue 96, Metre 95); seguimos o arredondamento.
    let jws: Vec<&str> = r.rows.iter().map(|x| x[3].as_str()).collect();
    assert_eq!(jws, vec!["0", "56", "51", "100"]);
    let jwd: Vec<&str> = r.rows.iter().map(|x| x[1].as_str()).collect();
    assert_eq!(jwd[0], "1");
    assert_eq!(jwd[3], "0");
    let r = eng.execute("SELECT EDIT_DISTANCE('Chocolate', 'Sweets', 2), EDIT_DISTANCE('a', 'b', NULL)").unwrap();
    assert_eq!(r.rows[0], vec!["3", "NULL"]);

    // Entrada (max) acima de 8000 caracteres: 8116; exatamente 8000 passa; maximum_distance corta.
    assert_eq!(
        sql_err(eng.execute("SELECT EDIT_DISTANCE('a', REPLICATE(CAST('x' AS varchar(max)), 8001))")),
        (8116, "Argument data type varchar(max) is invalid for argument 2 of edit_distance function.".into())
    );
    // o corte cedo é provado pelo resultado (1 = maximum_distance + 1), sem medir relógio: build de depuração em paralelo
    // com o resto do binário, ou CI carregado, tornava o teste instável
    let r = eng
        .execute("SELECT EDIT_DISTANCE(REPLICATE(CAST('x' AS varchar(max)), 8000), REPLICATE(CAST('y' AS varchar(max)), 8000), 0)")
        .unwrap();
    assert_eq!(r.rows[0], vec!["1"]);
}

#[test]
fn funcoes_de_vetor_sobre_coluna() {
    let tmp = TempDir::new("vec");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.vectors (ID INT PRIMARY KEY, v VECTOR(3) NOT NULL)").unwrap();
    eng.execute("INSERT INTO dbo.vectors (ID, v) VALUES (1, '[1, 2, 3]'), (2, '[2, 0.1, -42]')").unwrap();

    let r = eng
        .execute("SELECT VECTOR_NORM(v, 'norm2'), VECTOR_NORM(v, 'norm1'), VECTOR_NORM(v, 'norminf'), VECTORPROPERTY(v, 'Dimensions'), VECTORPROPERTY(v, 'BaseType') FROM dbo.vectors WHERE ID = 1")
        .unwrap();
    let row = &r.typed_rows[0];
    assert!((row[0].to_f64().unwrap() - 3.7416573867739413).abs() < 1e-12);
    assert_eq!((row[1].clone(), row[2].clone()), (SqlValue::F64(6.0), SqlValue::F64(3.0)));
    assert_eq!((row[3].clone(), row[4].clone()), (SqlValue::I32(3), SqlValue::String("float32".into())));
    let cols: Vec<SqlType> = r.typed_columns.iter().map(|c| c.sql_type.clone()).collect();
    assert_eq!(&cols[..4], &[SqlType::Float { n: 53 }, SqlType::Float { n: 53 }, SqlType::Float { n: 53 }, SqlType::Int]);

    let r = eng.execute("SELECT VECTOR_NORMALIZE(v, 'norm1'), VECTOR_NORMALIZE(v, 'norminf') FROM dbo.vectors WHERE ID = 1").unwrap();
    assert_eq!(r.typed_rows[0][0], SqlValue::Vector(vec![1.0 / 6.0, 2.0 / 6.0, 0.5]));
    assert_eq!(r.typed_rows[0][1], SqlValue::Vector(vec![1.0 / 3.0, 2.0 / 3.0, 1.0]));
    assert_eq!(r.typed_columns[0].sql_type, SqlType::Vector { dims: 3 });
    let r = eng.execute("SELECT VECTOR_NORM(VECTOR_NORMALIZE(v, 'norm2'), 'norm2') FROM dbo.vectors ORDER BY ID").unwrap();
    for row in &r.typed_rows {
        assert!((row[0].to_f64().unwrap() - 1.0).abs() < 1e-6);
    }
    let r = eng.execute("SELECT VECTORPROPERTY(t.v, 'dimensions') FROM dbo.vectors AS t").unwrap();
    assert_eq!(r.rows, vec![vec!["3"], vec!["3"]]);

    let (n, _) = sql_err(eng.execute("SELECT VECTOR_NORM(v, 'norm3') FROM dbo.vectors"));
    assert_eq!(n, 42210);
    let r = eng.execute("DECLARE @v VECTOR(3); SELECT VECTOR_NORMALIZE(@v, 'norm2'), VECTOR_NORM(@v, 'norm1')").unwrap();
    assert_eq!(r.rows[0], vec!["NULL", "NULL"]);
}

/// R15-D2: com texto no 1º argumento o tipo anunciado era o do texto (`varchar(5)`) e o valor um `vector`: o cliente
/// falhava a leitura e o `SELECT INTO` criava `varchar(10)` com 31 caracteres dentro.
#[test]
fn revisao_r15_d2_vector_normalize_de_texto() {
    let tmp = TempDir::new("vnt");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    let r = eng.execute("SELECT VECTOR_NORMALIZE('[3,4]', 'norm2')").unwrap();
    assert_eq!(r.typed_columns[0].sql_type, SqlType::Vector { dims: 2 });
    eng.execute("CREATE TABLE dbo.tc (c VARCHAR(10)); INSERT dbo.tc VALUES ('[3,4]')").unwrap();
    let r = eng.execute("SELECT VECTOR_NORMALIZE(c, 'norm2') FROM dbo.tc").unwrap();
    assert_eq!(r.typed_columns[0].sql_type, SqlType::Vector { dims: 2 });
}

/// R15-D2 (anterior à missão, corrigido a pedido do usuário): o `float` gravado voltava com o último bit diferente, porque o
/// `serde_json` sem `float_roundtrip` lê o número por um caminho rápido que erra em 1 ULP; `WHERE c = SQRT(14)` não achava a linha.
#[test]
fn float_gravado_volta_igual_no_ultimo_bit() {
    let tmp = TempDir::new("f64rt");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.fr (k INT, c FLOAT)").unwrap();
    let exprs = [
        "SQRT(CAST(14 AS FLOAT))",
        "SQRT(CAST(2 AS FLOAT))",
        "EXP(CAST(1 AS FLOAT))",
        "PI()",
        "CAST(1 AS FLOAT) / 3",
        "SIN(CAST(1 AS FLOAT))",
        "LOG(CAST(10 AS FLOAT))",
    ];
    for (k, expr) in exprs.iter().enumerate() {
        eng.execute(&format!("INSERT dbo.fr VALUES ({k}, {expr})")).unwrap();
        let r = eng.execute(&format!("SELECT COUNT(*) FROM dbo.fr WHERE k = {k} AND c = {expr}")).unwrap();
        assert_eq!(r.rows[0][0], "1", "{expr}");
    }
}
