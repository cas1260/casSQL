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
fn decimais_no_limite_da_precisao() {
    let tmp = TempDir::new("decimal38");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.rs12(a decimal(37,0), b decimal(8,7), c AS (a+b) PERSISTED, d AS (a-b), e AS (a*b))").unwrap();
    eng.execute("INSERT dbo.rs12(a,b) VALUES(100000000000000000000000000000000,0.1234567)").unwrap();
    let r = eng.execute("SELECT CAST(c AS varchar(60)), CAST(d AS varchar(60)), CAST(e AS varchar(60)) FROM dbo.rs12").unwrap();
    assert_eq!(r.rows, [["100000000000000000000000000000000.1", "99999999999999999999999999999999.9",
        "12345670000000000000000000000000.000000"]]);
    let r = eng.execute("SELECT name, precision, scale FROM sys.columns WHERE object_id=OBJECT_ID('dbo.rs12') ORDER BY column_id").unwrap();
    assert_eq!(r.rows, [["a", "37", "0"], ["b", "8", "7"], ["c", "38", "1"], ["d", "38", "1"], ["e", "38", "6"]]);

    eng.execute("CREATE TABLE dbo.rs13(a decimal(38,10), b decimal(38,2), c decimal(30,20), d decimal(20,18), \
                 s1 AS a+b, s2 AS a+c, s3 AS b-d, s4 AS c+d, m1 AS a*b, m2 AS c*d, m3 AS b*b, \
                 q1 AS a/b, q2 AS c/d, q3 AS b/d, r1 AS a%c, r2 AS b%d, \
                 u1 AS CASE WHEN a>0 THEN a ELSE c END, u2 AS COALESCE(b,d))").unwrap();
    let r = eng.execute("SELECT name, precision, scale FROM sys.columns WHERE object_id=OBJECT_ID('dbo.rs13') AND is_computed=1 ORDER BY column_id").unwrap();
    assert_eq!(r.rows, [
        ["s1", "38", "2"], ["s2", "38", "10"], ["s3", "38", "2"], ["s4", "31", "20"],
        ["m1", "38", "6"], ["m2", "38", "25"], ["m3", "38", "4"],
        ["q1", "38", "8"], ["q2", "38", "10"], ["q3", "38", "6"],
        ["r1", "30", "20"], ["r2", "20", "18"], ["u1", "38", "10"], ["u2", "38", "2"],
    ]);

    let soma = "SELECT 999999999999999999999999999999999999.99 + 0.001";
    let seed = cassql_core::det::DetSeed::fresh();
    assert_eq!(eng.execute(soma).unwrap().rows, [["999999999999999999999999999999999999.99"]]);
    assert_eq!(cassql_core::det::scope(seed, || eng.execute(soma)).unwrap().rows,
        [["1000000000000000000000000000000000000.0"]]);

    let resto = "SELECT 100000000000000000000000000000000 % 0.1234567";
    assert_eq!(eng.execute(resto).unwrap().rows, [["0.0023360"]]);
    assert_eq!(sql_err(cassql_core::det::scope(seed, || eng.execute(resto))).0, 8115);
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

#[test]
fn coluna_calculada_com_soundex_com_e_sem_persisted() {
    for (tag, persisted) in [("sdx", ""), ("sdxp", " PERSISTED")] {
        let tmp = TempDir::new(tag);
        let mut eng = Engine::open(tmp.0.clone()).unwrap();
        eng.execute(&format!("CREATE TABLE dbo.n (nome varchar(30), som AS SOUNDEX(nome){persisted})")).unwrap();
        eng.execute("INSERT dbo.n (nome) VALUES ('Robert')").unwrap();
        assert_eq!(eng.execute("SELECT som FROM dbo.n").unwrap().rows, [["R163"]], "{persisted}");
        eng.execute("UPDATE dbo.n SET nome = 'Smith'").unwrap();
        assert_eq!(eng.execute("SELECT som FROM dbo.n").unwrap().rows, [["S530"]], "{persisted}");
    }
}

#[test]
fn coluna_calculada_com_datetrunc_e_date_bucket() {
    let tmp = TempDir::new("dtc");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.t (d datetime2, dia AS DATETRUNC(day, d), quinzena AS DATE_BUCKET(week, 2, d))").unwrap();
    for (sql, esperado) in [
        ("INSERT dbo.t (d) VALUES ('2026-03-15T13:45:10')", ["2026-03-15 00:00:00", "2026-03-09 00:00:00"]),
        ("UPDATE dbo.t SET d = '2026-04-02T08:00:00'", ["2026-04-02 00:00:00", "2026-03-23 00:00:00"]),
    ] {
        eng.execute(sql).unwrap();
        assert_eq!(eng.execute("SELECT dia, quinzena FROM dbo.t").unwrap().rows, [esperado], "{sql}");
    }
}

#[test]
fn colunas_varchar_usam_a_colacao_utf8() {
    let tmp = TempDir::new("calculada_utf8");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE utf8m COLLATE Latin1_General_100_CI_AS_SC_UTF8; USE utf8m; \
        CREATE TABLE dbo.t (v varchar(20), c AS ('漢') PERSISTED, d AS (v + '漢')); \
        INSERT dbo.t (v) VALUES (N'é漢')").unwrap();
    assert_eq!(eng.execute("SELECT v, c, d FROM dbo.t").unwrap().rows, [["é漢", "漢", "é漢漢"]]);
    eng.execute("UPDATE dbo.t SET v = N'漢'").unwrap();
    assert_eq!(eng.execute("SELECT v, c, d FROM dbo.t").unwrap().rows, [["漢", "漢", "漢漢"]]);
}

#[test]
fn sufixo_utf8_preserva_texto_em_banco_e_coluna() {
    let tmp = TempDir::new("sufixo_utf8");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    for (i, collation) in ["Latin1_General_100_CI_AI_SC_UTF8", "Latin1_General_100_CS_AS_SC_UTF8",
        "Latin1_General_100_BIN2_UTF8", "Portuguese_100_CI_AS_SC_UTF8"].into_iter().enumerate() {
        eng.execute(&format!("USE master; CREATE TABLE dbo.t{i}(v varchar(3) COLLATE {collation}); \
            INSERT dbo.t{i} VALUES (N'漢')")).unwrap();
        assert_eq!(eng.execute(&format!("SELECT v FROM dbo.t{i}")).unwrap().rows, [["漢"]], "{collation}");
        eng.execute(&format!("CREATE DATABASE u{i} COLLATE {collation}; USE u{i}; \
            CREATE TABLE dbo.t (i int, v AS ('漢') PERSISTED); INSERT dbo.t (i) VALUES (1)")).unwrap();
        assert_eq!(eng.execute("DECLARE @v varchar(3); SET @v = N'漢'; SELECT v, @v, CAST(N'漢' AS varchar(3)) FROM dbo.t").unwrap().rows,
            [["漢", "漢", "漢"]], "{collation}");
    }
}

#[test]
fn conversao_para_varchar_em_expressoes_de_catalogo_e_raft() {
    let tmp = TempDir::new("conversao_catalogo");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE u COLLATE Latin1_General_100_CI_AS_SC_UTF8; USE u; \
        CREATE TABLE dbo.t(i int, v varchar(3) DEFAULT CAST(N'漢' AS varchar(3)), \
        c AS CONVERT(varchar(3), N'漢') PERSISTED, CHECK (CAST(i AS varchar(3)) = '1')); \
        CREATE INDEX ix ON dbo.t(i) WHERE v IS NOT NULL; \
        INSERT dbo.t(i) VALUES (1); ALTER TABLE dbo.t ADD d AS CAST(N'漢' AS varchar(3)) PERSISTED").unwrap();
    assert_eq!(eng.execute("SELECT v, c, d FROM dbo.t WHERE CAST(i AS varchar(3)) = '1'").unwrap().rows, [["漢", "漢", "漢"]]);
    assert_eq!(eng.execute("SELECT CAST(name AS varchar(8)) FROM sys.columns WHERE object_id = OBJECT_ID('dbo.t') ORDER BY column_id").unwrap().rows,
        [["i"], ["v"], ["c"], ["d"]]);

    use cassql_core::det::{self, DetSeed};
    let mut session = eng.new_session();
    session.current_db = "u".into();
    let sql = "INSERT dbo.t(i, v) VALUES (1, CAST(N'漢' AS varchar(3)))";
    let stmt = cassql_sql_parser::parse_sql(sql).unwrap().remove(0);
    for (esperado, count, version) in [("?", "1", None), ("漢", "2", Some(24))] {
        let mut apply = || cassql_exec::procedural::execute_raft_statement(&eng, &mut session, &stmt, Some(sql));
        det::scope(DetSeed::fresh(), || match version {
            Some(index) => det::raft_sql_v2_scope(index, apply),
            None => apply(),
        }).unwrap();
        assert_eq!(eng.execute(&format!("SELECT COUNT(*) FROM dbo.t WHERE v = N'{esperado}'")).unwrap().rows, [[count]]);
    }
}

#[test]
fn funcoes_de_tamanho_e_busca_em_colunas_calculadas_max_retornam_bigint() {
    let tmp = TempDir::new("calculada_max");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.t (v varchar(max), n nvarchar(max), \
        a AS LEN(v) + 2147483647 PERSISTED, b AS LEN(n) + 2147483647, \
        c AS DATALENGTH(v), d AS DATALENGTH(n) PERSISTED, e AS CHARINDEX('x', v), f AS PATINDEX(N'%x%', n), \
        g AS CHARINDEX(v, 'x'), h AS PATINDEX(v, 'x')); INSERT dbo.t (v, n) VALUES ('x', N'xx ')").unwrap();
    assert_eq!(eng.execute("SELECT a, b, c, d, e, f, g, h FROM dbo.t").unwrap().rows,
        [["2147483648", "2147483649", "1", "6", "1", "1", "1", "1"]]);
    assert_eq!(eng.execute("SELECT TYPE_NAME(user_type_id) FROM sys.columns WHERE object_id = OBJECT_ID('dbo.t') AND is_computed = 1 ORDER BY name").unwrap().rows,
        [["bigint"], ["bigint"], ["bigint"], ["bigint"], ["bigint"], ["bigint"], ["int"], ["int"]]);
}

#[test]
fn datetrunc_e_date_bucket_com_datetimeoffset() {
    let tmp = TempDir::new("dto");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    let entrada = "DECLARE @d datetimeoffset(2) = '2026-01-02T14:35:10.25+03:00', @e datetimeoffset(7) = '2026-01-02T01:10:00-05:30';";
    for (expr, esperado) in [
        ("DATETRUNC(year, @d)", "2026-01-01 00:00:00.0000000 +03:00"),
        ("DATETRUNC(month, @d)", "2026-01-01 00:00:00.0000000 +03:00"),
        ("DATETRUNC(week, @d)", "2025-12-28 00:00:00.0000000 +03:00"),
        ("DATETRUNC(day, @d)", "2026-01-02 00:00:00.0000000 +03:00"),
        ("DATETRUNC(hour, @d)", "2026-01-02 14:00:00.0000000 +03:00"),
        ("DATETRUNC(second, @d)", "2026-01-02 14:35:10.0000000 +03:00"),
        ("DATETRUNC(day, @e)", "2026-01-02 00:00:00.0000000 -05:30"),
        ("DATETRUNC(hour, @e)", "2026-01-02 01:00:00.0000000 -05:30"),
        ("DATE_BUCKET(day, 1, @d)", "2026-01-02 03:00:00.0000000 +03:00"),
        ("DATE_BUCKET(day, 2, @d)", "2026-01-02 03:00:00.0000000 +03:00"),
        ("DATE_BUCKET(week, 1, @d)", "2025-12-29 03:00:00.0000000 +03:00"),
        ("DATE_BUCKET(month, 1, @d)", "2026-01-01 03:00:00.0000000 +03:00"),
        ("DATE_BUCKET(year, 1, @d)", "2026-01-01 03:00:00.0000000 +03:00"),
        ("DATE_BUCKET(hour, 6, @d)", "2026-01-02 09:00:00.0000000 +03:00"),
        ("DATE_BUCKET(minute, 15, @d)", "2026-01-02 14:30:00.0000000 +03:00"),
        ("DATE_BUCKET(day, 1, @e)", "2026-01-01 18:30:00.0000000 -05:30"),
        ("DATE_BUCKET(hour, 6, @e)", "2026-01-02 00:30:00.0000000 -05:30"),
        ("DATE_BUCKET(day, 2, @d, CAST('2026-01-01T00:00:00+03:00' AS datetimeoffset(2)))", "2026-01-01 00:00:00.0000000 +03:00"),
    ] {
        let r = eng.execute(&format!("{entrada} SELECT {expr}")).unwrap();
        let SqlValue::DateTimeOffset(utc, off) = r.typed_rows[0][0] else {
            panic!("{expr}: esperava datetimeoffset, veio {:?}", r.typed_rows[0][0]);
        };
        assert_eq!(cassql_types::datetime::format_datetimeoffset(utc, off, Some(7)), esperado, "{expr}");
    }
}

#[test]
fn coluna_calculada_com_date_bucket_datetimeoffset_persisted() {
    let tmp = TempDir::new("dtop");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.t (d datetimeoffset(2), dia AS DATE_BUCKET(day, 1, d) PERSISTED)").unwrap();
    for (sql, esperado) in [
        ("INSERT dbo.t (d) VALUES ('2026-01-02T14:35:10.25+03:00')", "2026-01-02 03:00:00 +03:00"),
        ("UPDATE dbo.t SET d = '2026-01-02T01:10:00-05:30'", "2026-01-01 18:30:00 -05:30"),
    ] {
        eng.execute(sql).unwrap();
        let r = eng.execute("SELECT dia FROM dbo.t").unwrap();
        assert_eq!(r.typed_columns[0].sql_type, SqlType::DateTimeOffset { scale: 2 });
        assert_eq!(r.typed_rows[0][0].to_string_repr(), esperado, "{sql}");
    }
}

#[test]
fn sys_computed_columns_devolve_definicao_reutilizavel() {
    let tmp = TempDir::new("cmpcols");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.cv (id int, v varchar(9), a AS id * 2, b AS UPPER(v) PERSISTED)").unwrap();
    let r = eng.execute("SELECT name, column_id, is_persisted FROM sys.computed_columns ORDER BY column_id").unwrap();
    assert_eq!(r.rows, [["a", "3", "0"], ["b", "4", "1"]]);

    let definition = eng.execute("SELECT definition FROM sys.computed_columns WHERE name = 'a'").unwrap().rows[0][0].clone();
    eng.execute(&format!("CREATE TABLE dbo.cv2 (id int, v varchar(9), a AS {definition})")).unwrap();
    eng.execute("INSERT dbo.cv2 (id) VALUES (5)").unwrap();
    assert_eq!(eng.execute("SELECT a FROM dbo.cv2").unwrap().rows, [["10"]], "{definition}");
}

/// Tipos medidos no SQL Server 2025. O valor lido da coluna é o mesmo da expressão escrita direto no SELECT.
#[test]
fn coluna_calculada_tem_o_tipo_e_o_valor_da_expressao() {
    let casos = [
        ("preco * 2", "decimal"), ("id * 2", "int"), ("UPPER(v5)", "varchar"), ("CAST(id AS bigint)", "bigint"), ("-ti", "smallint"), ("~ti", "tinyint"),
        ("CASE WHEN id = 1 THEN 'Sim' ELSE 'Talvez' END", "varchar"), ("COALESCE(v2, v20)", "varchar"), ("IIF(id = 1, v2, n9)", "nvarchar"),
        ("CAST(id * 1000 AS char)", "char"), ("CAST(id * 1000 AS varchar)", "varchar"), ("0x01 + 0x0203", "varbinary"), ("SUBSTRING(b4, 1, 2)", "varbinary"),
        ("1 + LEAST(id, 2.5)", "decimal"), ("CEILING(preco)", "decimal"), ("ROUND(preco, 1)", "decimal"), ("ABS(ti)", "int"), ("STUFF(v5, 1, 1, n9)", "nvarchar"),
        ("DATEADD(day, 1, d3)", "datetime2"), ("DATETRUNC(day, d3)", "datetime2"), ("DATE_BUCKET(week, 2, d3)", "datetime2"), ("EOMONTH(d3)", "date"),
        ("dbo.metade(id)", "decimal"), ("id + NULL", "int"), ("LEN(v5)", "int"),
    ];
    let tmp = TempDir::new("calc_tipo");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TYPE dbo.valor FROM decimal(7,2)").unwrap();
    eng.execute("CREATE FUNCTION dbo.metade(@i int) RETURNS dbo.valor AS BEGIN RETURN @i / 2.0 END").unwrap();
    let base = "id int, preco decimal(9,3), ti tinyint, v2 varchar(2), v5 varchar(5), v20 varchar(20), n9 nvarchar(9), b4 binary(4), d3 datetime2(3)";
    for persisted in ["", " PERSISTED"] {
        for (i, (expr, tipo)) in casos.iter().enumerate() {
            if !persisted.is_empty() && expr.contains("dbo.") { continue; }
            let t = format!("dbo.c{i}_{}", persisted.len());
            eng.execute(&format!("CREATE TABLE {t} ({base}, c AS {expr}{persisted})")).unwrap();
            eng.execute(&format!("INSERT {t} (id, preco, ti, v5, v20, n9, b4, d3) VALUES (3, 9.876, 200, 'abcde', 'comprido', N'xyz', 0x01020304, '2026-01-02T03:04:05.678')")).unwrap();
            let lido = eng.execute(&format!("SELECT TYPE_NAME(user_type_id) FROM sys.columns WHERE object_id = OBJECT_ID('{t}') AND name = 'c'")).unwrap();
            assert_eq!(lido.rows, [[*tipo]], "{expr}{persisted}");
            for id in [3, 1] {
                eng.execute(&format!("UPDATE {t} SET id = {id}")).unwrap();
                let r = eng.execute(&format!("SELECT c, {expr} FROM {t}")).unwrap();
                // A expressão direta pode sair sem os zeros da escala: `2` no lugar de `2.0`.
                let [coluna, direto] = [0, 1].map(|i| {
                    let texto = r.rows[0][i].trim_end();
                    if *tipo == "decimal" && texto.contains('.') { texto.trim_end_matches('0').trim_end_matches('.') } else { texto }
                });
                assert_eq!(coluna, direto, "{expr}{persisted} id {id}");
            }
        }
    }
    // ALTER TABLE ADD, SELECT INTO e #temp usam o mesmo tipo.
    eng.execute("CREATE TABLE dbo.t (id int, v varchar(20)); INSERT dbo.t VALUES (1, 'Ana'); ALTER TABLE dbo.t ADD c AS id * 2.5, u AS UPPER(v) PERSISTED").unwrap();
    eng.execute("SELECT c, u INTO dbo.copia FROM dbo.t; CREATE INDEX ix ON dbo.t(u)").unwrap();
    for t in ["t", "copia"] {
        let r = eng.execute(&format!("SELECT TYPE_NAME(user_type_id) FROM sys.columns WHERE object_id = OBJECT_ID('dbo.{t}') AND name IN ('c', 'u') ORDER BY name")).unwrap();
        assert_eq!(r.rows, [["decimal"], ["varchar"]], "{t}");
    }
    assert_eq!(eng.execute("SELECT c FROM dbo.t WHERE u = 'ANA'").unwrap().rows, [["2.5"]]);
    let r = eng.execute("CREATE TABLE #t (id int, c AS id * 2); INSERT #t (id) VALUES (4); SELECT c FROM #t").unwrap();
    assert_eq!(r.rows, [["8"]]);
}

/// A dedução antiga cortava o valor guardado pela tabela Ledger ('Tal' no lugar de 'Talvez').
#[test]
fn coluna_calculada_em_ledger_nao_corta_o_valor() {
    let tmp = TempDir::new("calc_ledger");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE DATABASE loja; USE loja").unwrap();
    for (i, (expr, valor)) in [("CASE WHEN id = 1 THEN 'Sim' ELSE 'Talvez' END", "Talvez"), ("COALESCE(a, b)", "comprido"), ("CAST(id * 1000 AS char)", "3000"),
        ("1 + LEAST(id, 2.5)", "3.5"), ("-t", "-200")].into_iter().enumerate() {
        eng.execute(&format!("CREATE TABLE loja.dbo.l{i} (id int NOT NULL, a varchar(2), b varchar(20), t tinyint, c AS {expr}) WITH (LEDGER = ON)")).unwrap();
        eng.execute(&format!("INSERT loja.dbo.l{i} (id, b, t) VALUES (3, 'comprido', 200)")).unwrap();
        assert_eq!(eng.execute(&format!("SELECT c FROM loja.dbo.l{i}")).unwrap().rows[0][0].trim_end(), valor, "{expr}");
    }
}

/// Valores medidos no SQL Server 2025 (17.0.4025.3).
#[test]
fn divisao_de_decimal_com_inteiro_usa_a_precisao_do_tipo() {
    let tmp = TempDir::new("divisao_inteiro");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    eng.execute("CREATE TABLE dbo.t(d decimal(12,2), g decimal(38,10), h decimal(38,0), e decimal(5,4), ti tinyint, si smallint, i int, bi bigint); \
        INSERT dbo.t VALUES(1,1,1,1,3,3,3,3)").unwrap();
    let casos = [
        ("d/ti", "0.333333"), ("d/si", "0.33333333"), ("d/i", "0.3333333333333"), ("d/bi", "0.3333333333333333333333"),
        ("ti/d", "3.0000000000000"), ("si/d", "3.0000000000000"), ("i/d", "3.0000000000000"), ("bi/d", "3.0000000000000"),
        ("g/i", "0.3333333333"), ("g/bi", "0.3333333333"), ("i/g", "3.000000000000000000"), ("bi/g", "3.000000000"),
        ("h/i", "0.333333"), ("bi/h", "3.0000000000000000000"), ("e/i", "0.333333333333333"), ("i/e", "3.000000"),
        ("d/3", "0.333333"), ("d/300", "0.003333"), ("d/3000000000", "0.0000000003333"), ("d/-3", "-0.333333"), ("3/d", "3.0000000000000"),
        ("d/(1+2)", "0.3333333333333"), ("i/3.0", "1.000000"), ("3.0/i", "1.000000000000"), ("3.0/bi", "1.000000000000000000000"),
        ("2/3.0", "0.666666"), ("-2/3.0", "-0.666666"), ("2.0/3", "0.666666"), ("2/0.1234567", "16.20001182"), ("0.0/3", "0.000000"),
        ("CAST(2 AS decimal(12,2))/CAST(3 AS int)", "0.6666666666666"), ("CAST(2 AS int)/CAST(3 AS decimal(12,2))", "0.6666666666666"),
        ("CAST(2 AS bigint)/CAST(3 AS decimal(38,30))", "0.666666"), ("CAST(200 AS tinyint)/CAST(3 AS decimal(5,2))", "66.666666"),
        ("d/-i", "-0.3333333333333"), ("-d/i", "-0.3333333333333"), ("d/-ti", "-0.33333333"), ("d/ABS(ti)", "0.3333333333333"),
        ("d/~i", "-0.2500000000000"), ("d/i/i", "0.111111111111100000000000"), ("(d*2)/i", "0.6666666666666"), ("(d+1)/3", "0.666666"),
        ("i/(d*2)", "1.500000000000000"), ("2/(3.0*100)", "0.0066666"), ("i*1.0/i", "1.000000000000"), ("1.0*i/bi", "1.000000000000000000000"),
        ("d/NULLIF(i,0)", "0.3333333333333"), ("d/CASE WHEN i=3 THEN 3 ELSE 1 END", "0.3333333333333"), ("d/(SELECT i)", "0.3333333333333"),
        ("i/COALESCE(e,0)", "3.000000"), ("i/CASE WHEN i=3 THEN e ELSE 0 END", "3.000000"), ("i/IIF(i=3,e,i)", "3.000000000000000"),
        ("SUM(d)/COUNT(*)", "1.000000"), ("SUM(d)/3", "0.333333"), ("AVG(d)/MAX(i)", "0.333333"), ("MAX(d)/MAX(i)", "0.3333333333333"),
        ("COUNT(*)/SUM(d)", "1.00000000000000000000000000"), ("d/d", "1.000000000000000"), ("d/e", "1.00000000"), ("2.0/3.0", "0.666666"),
    ];
    for (expr, esperado) in casos {
        assert_eq!(eng.execute(&format!("SELECT {expr} FROM dbo.t")).unwrap().rows, [[esperado]], "{expr}");
    }
    let vars = "DECLARE @d decimal(12,2)=1, @g decimal(38,10)=1, @ti tinyint=3, @si smallint=3, @i int=3, @bi bigint=3;";
    for (expr, esperado) in [("@d/@ti", "0.333333"), ("@d/@si", "0.33333333"), ("@d/@i", "0.3333333333333"), ("@d/@bi", "0.3333333333333333333333"),
        ("@i/@d", "3.0000000000000"), ("@d/3", "0.333333"), ("3.0/@i", "1.000000000000"), ("@g/@i", "0.3333333333"), ("@i/@g", "3.000000000000000000")] {
        assert_eq!(eng.execute(&format!("{vars} SELECT {expr}")).unwrap().rows, [[esperado]], "{expr}");
    }
    let r = eng.execute("DECLARE @a decimal(38,20)=2, @b decimal(38,20)=2, @i int=3; SET @a/=@i; SELECT @b/=i FROM dbo.t; \
        UPDATE dbo.t SET g/=i; SELECT @a, @b, g FROM dbo.t").unwrap();
    assert_eq!(r.rows, [["0.66666666666666666666", "0.66666666666666666666", "0.3333333333"]]);
    eng.execute("CREATE FUNCTION dbo.f(@x decimal(12,2), @n int) RETURNS decimal(38,20) AS BEGIN RETURN @x/@n END").unwrap();
    eng.execute("CREATE PROCEDURE dbo.p @x decimal(12,2), @n int AS SELECT @x/@n").unwrap();
    assert_eq!(eng.execute("SELECT dbo.f(1, 3)").unwrap().rows, [["0.33333333333330000000"]]);
    assert_eq!(eng.execute("EXEC dbo.p 1, 3").unwrap().rows, [["0.3333333333333"]]);
    for (sql, numero) in [("SELECT CAST(2 AS decimal(5,2))/0", 8134), ("SELECT CAST(9999999999999999999999999999999999 AS decimal(38,0))/3", 8115)] {
        assert_eq!(sql_err(eng.execute(sql)).0, numero, "{sql}");
    }
    eng.execute("CREATE TABLE dbo.c(d decimal(12,2), i int, q AS d/i PERSISTED, r AS i/d, l AS d/3); INSERT dbo.c VALUES(2,3)").unwrap();
    assert_eq!(eng.execute("SELECT q, r, l FROM dbo.c").unwrap().rows, [["0.6666666666666", "1.5000000000000", "0.666666"]]);
    assert_eq!(eng.execute("SELECT precision, scale FROM sys.columns WHERE object_id = OBJECT_ID('dbo.c') AND is_computed = 1 ORDER BY column_id").unwrap().rows,
        [["23", "13"], ["25", "13"], ["16", "6"]]);
}

#[test]
fn divisao_replicada_mantem_o_valor_gravado_ate_a_024() {
    use cassql_core::det::{self, DetSeed};
    // Valores e tipos obtidos do código da 0.2.4, no formato antigo e no V2.
    let esperado = [
        ("0.22222233000000000000", "0.666667 0.666667", "sql_variant 0 0 sql_variant 0 0 sql_variant 0 0"),
        ("0.22222233333333300000", "0.6666670000000 0.6666670000000", "decimal 23 13 decimal 23 13 decimal 26 15"),
    ];
    let tmp = TempDir::new("divisao_raft");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    let mut session = eng.new_session();
    let aplica = |eng: &Engine, session: &mut cassql_exec::SessionState, version: Option<u64>, sql: &str| {
        let stmt = cassql_sql_parser::parse_sql(sql).unwrap().remove(0);
        let mut apply = || cassql_exec::procedural::execute_raft_statement(eng, session, &stmt, Some(sql));
        det::scope(DetSeed::fresh(), || match version {
            Some(index) => det::raft_sql_v2_scope(index, apply),
            None => apply(),
        }).unwrap();
    };
    for (n, version) in [None, Some(24)].into_iter().enumerate() {
        aplica(&eng, &mut session, version, &format!("CREATE TABLE dbo.o{n}(id int, d decimal(12,2), i int, e decimal(9,2), l AS d/3 PERSISTED, q AS d/i PERSISTED, z AS d/(0.5+i))"));
        aplica(&eng, &mut session, version, &format!("INSERT dbo.o{n}(id, d, i, e) VALUES (1, 2, 3, 7.12)"));
        aplica(&eng, &mut session, version, &format!("CREATE TABLE dbo.r{n}(k int, v decimal(38,20))"));
        for (k, expr) in ["d/i", "i/d", "d/3", "d/e", "(d*2+1)/i", "CAST(2 AS decimal(12,2))/CAST(3 AS int)", "2/3.0", "d/(SELECT MAX(i) FROM dbo.o#)",
            "d/COALESCE(i, 1)", "l/i"].into_iter().enumerate() {
            aplica(&eng, &mut session, version, &format!("INSERT dbo.r{n} SELECT {k}, {} FROM dbo.o{n}", expr.replace('#', &n.to_string())));
        }
        aplica(&eng, &mut session, version, &format!("INSERT dbo.r{n} SELECT 90, x/i FROM (SELECT d*2 x, i FROM dbo.o{n}) q"));
        aplica(&eng, &mut session, version, &format!("INSERT dbo.r{n} VALUES (91, 2)"));
        aplica(&eng, &mut session, version, &format!("UPDATE dbo.r{n} SET v /= 3 WHERE k = 91"));
        let valores: Vec<String> = eng.execute(&format!("SELECT v FROM dbo.r{n} ORDER BY k")).unwrap().rows.concat();
        assert_eq!(valores, ["0.66666700000000000000", "1.50000000000000000000", "0.66666700000000000000", "0.28089900000000000000",
            "1.66666700000000000000", "0.66666700000000000000", "0.66666700000000000000", "0.66666700000000000000", "0.66666700000000000000",
            esperado[n].0, "1.33333300000000000000", "0.66666666666666666667"], "{version:?}");
        let gravados = eng.execute(&format!("SELECT l, q FROM dbo.o{n}")).unwrap().rows.concat();
        let tipos = eng.execute(&format!("SELECT TYPE_NAME(user_type_id), precision, scale FROM sys.columns WHERE object_id = OBJECT_ID('dbo.o{n}') AND is_computed = 1 ORDER BY column_id")).unwrap().rows.concat();
        assert_eq!((gravados.join(" "), tipos.join(" ")), (esperado[n].1.to_string(), esperado[n].2.to_string()), "{version:?}");
    }
}

#[test]
fn atribuicao_de_variavel_segue_o_tipo_declarado() {
    let tmp = TempDir::new("atribuicao_tipo");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    for (sql, esperado) in [
        ("DECLARE @i int; SET @i = 7; SELECT @i", "7"),
        ("DECLARE @i int; SET @i = 7.9; SELECT @i", "7"),
        ("DECLARE @t tinyint; SET @t = 200; SET @t += 55; SELECT @t", "255"),
        ("DECLARE @b bigint; SET @b = 7; SET @b *= 3000000000; SELECT @b", "21000000000"),
        ("DECLARE @d decimal(5,2); SET @d = 7; SELECT @d", "7.00"),
        ("DECLARE @v varchar(2); SET @v = 'abc'; SELECT @v", "ab"),
        ("DECLARE @b varbinary(4); SET @b = 7; SELECT CONVERT(varchar(20), @b, 1)", "0x00000007"),
    ] {
        assert_eq!(eng.execute(sql).unwrap().rows, [[esperado]], "{sql}");
    }
    for (sql, numero) in [
        ("DECLARE @t tinyint; SET @t = 256", 220),
        ("DECLARE @i int; SET @i = GETDATE()", 257),
        ("DECLARE @b varbinary(4); SET @b = N'a'", 257),
        ("DECLARE @b binary(4); SELECT @b = N'a'", 257),
    ] {
        assert_eq!(sql_err(eng.execute(sql)).0, numero, "{sql}");
    }
    // O mesmo nome com outro tipo dentro da procedure não vale fora dela.
    eng.execute("CREATE PROCEDURE dbo.escopo @x tinyint AS BEGIN SET @x = 7; SELECT @x END").unwrap();
    let r = eng.execute("DECLARE @x int = 1; EXEC dbo.escopo 2; SET @x = 3000; SELECT @x").unwrap();
    assert_eq!(r.rows, [["3000"]]);
}

/// O SQL Server dá 240; aqui a consulta roda, e a coluna tem de comportar todos os níveis.
#[test]
fn cte_recursiva_comporta_o_valor_maior_que_a_ancora() {
    let tmp = TempDir::new("cte_tipo");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    for (ancora, passo, esperado) in [("CAST(9 AS decimal(1,0))+0", "x*999999999", "8999999991"), ("CAST(9 AS decimal(1,0))", "x*999999999", "8999999991"),
        ("CAST(9 AS decimal(20,0))", "CAST(x*2 AS decimal(20,0))", "18")] {
        let r = eng.execute(&format!("WITH c AS (SELECT {ancora} AS x, 1 AS n UNION ALL SELECT {passo}, n+1 FROM c WHERE n<2) SELECT x FROM c")).unwrap();
        assert_eq!(r.rows[1][0], esperado, "{ancora}");
        let SqlType::Decimal { precision, scale } = r.typed_columns[0].sql_type else { panic!("{:?}", r.typed_columns) };
        assert!(usize::from(precision - scale) >= esperado.len(), "{ancora}: decimal({precision},{scale})");
    }
}

/// Tipos e valores medidos no SQL Server 2025 (17.0.4025.3).
#[test]
fn coluna_calculada_de_consulta_leva_o_tipo_da_expressao() {
    let tmp = TempDir::new("tipo_coluna");
    let mut eng = Engine::open(tmp.0.clone()).unwrap();
    // Coluna calculada de tabela derivada, CTE, visão, VALUES e união leva o tipo da expressão.
    eng.execute("CREATE TABLE dbo.m(d decimal(12,2), i int, e decimal(9,2)); INSERT dbo.m VALUES(1234.56,7,7890.12)").unwrap();
    eng.execute("CREATE VIEW dbo.v AS SELECT d*2 AS x, i, e+1 AS y FROM dbo.m").unwrap();
    for (sql, esperado) in [
        ("SELECT x/i, i/x, x/y FROM (SELECT d*2 x, i, e+1 y FROM dbo.m) q", vec!["352.7314285714285", "0.002835018144116", "0.3128985492553"]),
        ("WITH c AS (SELECT d*2 x, i, e+1 y FROM dbo.m) SELECT x/i, x/y FROM c", vec!["352.7314285714285", "0.3128985492553"]),
        ("SELECT g/i FROM (SELECT CAST(d AS decimal(38,10)) g, i FROM dbo.m) q", vec!["176.3657142857"]),
        ("SELECT x/i, x/y FROM dbo.v", vec!["352.7314285714285", "0.3128985492553"]),
        ("SELECT t/n, m/n FROM (SELECT SUM(d) t, MAX(d) m, COUNT(*) n FROM dbo.m) q", vec!["1234.560000", "1234.5600000000000"]),
        ("SELECT x/i FROM (SELECT d*2 x, i FROM dbo.m UNION ALL SELECT 1, 1 WHERE 1=0) q", vec!["352.7314285714285"]),
        ("SELECT x/i FROM (VALUES(CAST(5 AS decimal(5,2)), CAST(3 AS int))) q(x, i)", vec!["1.6666666666666"]),
    ] {
        assert_eq!(eng.execute(sql).unwrap().rows, [esperado], "{sql}");
    }
    let r = eng.execute("SELECT d/i, i/d, d/3 FROM dbo.m").unwrap();
    let tipos: Vec<_> = r.typed_columns.iter().map(|c| c.sql_type.clone()).collect();
    assert_eq!(tipos, [(23, 13), (25, 13), (16, 6)].map(|(precision, scale)| SqlType::Decimal { precision, scale }));
}
