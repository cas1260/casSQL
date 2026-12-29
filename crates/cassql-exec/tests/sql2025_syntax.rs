//! Sintaxe e agregados do SQL Server 2025 (`||`, CURRENT_DATE, PRODUCT, JSON_OBJECTAGG, JSON_ARRAYAGG) por T-SQL real.
//! Exemplos e saídas das páginas do Microsoft Learn (view=sql-server-ver17).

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
    let dir = std::env::temp_dir().join(format!("cassql_sql2025_syntax_{}_{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn rows(eng: &mut Engine, sql: &str) -> Vec<Vec<String>> {
    eng.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows
}

fn erro(eng: &mut Engine, sql: &str) -> String {
    match eng.execute(sql) {
        Ok(r) => panic!("{sql}: esperava erro, veio {:?}", r.rows),
        Err(e) => e.to_string(),
    }
}

/// Número do erro SQL (o estruturado, não um trecho do texto: `contains("245")` casaria com `1245` no meio da mensagem).
fn num(eng: &mut Engine, sql: &str) -> i32 {
    match eng.execute(sql) {
        // erro que não interrompe o lote sai nos eventos, não em `Err`
        Ok(r) => r
            .events
            .iter()
            .find_map(|e| match e {
                cassql_exec::ExecEvent::Error(x) => Some(x.number),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{sql}: esperava erro, veio {:?}", r.rows)),
        Err(cassql_core::CasError::Sql { number, .. }) => number,
        Err(e) => panic!("{sql}: erro sem número SQL: {e:?}"),
    }
}

fn v(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

#[test]
fn concatenacao_com_pipes() {
    let dir = temp_dir("pipes");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    assert_eq!(rows(&mut eng, "SELECT 'SQL ' || 'Server'"), vec![v(&["SQL Server"])]);
    // NULL em qualquer lado = NULL, mesmo com CONCAT_NULL_YIELDS_NULL OFF (o `+` respeitaria a opção)
    assert_eq!(rows(&mut eng, "SELECT 'x' || NULL, NULL || 'x'"), vec![v(&["NULL", "NULL"])]);
    eng.execute("SET CONCAT_NULL_YIELDS_NULL OFF").unwrap();
    assert_eq!(rows(&mut eng, "SELECT 'x' || NULL"), vec![v(&["NULL"])]);
    eng.execute("SET CONCAT_NULL_YIELDS_NULL ON").unwrap();
    // cadeia, mistura com `+` no mesmo nível (esquerda para a direita), `|` continua OR bit a bit
    assert_eq!(rows(&mut eng, "SELECT 'a' || 'b' || 'c', 1 | 2, 'n=' || 5"), vec![v(&["abc", "3", "n=5"])]);
    assert_eq!(rows(&mut eng, "SELECT 'a' || 'b' WHERE 1 | 0 = 1"), vec![v(&["ab"])]);
    assert_eq!(rows(&mut eng, "SELECT 'Duffy' || ',' + SPACE(1) || SUBSTRING('Terri', 1, 1) || '.'"), vec![v(&["Duffy, T."])]);
    let e = erro(&mut eng, "SELECT 'total=' || 1 + 2");
    assert!(e.contains("245"), "{e}");
    let e = erro(&mut eng, "SELECT 1 || 2");
    assert!(e.contains("The data types int and int are incompatible in the concat operator."), "{e}");
    let e = erro(&mut eng, "SELECT 1 || 'a' || 0x4e");
    assert!(e.contains("The data types varchar and varbinary are incompatible in the concat operator."), "{e}");

    // binário || binário (exemplo da página), e com CONVERT para texto
    let r = eng
        .execute(
            "DECLARE @mybin1 VARBINARY(5), @mybin2 VARBINARY(5);
             SET @mybin1 = 0xFF;
             SET @mybin2 = 0xA5;
             SELECT @mybin1 || @mybin2",
        )
        .unwrap();
    assert_eq!(r.typed_rows, vec![vec![cassql_types::SqlValue::Bytes(vec![0xFF, 0xA5])]]);

    // exemplo B da página: CONVERT(VARCHAR(12), DueDate, 101)
    assert_eq!(
        rows(&mut eng, "SELECT 'The order is due on ' || CONVERT(VARCHAR(12), CAST('2007-04-23' AS datetime), 101)"),
        vec![v(&["The order is due on 04/23/2007"])]
    );
    // exemplo A da página, em tabela
    eng.execute("CREATE TABLE dbo.Person (FirstName NVARCHAR(50), LastName NVARCHAR(50))").unwrap();
    eng.execute("INSERT INTO dbo.Person VALUES (N'Terri', N'Duffy'), (N'Peter', N'Hamilton'), (N'Ken', N'Abel')").unwrap();
    assert_eq!(
        rows(&mut eng, "SELECT (LastName || ', ' || FirstName) AS Name FROM dbo.Person ORDER BY LastName ASC, FirstName ASC"),
        vec![v(&["Abel, Ken"]), v(&["Duffy, Terri"]), v(&["Hamilton, Peter"])]
    );
    // ponytail: exemplo D da página (corte em 8000 bytes de (@x || @z), LEN = 16000) não é reproduzido: o valor
    // não carrega o tipo declarado; fica como pendência.
    // Revisão de código: o lado que não é texto vira texto pela conversão implícita (a mesma do `CAST` sem estilo), não pelo
    // formato interno: `datetime || 'a'` dava `2025-07-29 20:33:00a` onde o SQL Server dá `Jul 29 2025  8:33PMa`.
    assert_eq!(
        rows(&mut eng, "DECLARE @d datetime = '2025-07-29 20:33:00'; SELECT @d || 'a', CAST(@d AS varchar(30)) + 'a'"),
        vec![v(&["Jul 29 2025  8:33PMa", "Jul 29 2025  8:33PMa"])]
    );
    assert_eq!(
        rows(&mut eng, "SELECT CAST(1e20 AS float) || 'a', CAST(CAST(1e20 AS float) AS varchar(30)) + 'a'"),
        vec![v(&["1e+20a", "1e+20a"])]
    );
    eng.execute("DECLARE @s varchar(40) = 'd='; SET @s ||= CAST('2025-07-29 20:33:00' AS datetime); SELECT @s").unwrap();
    assert_eq!(
        rows(&mut eng, "DECLARE @s varchar(40) = 'd='; SET @s ||= CAST('2025-07-29 20:33:00' AS datetime); SELECT @s"),
        vec![v(&["d=Jul 29 2025  8:33PM"])]
    );
    drop(eng);
}

#[test]
fn concat_atribuicao_composta() {
    let dir = temp_dir("concateq");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    // exemplos A e B da página do `||=`
    assert_eq!(rows(&mut eng, "DECLARE @v1 varchar(10) = 'a'\nSET @v1 ||= 'b';\nSELECT @v1"), vec![v(&["ab"])]);
    let r = eng.execute("DECLARE @v2 varbinary(10) = 0x1a;\nSET @v2 ||= 0x2b;\nselect @v2;").unwrap();
    assert_eq!(r.typed_rows, vec![vec![cassql_types::SqlValue::Bytes(vec![0x1A, 0x2B])]]);
    // NULL de qualquer lado = NULL mesmo com CONCAT_NULL_YIELDS_NULL OFF (o `+=` daria 'a')
    assert_eq!(
        rows(&mut eng, "SET CONCAT_NULL_YIELDS_NULL OFF; DECLARE @s varchar(10) = 'a'; SET @s ||= NULL; SELECT ISNULL(@s, 'nulo')"),
        vec![v(&["nulo"])]
    );
    eng.execute("SET CONCAT_NULL_YIELDS_NULL ON").unwrap();
    assert_eq!(rows(&mut eng, "DECLARE @s varchar(10) = 'n='; SET @s ||= 5; SELECT @s"), vec![v(&["n=5"])]);
    let e = erro(&mut eng, "DECLARE @b varbinary(10) = 0x1a; SET @b ||= 'x'");
    assert!(e.contains("402") && e.contains("varbinary and varchar"), "{e}");
    // `|=` continua OR bit a bit
    assert_eq!(rows(&mut eng, "DECLARE @i int = 1; SET @i |= 2; SELECT @i"), vec![v(&["3"])]);
    drop(eng);
}

#[test]
fn product_tipo_anunciado_e_valor_integro() {
    use cassql_types::{SqlType, SqlValue};
    let dir = temp_dir("prodtype");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE p (g INT, d DECIMAL(18,2), n NUMERIC(10,0), i INT, b BIGINT, f FLOAT, m MONEY)").unwrap();
    eng.execute(
        "INSERT p VALUES (1, 0.00, 1, 1, 1, 0.5, 1.5), (2, 1234567.89, 7, 3, 3, 2, 2), (2, 1000.00, 6, 4, 4, 3, 3)",
    )
    .unwrap();
    let r = eng
        .execute("SELECT g, PRODUCT(d) AS pd, PRODUCT(n), PRODUCT(i), PRODUCT(b), PRODUCT(f), PRODUCT(m) FROM p GROUP BY g ORDER BY g")
        .unwrap();
    let tipos: Vec<SqlType> = r.typed_columns.iter().map(|c| c.sql_type.clone()).collect();
    assert_eq!(
        tipos[1..],
        [
            SqlType::Decimal { precision: 38, scale: 6 },
            SqlType::Decimal { precision: 38, scale: 0 },
            SqlType::Int,
            SqlType::BigInt,
            SqlType::Float { n: 53 },
            SqlType::Money,
        ]
    );
    assert_eq!(r.rows[1][1], "1234567890.000000");
    assert_eq!(r.typed_rows[1][1], SqlValue::Decimal { value: 1_234_567_890_000_000, scale: 6 });
    assert_eq!(r.rows[0][1], "0.000000");
    assert_eq!(r.rows[1][2..6], v(&["42", "12", "12", "6"]));
    // OVER também anuncia o tipo da documentação
    let w = eng.execute("SELECT PRODUCT(d) OVER (PARTITION BY g) FROM p ORDER BY g").unwrap();
    assert_eq!(w.typed_columns[0].sql_type, SqlType::Decimal { precision: 38, scale: 6 });
    drop(eng);
}

/// Trava o comportamento ATUAL de `UPDATE ... SET c ||= ...` (a página só documenta `variable ||= expression`).
#[test]
fn update_set_coluna_concat_eq_comportamento_atual() {
    let dir = temp_dir("updconcat");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE u (id INT, c VARCHAR(5), n INT)").unwrap();
    eng.execute("INSERT u VALUES (1, 'ab', 7), (2, NULL, 8)").unwrap();
    eng.execute("UPDATE u SET c ||= 'cd' WHERE id = 1").unwrap();
    // NULL || 'q' = NULL
    eng.execute("UPDATE u SET c ||= 'q' WHERE id = 2").unwrap();
    assert_eq!(rows(&mut eng, "SELECT id, c FROM u ORDER BY id"), vec![v(&["1", "abcd"]), v(&["2", "NULL"])]);
    // respeita o tamanho da coluna: 2628, valor não muda
    let e = erro(&mut eng, "UPDATE u SET c ||= 'xyz' WHERE id = 1");
    assert!(e.contains("2628"), "{e}");
    assert_eq!(rows(&mut eng, "SELECT c FROM u WHERE id = 1"), vec![v(&["abcd"])]);
    // coluna int: int || int = 402
    let e = erro(&mut eng, "UPDATE u SET n ||= 1");
    assert!(e.contains("402") && e.contains("int and int"), "{e}");
    assert_eq!(rows(&mut eng, "SELECT n FROM u ORDER BY id"), vec![v(&["7"]), v(&["8"])]);
    drop(eng);
}

/// Colunas decimais calculadas: o tipo anunciado (COLMETADATA) precisa comportar TODAS as linhas; antes vinha
/// com a precisão mínima da 1ª linha e o encoder TDS cortava os valores maiores. A ida e volta pelo encoder real
/// está em crates/cassql-server/tests/sql2025_decimal_wire.rs (cassql-exec não depende de cassql-tds).
#[test]
fn decimal_calculado_tipo_comporta_todas_as_linhas() {
    use cassql_types::{SqlDecimal, SqlType, SqlValue};
    let dir = temp_dir("decwide");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE pw (g INT, d DECIMAL(18,2))").unwrap();
    eng.execute("INSERT pw VALUES (1, 0.01), (2, 1234567.89), (3, 1000.00), (4, 99999999.99), (5, 99999999990.00)").unwrap();
    let casos = [
        "SELECT o.g, (SELECT PRODUCT(i.d) FROM pw AS i WHERE i.g <= o.g) FROM pw AS o ORDER BY o.g",
        "SELECT g, PRODUCT(d) * 1 FROM pw GROUP BY g ORDER BY g",
        "SELECT g, d * 1000 FROM pw ORDER BY g",
        "SELECT g, SUM(d), AVG(d) FROM pw GROUP BY g ORDER BY g",
        "SELECT g, SUM(d) OVER (ORDER BY g) FROM pw ORDER BY g",
        "SELECT 0, CAST(0.5 AS decimal(3,1)) UNION ALL SELECT g, d FROM pw",
    ];
    for q in casos {
        let r = eng.execute(q).unwrap();
        for (ci, c) in r.typed_columns.iter().enumerate().skip(1) {
            let SqlType::Decimal { precision, scale } = c.sql_type else { panic!("{q}: {:?}", c.sql_type) };
            // `d * 1000` e a união têm o tipo da expressão, como no SQL Server; os agregados têm precisão 38.
            assert_eq!(precision, if q == casos[2] { 23 } else if q == casos[5] { 18 } else { 38 }, "{q}");
            for row in &r.typed_rows {
                if let SqlValue::Decimal { value, scale: s } = row[ci] {
                    // a mesma condição do encoder: o valor reescalado cabe na precisão anunciada
                    SqlDecimal::from_value_scale(value, s).unwrap().rescale(precision, scale).unwrap_or_else(|e| panic!("{q}: {e}"));
                }
            }
        }
    }
    assert_eq!(
        rows(&mut eng, casos[0]).into_iter().take(4).map(|r| r[1].clone()).collect::<Vec<_>>(),
        v(&["0.010000", "12345.678900", "12345678.900000", "1234567889876543.211000"])
    );
    assert_eq!(rows(&mut eng, casos[2])[4][1], "99999999990000.00");
    // SELECT ... INTO #t herda o tipo da expressão e o valor íntegro
    eng.execute("SELECT g, d * 1000 AS x INTO #t FROM pw").unwrap();
    let r = eng.execute("SELECT x FROM #t ORDER BY g").unwrap();
    assert!(matches!(r.typed_columns[0].sql_type, SqlType::Decimal { precision: 23, scale: 2 }), "{:?}", r.typed_columns);
    assert_eq!(r.rows[4][0], "99999999990000.00");
    // sem linhas: continua o tipo de fallback, sem erro
    let r = eng.execute("SELECT SUM(d) FROM pw WHERE 1 = 0").unwrap();
    assert_eq!(r.rows, vec![v(&["NULL"])]);
    drop(eng);
}

/// Revisão de código (query.rs e funções): tipo anunciado que não comportava o valor, conversão que perdia dado sem erro e
/// cursor que criava tabela.
#[test]
fn revisao_de_codigo_tipos_conversoes_e_cursor() {
    use cassql_types::{SqlDecimal, SqlType, SqlValue};
    let dir = temp_dir("revisao");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap_or_else(|e| panic!("{q}: {e}")).typed_columns[0].sql_type.clone();

    // `char(8000)` ∪ `nchar(1)`: `nchar` vai até 4000 caracteres; anunciava `nchar(8000)` e o encoder cortava em 4000
    let q = "SELECT x FROM (SELECT CAST(REPLICATE('x', 5000) + 'FIM' AS CHAR(8000)) AS x UNION ALL SELECT CAST(N'a' AS NCHAR(1))) q";
    assert_eq!(tipo(&mut eng, q), SqlType::NVarChar { max: None });
    assert_eq!(tipo(&mut eng, "SELECT CAST('a' AS CHAR(10)) UNION ALL SELECT CAST(N'b' AS NCHAR(3))"), SqlType::NChar { len: 10 });

    // `PRODUCT(money)` é `money`: fora da faixa dá 8115 (antes o encoder dava a volta e o cliente recebia outro número)
    eng.execute("CREATE TABLE tm (m MONEY)").unwrap();
    eng.execute("INSERT tm VALUES (10000000000), (10000000000)").unwrap();
    assert_eq!(num(&mut eng, "SELECT PRODUCT(m) FROM tm"), 8115);
    assert_eq!(num(&mut eng, "SELECT PRODUCT(m) OVER () FROM tm"), 8115);
    eng.execute("DELETE FROM tm").unwrap();
    eng.execute("INSERT tm VALUES (1.5), (2.25)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT PRODUCT(m) FROM tm"), vec![v(&["3.3750"])]);

    // decimal calculado com escala 38 numa linha e parte inteira em outra: a escala cai para os dígitos inteiros caberem
    // (antes `decimal(38,38)`: o encoder cortava `12345.6` e o `SELECT INTO` criava uma coluna que recusava os próprios dados)
    let cabe = |eng: &mut Engine, q: &str| {
        let r = eng.execute(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let SqlType::Decimal { precision, scale } = r.typed_columns[0].sql_type else { panic!("{q}: {:?}", r.typed_columns) };
        for row in &r.typed_rows {
            if let SqlValue::Decimal { value, scale: s } = row[0] {
                SqlDecimal::from_value_scale(value, s).unwrap().rescale(precision, scale).unwrap_or_else(|e| panic!("{q}: {e}"));
            }
        }
        (scale, r.typed_rows)
    };
    let (s, linhas) = cabe(&mut eng, "SELECT c FROM (VALUES (12345.6), (CAST(0.1 AS DECIMAL(38,38)))) v(c)");
    assert_eq!(s, 33);
    assert_eq!(linhas[1][0], SqlValue::Decimal { value: 10i128.pow(32), scale: 33 });
    assert_eq!(cabe(&mut eng, "SELECT CHOOSE(n, CAST(12345.6 AS DECIMAL(6,1)), CAST(0.1 AS DECIMAL(38,38))) FROM (VALUES (1), (2)) v(n)").0, 33);
    eng.execute("SELECT c INTO tdec FROM (VALUES (12345.6), (CAST(0.1 AS DECIMAL(38,38)))) v(c)").unwrap();
    eng.execute("UPDATE tdec SET c = c").unwrap();
    eng.execute("INSERT tdec VALUES (12345.6)").unwrap();
    // na união a escala segue a regra de tipos (`int` = 10 dígitos inteiros: `decimal(38,28)`), e não dá mais 8115 falso
    assert_eq!(cabe(&mut eng, "SELECT 12345.6 UNION ALL SELECT CAST(0.1 AS DECIMAL(38,38))").0, 33);
    assert_eq!(cabe(&mut eng, "SELECT 1 UNION ALL SELECT CAST(0.5 AS DECIMAL(38,38))").0, 28);
    assert_eq!(cabe(&mut eng, "SELECT 1 UNION ALL SELECT 2.5").0, 1);

    // INTO não é permitido na declaração de cursor (Learn: DECLARE CURSOR); o OPEN criava a tabela e o cursor ficava vazio
    eng.execute("CREATE TABLE cs (a INT)").unwrap();
    assert_eq!(num(&mut eng, "DECLARE c1 CURSOR FOR SELECT a INTO dbo.hc FROM cs UNION ALL SELECT 2"), 156);
    assert_eq!(num(&mut eng, "DECLARE c2 CURSOR FOR SELECT a INTO dbo.hc1 FROM cs"), 156);
    assert_eq!(rows(&mut eng, "SELECT OBJECT_ID('dbo.hc'), OBJECT_ID('dbo.hc1')"), vec![v(&["NULL", "NULL"])]);

    // fuzzy: `COLLATE` num argumento escolhe a collation da comparação (antes valia sempre a da sessão)
    assert_eq!(
        rows(&mut eng, "SELECT EDIT_DISTANCE('ABC' COLLATE Latin1_General_BIN2, 'abc'), EDIT_DISTANCE('ABC', 'abc'), JARO_WINKLER_SIMILARITY('ABC', 'abc' COLLATE Latin1_General_BIN2)"),
        vec![v(&["3", "0", "0"])]
    );

    // BASE64 de tipo desconhecido (variável) é `max`; antes `8000` e o encoder cortava o valor
    let q = "DECLARE @b varbinary(max) = CAST(REPLICATE(CAST('A' AS varchar(max)), 30000) AS varbinary(max)); SELECT BASE64_ENCODE(@b)";
    assert_eq!(tipo(&mut eng, q), SqlType::VarChar { max: None });
    assert_eq!(tipo(&mut eng, "DECLARE @s varchar(max) = 'qQ=='; SELECT BASE64_DECODE(@s)"), SqlType::VarBinary { max: None });
    assert_eq!(tipo(&mut eng, "SELECT BASE64_ENCODE(0xA9)"), SqlType::VarChar { max: Some(8000) });
    assert_eq!(tipo(&mut eng, "SELECT BASE64_DECODE('qQ==')"), SqlType::VarBinary { max: Some(8000) });
    eng.execute("CREATE TABLE b7 (b BINARY(7000))").unwrap();
    assert_eq!(tipo(&mut eng, "SELECT BASE64_ENCODE(b) FROM b7"), SqlType::VarChar { max: None });

    // DATEADD: literal fora da faixa de `datetime` é 242 antes da soma (antes passava se o resultado caísse dentro dela)
    assert_eq!(num(&mut eng, "SELECT DATEADD(day, 1, '1752-12-31')"), 242);
    assert_eq!(num(&mut eng, "SELECT DATEADD(day, 1, '0001-01-01')"), 242);
    assert_eq!(rows(&mut eng, "SELECT CONVERT(varchar(10), DATEADD(day, 1, '1753-01-01'), 120)"), vec![v(&["1753-01-02"])]);
    // `number` bigint máximo em mês: a soma dos meses estourava (pânico em depuração)
    assert_eq!(num(&mut eng, "SELECT DATEADD(month, 9223372036854775807, CAST('2024-01-01' AS date))"), 517);
    drop(eng);
}

/// Neo r14: escala do decimal em `VALUES` com inteiro na 1ª linha, união `nvarchar` acima de 4000, JSON agregado sem
/// reordenar as chaves e conflito de `COLLATE` nas funções fuzzy.
#[test]
fn revisao_neo_r14() {
    use cassql_types::{SqlDecimal, SqlType, SqlValue};
    let dir = temp_dir("neo_r14");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap_or_else(|e| panic!("{q}: {e}")).typed_columns[0].sql_type.clone();

    // `VALUES` com `int` na 1ª linha e decimal largo depois: a escala cede aos dígitos inteiros (antes `decimal(38,12)` com
    // um valor de 29 dígitos inteiros: o cliente abortava a leitura e o `SELECT INTO` criava uma coluna que recusava os dados)
    let q = "SELECT x FROM (VALUES (1), (12345678901234567890123456789.5), (0.123456789012)) v(x)";
    let r = eng.execute(q).unwrap();
    assert_eq!(r.typed_columns[0].sql_type, SqlType::Decimal { precision: 38, scale: 9 });
    for row in &r.typed_rows {
        if let SqlValue::Decimal { value, scale } = row[0] {
            SqlDecimal::from_value_scale(value, scale).unwrap().rescale(38, 9).unwrap_or_else(|e| panic!("{q}: {e}"));
        }
    }
    assert_eq!(r.rows[2][0], "0.123456789");
    eng.execute("SELECT x INTO t14 FROM (VALUES (1), (12345678901234567890123456789.5), (0.123456789012)) v(x)").unwrap();
    eng.execute("INSERT t14 SELECT x FROM t14").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM t14"), vec![v(&["6"])]);
    // o tipo `int` conta 10 dígitos inteiros, como a regra do SQL Server (`decimal(38,28)`)
    let q = "SELECT x FROM (VALUES (CAST(1 AS INT)), (CAST(0.5 AS DECIMAL(38,37)))) v(x)";
    assert_eq!(tipo(&mut eng, q), SqlType::Decimal { precision: 38, scale: 28 });
    eng.execute("SELECT x INTO t14b FROM (VALUES (CAST(1 AS INT)), (CAST(0.5 AS DECIMAL(38,37)))) v(x)").unwrap();
    eng.execute("INSERT t14b VALUES (100)").unwrap();

    // união de texto unicode acima de 4000 caracteres: `nvarchar(max)` (antes `nvarchar(5000)`, tipo que não existe)
    assert_eq!(tipo(&mut eng, "SELECT CAST(REPLICATE('a', 5000) AS CHAR(5000)) UNION ALL SELECT N'b'"), SqlType::NVarChar { max: None });
    assert_eq!(tipo(&mut eng, "SELECT CAST(N'a' AS NCHAR(3000)) UNION ALL SELECT CAST('b' AS VARCHAR(5000))"), SqlType::NVarChar { max: None });
    assert_eq!(tipo(&mut eng, "SELECT N'x' UNION ALL SELECT 'yyyyyyyy'"), SqlType::NVarChar { max: Some(8) });

    // JSON agregado embute o texto do JSON como veio (reserializar reordenava as chaves); `CAST(... AS JSON)` também é JSON
    assert_eq!(
        rows(&mut eng, "SELECT JSON_ARRAYAGG(JSON_OBJECT('n':x, 'b':1, 'a':2)) FROM (VALUES (1)) v(x)"),
        vec![v(&[r#"[{"n":1,"b":1,"a":2}]"#])]
    );
    assert_eq!(rows(&mut eng, r#"SELECT JSON_ARRAYAGG(CAST(N'{"z":0}' AS JSON)) FROM (VALUES (1)) v(x)"#), vec![v(&[r#"[{"z":0}]"#])]);

    // fuzzy: dois `COLLATE` explícitos diferentes dão 468 (conflito); iguais funcionam
    assert_eq!(num(&mut eng, "SELECT EDIT_DISTANCE('ABC' COLLATE Latin1_General_CS_AS, 'abc' COLLATE Latin1_General_CI_AS)"), 468);
    assert_eq!(rows(&mut eng, "SELECT EDIT_DISTANCE('ABC' COLLATE Latin1_General_BIN2, 'abc' COLLATE Latin1_General_BIN2)"), vec![v(&["3"])]);
    drop(eng);
}

/// Revisão R15-B: `JSON_*AGG` de decimal passava por f64 e perdia dígitos; `PRODUCT(money)` dentro de expressão saía decimal
/// sem o teto do `money`; `ISNULL(agregado decimal, 0)` com `bigint` e com subconsulta mantém a escala.
#[test]
fn revisao_r15_b() {
    use cassql_types::SqlType;
    let dir = temp_dir("r15b");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE t (d DECIMAL(38,30), p DECIMAL(18,2), m MONEY)").unwrap();
    eng.execute("INSERT t VALUES (1.123456789012345678901234567891, 1234567890123456.78, 10000000000), (NULL, NULL, 10000000000)").unwrap();
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();
    for q in ["SELECT ISNULL(SUM(d), 0) FROM t", "SELECT ISNULL(SUM(d), CAST(0 AS BIGINT)) FROM t", "SELECT ISNULL((SELECT SUM(d) FROM t), 0)"] {
        assert_eq!(rows(&mut eng, q), vec![v(&["1.123456789012345678901234567891"])], "{q}");
        assert!(matches!(tipo(&mut eng, q), SqlType::Decimal { precision: 38, scale: 30 }), "{q}");
    }
    assert_eq!(
        rows(&mut eng, "SELECT JSON_ARRAYAGG(p), JSON_OBJECTAGG('k':p) FROM t WHERE p IS NOT NULL"),
        vec![v(&["[1234567890123456.78]", r#"{"k":1234567890123456.78}"#])]
    );
    assert_eq!(rows(&mut eng, "SELECT JSON_ARRAYAGG(CAST(12345678901234567890123 AS DECIMAL(38,0)))"), vec![v(&["[12345678901234567890123]"])]);
    for q in ["SELECT PRODUCT(m) + 0 FROM t", "SELECT CAST(PRODUCT(m) AS VARCHAR(60)) FROM t", "SELECT PRODUCT(m) OVER () + 0 FROM t"] {
        assert_eq!(num(&mut eng, q), 8115, "{q}");
    }
    eng.execute("CREATE TABLE s (m MONEY)").unwrap();
    eng.execute("INSERT s VALUES (10), (20)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT PRODUCT(m) * 1 FROM s")[0][0].parse::<f64>().unwrap(), 200.0);
    drop(eng);
}

/// Neo r15: a escala do `ISNULL(agregado decimal, 0)` não cede ao `int` do 2º argumento; inteiro grande numa coluna de
/// decimal inferida pelas linhas cabe no tipo; o conflito de `COLLATE` compara o nome, não a regra.
#[test]
fn revisao_neo_r15() {
    use cassql_types::{SqlDecimal, SqlType, SqlValue};
    let dir = temp_dir("neo_r15");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    let escala_criada = |eng: &mut Engine, t: &str| rows(eng, &format!("SELECT precision, scale FROM sys.columns WHERE object_id = OBJECT_ID('{t}')"));

    // `ISNULL(SUM(d), 0)` com `d decimal(38,30)`: o tipo é o do 1º argumento; contar o `int` do `0` arredondava para (38,28)
    eng.execute("CREATE TABLE d30 (d DECIMAL(38,30))").unwrap();
    eng.execute("INSERT d30 VALUES (0.123456789012345678901234567890)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT ISNULL(SUM(d), 0) FROM d30"), vec![v(&["0.123456789012345678901234567890"])]);
    eng.execute("SELECT ISNULL(SUM(d), 0) AS s INTO t_isn FROM d30").unwrap();
    assert_eq!(escala_criada(&mut eng, "t_isn"), vec![v(&["38", "30"])]);
    // `VALUES` segue contando o tipo da linha inteira (`int` = 10 dígitos): continua `decimal(38,28)`
    let r = eng.execute("SELECT x FROM (VALUES (CAST(1 AS INT)), (CAST(0.5 AS DECIMAL(38,37)))) v(x)").unwrap();
    assert_eq!(r.typed_columns[0].sql_type, SqlType::Decimal { precision: 38, scale: 28 });

    // decimal na 1ª linha e inteiro grande depois: a escala cede aos 11 dígitos do inteiro (antes (38,30): o ODBC abortava a
    // leitura e o `SELECT INTO` criava uma coluna que dava 8115 ao copiar os próprios dados)
    let q = "SELECT x FROM (VALUES (0.123456789012345678901234567890), (12345678901)) v(x)";
    let r = eng.execute(q).unwrap();
    let SqlType::Decimal { precision, scale } = r.typed_columns[0].sql_type else { panic!("{:?}", r.typed_columns) };
    assert_eq!((precision, scale), (38, 27));
    for row in &r.typed_rows {
        let d = match row[0] {
            SqlValue::Decimal { value, scale } => SqlDecimal::from_value_scale(value, scale).unwrap(),
            SqlValue::I64(n) => SqlDecimal::from_i64(n),
            SqlValue::I32(n) => SqlDecimal::from_i64(i64::from(n)),
            ref o => panic!("{o:?}"),
        };
        d.rescale(precision, scale).unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    eng.execute("SELECT x INTO t_vi FROM (VALUES (0.123456789012345678901234567890), (12345678901)) v(x)").unwrap();
    eng.execute("INSERT t_vi SELECT x FROM t_vi").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM t_vi"), vec![v(&["4"])]);

    // `COLLATE` com nomes diferentes que caem na mesma regra aqui também é conflito para o SQL Server
    assert_eq!(
        num(&mut eng, "SELECT EDIT_DISTANCE('ABC' COLLATE SQL_Latin1_General_CP1_CI_AS, 'abc' COLLATE Latin1_General_CI_AS)"),
        468
    );
    assert_eq!(
        rows(&mut eng, "SELECT EDIT_DISTANCE('ABC' COLLATE latin1_general_ci_as, 'abc' COLLATE Latin1_General_CI_AS)"),
        vec![v(&["0"])]
    );
    drop(eng);
}

#[test]
fn json_agg_tipo_e_chave_nula() {
    use cassql_types::SqlType;
    let dir = temp_dir("jsontype");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    let r = eng
        .execute("SELECT JSON_ARRAYAGG(c1), JSON_OBJECTAGG(c1:c1) FROM (VALUES ('c'), ('b')) AS t(c1)")
        .unwrap();
    assert_eq!(r.typed_columns[0].sql_type, SqlType::NVarChar { max: None });
    assert_eq!(r.typed_columns[1].sql_type, SqlType::NVarChar { max: None });
    let e = erro(&mut eng, "SELECT JSON_OBJECTAGG(k:x) FROM (VALUES ('a', 1), (NULL, 2)) AS t(k, x)");
    assert!(e.contains("13611") && e.contains("JSON_OBJECTAGG key cannot be NULL."), "{e}");
    drop(eng);
}

#[test]
fn current_date() {
    let dir = temp_dir("curdate");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    let r = rows(
        &mut eng,
        "SELECT CASE WHEN CURRENT_DATE = CAST(GETDATE() AS date) THEN 1 ELSE 0 END, CURRENT_DATE, CONVERT(DATE, SYSDATETIME())",
    );
    assert_eq!(r[0][0], "1");
    assert_eq!(r[0][1], r[0][2]);
    assert_eq!(r[0][1].len(), 10, "{}", r[0][1]);
    let t = eng.execute("SELECT CURRENT_DATE").unwrap();
    assert!(matches!(t.typed_rows[0][0], cassql_types::SqlValue::Date(_)));
    drop(eng);
}

#[test]
fn product_agregado() {
    let dir = temp_dir("product");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    // exemplo B da página (OVER PARTITION BY)
    assert_eq!(
        rows(
            &mut eng,
            "SELECT finInstrument,
                    PRODUCT(1 + rateOfReturn) OVER (PARTITION BY finInstrument) AS CompoundedReturn
             FROM (VALUES (0.1626, 'instrumentA'),
                          (0.0483, 'instrumentB'),
                          (0.2689, 'instrumentC'),
                          (-0.1944, 'instrumentA'),
                          (0.2423, 'instrumentA')
             ) AS MyTable(rateOfReturn, finInstrument)
             ORDER BY finInstrument"
        ),
        vec![
            v(&["instrumentA", "1.163527"]),
            v(&["instrumentA", "1.163527"]),
            v(&["instrumentA", "1.163527"]),
            v(&["instrumentB", "1.048300"]),
            v(&["instrumentC", "1.268900"]),
        ]
    );
    eng.execute("CREATE TABLE dbo.t (g INT, i INT, b BIGINT, f FLOAT)").unwrap();
    eng.execute("INSERT INTO dbo.t VALUES (1, 2, 2, 0.5), (1, 3, 3, 4), (1, 3, NULL, NULL), (2, NULL, NULL, NULL)").unwrap();
    assert_eq!(
        rows(&mut eng, "SELECT g, PRODUCT(i), PRODUCT(DISTINCT i), PRODUCT(b), PRODUCT(f) FROM dbo.t GROUP BY g ORDER BY g"),
        vec![v(&["1", "18", "6", "6", "2"]), v(&["2", "NULL", "NULL", "NULL", "NULL"])]
    );
    // overflow int (tipo de retorno int) e bigint
    eng.execute("INSERT INTO dbo.t VALUES (3, 100000, 3037000500, NULL), (3, 100000, 3037000500, NULL)").unwrap();
    let e = erro(&mut eng, "SELECT PRODUCT(i) FROM dbo.t WHERE g = 3");
    assert!(e.contains("8115") && e.contains("int"), "{e}");
    let e = erro(&mut eng, "SELECT PRODUCT(b) FROM dbo.t WHERE g = 3");
    assert!(e.contains("8115") && e.contains("bigint"), "{e}");
    assert_eq!(rows(&mut eng, "SELECT PRODUCT(CAST(i AS bigint)) FROM dbo.t WHERE g = 3"), vec![v(&["10000000000"])]);
    // decimal escala 0 => decimal(38,0)
    assert_eq!(rows(&mut eng, "SELECT PRODUCT(x) FROM (VALUES (CAST(12 AS decimal(5,0))), (3)) AS v(x)"), vec![v(&["36"])]);
    drop(eng);
}

#[test]
fn json_objectagg_e_arrayagg() {
    let dir = temp_dir("jsonagg");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    // JSON_OBJECTAGG: exemplos A, B e D da página
    assert_eq!(rows(&mut eng, "SELECT JSON_OBJECTAGG('key':NULL)"), vec![v(&[r#"{"key":null}"#])]);
    assert_eq!(
        rows(&mut eng, "SELECT JSON_OBJECTAGG(c1:c2) FROM (VALUES('key1', 'c'), ('key2', 'b'), ('key3', 'a')) AS t(c1, c2)"),
        vec![v(&[r#"{"key1":"c","key2":"b","key3":"a"}"#])]
    );
    assert_eq!(rows(&mut eng, "SELECT JSON_OBJECTAGG('a':1 RETURNING JSON)"), vec![v(&[r#"{"a":1}"#])]);
    assert_eq!(
        rows(&mut eng, "SELECT JSON_OBJECTAGG(k:x ABSENT ON NULL), JSON_OBJECTAGG(k:x NULL ON NULL) FROM (VALUES ('a', 1), ('b', NULL)) AS t(k, x)"),
        vec![v(&[r#"{"a":1}"#, r#"{"a":1,"b":null}"#])]
    );
    // JSON_ARRAYAGG: exemplos 1, 2, 3 e 6 da página
    assert_eq!(rows(&mut eng, "SELECT JSON_ARRAYAGG(NULL)"), vec![v(&["[]"])]);
    assert_eq!(rows(&mut eng, "SELECT JSON_ARRAYAGG(c1) FROM (VALUES ('c'), ('b'), ('a')) AS t(c1)"), vec![v(&[r#"["c","b","a"]"#])]);
    assert_eq!(
        rows(&mut eng, "SELECT JSON_ARRAYAGG( c1 ORDER BY c1) FROM (VALUES ('c'), ('b'), ('a')) AS t(c1)"),
        vec![v(&[r#"["a","b","c"]"#])]
    );
    assert_eq!(rows(&mut eng, "SELECT JSON_ARRAYAGG(1 RETURNING JSON)"), vec![v(&["[1]"])]);
    assert_eq!(
        rows(&mut eng, "SELECT JSON_ARRAYAGG(x NULL ON NULL), JSON_ARRAYAGG(x ABSENT ON NULL), JSON_ARRAYAGG(x ORDER BY x DESC NULL ON NULL) FROM (VALUES (1), (NULL), (2)) AS t(x)"),
        vec![v(&["[1,null,2]", "[1,2]", "[2,1,null]"])]
    );
    // exemplos E / 5 (SUM + agregado JSON com GROUP BY GROUPING SETS); ORDER BY interno torna o array determinístico
    let sql = "WITH T AS (SELECT * FROM (VALUES (1, 'k1', 'a', 2), (1, 'k2', 'b', 3), (1, 'k3', 'b', 4), (2, 'j1', 'd', 7), (2, 'j2', 'd', 9)) AS b(id, name, type, amount))
               SELECT id, type, SUM(amount) AS total_amount, JSON_ARRAYAGG(amount ORDER BY amount) AS a, JSON_OBJECTAGG(name:amount) AS o
               FROM T GROUP BY GROUPING SETS((id), (type), (id, type), ())";
    let mut r = rows(&mut eng, sql);
    r.sort();
    let mut esperado = vec![
        v(&["1", "a", "2", "[2]", r#"{"k1":2}"#]),
        v(&["NULL", "a", "2", "[2]", r#"{"k1":2}"#]),
        v(&["1", "b", "7", "[3,4]", r#"{"k2":3,"k3":4}"#]),
        v(&["NULL", "b", "7", "[3,4]", r#"{"k2":3,"k3":4}"#]),
        v(&["2", "d", "16", "[7,9]", r#"{"j1":7,"j2":9}"#]),
        v(&["NULL", "d", "16", "[7,9]", r#"{"j1":7,"j2":9}"#]),
        v(&["NULL", "NULL", "25", "[2,3,4,7,9]", r#"{"k1":2,"k2":3,"k3":4,"j1":7,"j2":9}"#]),
        v(&["1", "NULL", "9", "[2,3,4]", r#"{"k1":2,"k2":3,"k3":4}"#]),
        v(&["2", "NULL", "16", "[7,9]", r#"{"j1":7,"j2":9}"#]),
    ];
    esperado.sort();
    assert_eq!(r, esperado);
    // Revisão de código: JSON aninhado entra como JSON, não como texto com aspas escapadas (`JSON_ARRAYAGG(JSON_OBJECT(..))`
    // dava `["{\"n\":1}","{\"n\":2}"]`); texto comum com cara de JSON continua sendo texto.
    assert_eq!(
        rows(&mut eng, "SELECT JSON_ARRAYAGG(JSON_OBJECT('n':x) ORDER BY x) FROM (VALUES (1), (2)) t(x)"),
        vec![v(&[r#"[{"n":1},{"n":2}]"#])]
    );
    assert_eq!(rows(&mut eng, "SELECT JSON_OBJECTAGG('k':JSON_ARRAY(x)) FROM (VALUES (1)) t(x)"), vec![v(&[r#"{"k":[1]}"#])]);
    assert_eq!(rows(&mut eng, "SELECT JSON_ARRAYAGG(s) FROM (VALUES ('{\"a\":1}')) t(s)"), vec![v(&[r#"["{\"a\":1}"]"#])]);
    // decimal mantém a escala do tipo (`1.50`, `100.00`, como o `FOR JSON`); data e bit seguem a serialização do `JSON_ARRAY`
    assert_eq!(
        rows(&mut eng, "SELECT JSON_ARRAYAGG(x), JSON_ARRAYAGG(d), JSON_ARRAYAGG(b) FROM (VALUES (1.50, CAST('2026-01-02' AS DATE), CAST(1 AS BIT))) t(x, d, b)"),
        vec![v(&["[1.50]", r#"["2026-01-02"]"#, "[true]"])]
    );
    assert_eq!(rows(&mut eng, "SELECT JSON_ARRAYAGG(CAST(100 AS DECIMAL(5,2)))"), vec![v(&["[100.00]"])]);
    // GROUP BY simples
    assert_eq!(
        rows(&mut eng, "SELECT g, JSON_ARRAYAGG(n ORDER BY n DESC) FROM (VALUES (1, 'x'), (1, 'y'), (2, 'z')) AS t(g, n) GROUP BY g ORDER BY g"),
        vec![v(&["1", r#"["y","x"]"#]), v(&["2", r#"["z"]"#])]
    );
    drop(eng);
}

/// Neo, rodada 3 (anterior à missão, igual na v0.1.1): `ISNULL(s, d)` com `s` decimal(5,3) devolvia o `d` cortado pelo
/// tipo do 1º argumento (`1234567890.12` chegava como `1912276.168`). O SQL Server converte o 2º argumento ao tipo do
/// 1º: arredonda à escala e dá erro 8115 se a parte inteira não couber.
#[test]
fn isnull_converte_ao_tipo_do_primeiro_argumento() {
    let dir = temp_dir("isnull_tipo");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE w (k INT, s DECIMAL(5,3), d DECIMAL(18,2))").unwrap();
    eng.execute("INSERT w VALUES (1, 1.111, 2.28), (2, NULL, 12.50), (3, NULL, 1234567890.12)").unwrap();
    assert_eq!(
        rows(&mut eng, "SELECT k, ISNULL(s, d) FROM w WHERE k < 3 ORDER BY k"),
        vec![v(&["1", "1.111"]), v(&["2", "12.500"])]
    );
    // escala do 1º argumento, com arredondamento (como a conversão decimal -> decimal do SQL Server)
    assert_eq!(rows(&mut eng, "SELECT ISNULL(s, 1.23456) FROM w WHERE k = 2"), vec![v(&["1.235"])]);
    // não cabe em decimal(5,3): 8115, nada é gravado por SELECT INTO
    assert_eq!(num(&mut eng, "SELECT k, ISNULL(s, d) FROM w ORDER BY k"), 8115);
    assert_eq!(num(&mut eng, "SELECT k, ISNULL(s, d) AS x INTO t2 FROM w"), 8115);
    assert_eq!(num(&mut eng, "SELECT * FROM t2"), 208);
    // coluna decimal(18,2) não muda: o 2º argumento cabe
    assert_eq!(rows(&mut eng, "SELECT ISNULL(d, 0) FROM w WHERE k = 3"), vec![v(&["1234567890.12"])]);
    // money: o 2º argumento vira money (4 casas) e estoura em 8115 acima de 922337203685477.5807
    eng.execute("CREATE TABLE mm (k INT, m MONEY, d DECIMAL(20,2))").unwrap();
    eng.execute("INSERT mm VALUES (1, NULL, 2.5), (2, NULL, 9999999999999999.00)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT ISNULL(m, d) FROM mm WHERE k = 1"), vec![v(&["2.5000"])]);
    assert_eq!(num(&mut eng, "SELECT ISNULL(m, d) FROM mm"), 8115);
    drop(eng);
}

/// Descoberto ao verificar o achado do Neo (anterior à missão, igual na v0.1.1): `ISNULL(<tipo desconhecido>, 0)`
/// recebia o tipo `int` do `0` e o encoder TDS cortava a fração (`17.75` chegava como `17`) ou os bytes altos de um
/// bigint (`3000000005` chegava como `-1294967291`).
#[test]
fn isnull_de_agregado_com_zero_nao_trunca() {
    use cassql_types::SqlType;
    let dir = temp_dir("isnull_agregado");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE t (k INT, g INT, d DECIMAL(18,2), b BIGINT, f FLOAT)").unwrap();
    eng.execute("INSERT t VALUES (1, 1, 10.50, 3000000000, 1.5), (2, 1, NULL, NULL, NULL), (3, 2, 7.25, 5, 2.5), (4, 3, NULL, NULL, NULL)").unwrap();
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();
    assert_eq!(rows(&mut eng, "SELECT ISNULL(SUM(d), 0) FROM t"), vec![v(&["17.75"])]);
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(SUM(d), 0) FROM t"), SqlType::Decimal { precision: 38, scale: 2 }));
    // a 1ª linha (grupo 1) e a última (grupo 3, sem valor) cobrem decimal e o 0 do ISNULL no mesmo conjunto
    let r = rows(&mut eng, "SELECT g, ISNULL(SUM(d), 0) FROM t GROUP BY g ORDER BY g");
    assert_eq!(r[0], v(&["1", "10.50"]));
    assert_eq!(r[1], v(&["2", "7.25"]));
    assert!(matches!(
        tipo(&mut eng, "SELECT g, ISNULL(SUM(d), 0) FROM t GROUP BY g ORDER BY g"),
        SqlType::Decimal { precision: 38, scale: 2 }
    ));
    assert_eq!(rows(&mut eng, "SELECT ISNULL(SUM(b), 0) FROM t"), vec![v(&["3000000005"])]);
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(SUM(b), 0) FROM t"), SqlType::BigInt));
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(SUM(f), 0) FROM t"), SqlType::Float { .. }));
    assert_eq!(rows(&mut eng, "DECLARE @v DECIMAL(10,2) = 5.5; SELECT ISNULL(@v, 0)"), vec![v(&["5.50"])]);
    assert_eq!(rows(&mut eng, "SELECT ISNULL((SELECT SUM(d) FROM t), 0)"), vec![v(&["17.75"])]);
    // `VALUES (1), (2.5)`: o tipo vinha da 1ª linha (int) e o 2,5 chegava como 2
    assert_eq!(rows(&mut eng, "SELECT x FROM (VALUES (1), (2.5)) AS v(x)")[1], v(&["2.5"]));
    assert!(matches!(tipo(&mut eng, "SELECT x FROM (VALUES (1), (2.5)) AS v(x)"), SqlType::Decimal { precision: 2, scale: 1 }));
    assert_eq!(rows(&mut eng, "SELECT x FROM (VALUES (1), (3000000000)) AS v(x)"), vec![v(&["1"]), v(&["3000000000"])]);
    assert!(matches!(tipo(&mut eng, "SELECT x FROM (VALUES (1), (3000000000)) AS v(x)"), SqlType::BigInt));
    // sem nenhum decimal nas linhas o tipo segue int (como antes): só inteiros, nada a promover
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(SUM(d), 0) FROM t WHERE k = 2"), SqlType::Int));
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(SUM(k), 0) FROM t"), SqlType::Int));
    drop(eng);
}

/// Neo, rodada 4 (anterior à missão, igual na v0.1.1): texto ou data no lugar de número virava `0` sem erro, e
/// `SELECT INTO` gravava esse `0`. `ISNULL(MAX(nv), 0)` anunciava `int` (o tipo do `0`); `VALUES (1), ('abc')`, `CASE`,
/// `COALESCE`, `IIF` e `ISNULL(n, 'abc')` escreviam `0` onde o SQL Server dá o erro 245.
#[test]
fn texto_no_lugar_de_numero_nao_vira_zero() {
    use cassql_types::SqlType;
    let dir = temp_dir("texto_zero");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE r (k INT, nv NVARCHAR(20), dt DATE, n INT, d DECIMAL(5,3))").unwrap();
    eng.execute("INSERT r VALUES (1, N'abc', '2026-01-01', 5, NULL), (2, NULL, NULL, NULL, NULL)").unwrap();
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();
    // 1. ISNULL com 1º argumento de tipo desconhecido (agregado): vale o tipo do 1º, não o do `0` nem o de `N''`
    assert_eq!(rows(&mut eng, "SELECT ISNULL(MAX(nv), 0) FROM r"), vec![v(&["abc"])]);
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(MAX(nv), 0) FROM r"), SqlType::NVarChar { .. }));
    assert_eq!(rows(&mut eng, "SELECT ISNULL(MAX(nv), N'') FROM r"), vec![v(&["abc"])]);
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(MAX(nv), N'') FROM r"), SqlType::NVarChar { max: Some(4000) }));
    eng.execute("SELECT ISNULL(MAX(nv), 0) AS a INTO t_txt FROM r").unwrap();
    assert_eq!(rows(&mut eng, "SELECT a FROM t_txt"), vec![v(&["abc"])]);
    assert_eq!(rows(&mut eng, "SELECT ISNULL(MAX(dt), 0) FROM r"), vec![v(&["2026-01-01"])]);
    assert!(matches!(tipo(&mut eng, "SELECT ISNULL(MAX(dt), 0) FROM r"), SqlType::Date));
    // 2. número misturado com texto que não converte: 245 (VALUES, CASE, COALESCE, IIF, ISNULL de coluna int)
    for q in [
        "SELECT * FROM (VALUES (1), ('abc')) AS v(x)",
        "SELECT * FROM (VALUES (1, 'x'), (N'abc', 'y')) AS v(x, y)",
        "SELECT k, CASE WHEN k = 1 THEN 1 ELSE 'abc' END FROM r",
        "SELECT k, COALESCE(n, 'abc') FROM r",
        "SELECT k, IIF(k = 1, 1, 'abc') FROM r",
        "SELECT k, ISNULL(n, 'abc') FROM r",
        "SELECT k, ISNULL(n, 'abc') AS x INTO t_err FROM r",
    ] {
        assert_eq!(num(&mut eng, q), 245, "{q}");
    }
    assert_eq!(num(&mut eng, "SELECT * FROM t_err"), 208);
    // texto que converte vira o número
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(n, '7') FROM r ORDER BY k"), vec![v(&["1", "5"]), v(&["2", "7"])]);
    assert_eq!(rows(&mut eng, "SELECT * FROM (VALUES (1), ('2')) AS v(x)"), vec![v(&["1"]), v(&["2"])]);
    // 3. ISNULL(decimal, texto): converte ao tipo do 1º (12.500) ou dá 8114, nunca 0
    assert_eq!(rows(&mut eng, "SELECT ISNULL(d, '12.5') FROM r WHERE k = 1"), vec![v(&["12.500"])]);
    assert_eq!(num(&mut eng, "SELECT ISNULL(d, 'texto') FROM r"), 8114);
    assert_eq!(num(&mut eng, "SELECT ISNULL(CAST(NULL AS DECIMAL(5,3)), 'texto')"), 8114);
    // Neo, rodada 6: texto VÁLIDO em coluna de data, hora, GUID ou bit. Antes o encoder TDS escrevia o valor padrão
    // (`1970-01-01`, `00:00`, GUID zero, `False`) sem erro e `SELECT INTO` gravava esse valor; `ISNULL(DataFim,
    // '9999-12-31')` é um idioma comum.
    eng.execute("CREATE TABLE tempo (k INT, sd DATE, dt DATETIME, d2 DATETIME2, sdt SMALLDATETIME, tm TIME, so DATETIMEOFFSET, g UNIQUEIDENTIFIER, bt BIT)").unwrap();
    eng.execute("INSERT tempo (k) VALUES (1)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT ISNULL(sd, '1900-01-01') FROM tempo"), vec![v(&["1900-01-01"])]);
    assert_eq!(rows(&mut eng, "SELECT ISNULL(sd, '9999-12-31') FROM tempo"), vec![v(&["9999-12-31"])]);
    assert_eq!(rows(&mut eng, "SELECT COALESCE(sd, '2026-05-05') FROM tempo"), vec![v(&["2026-05-05"])]);
    assert_eq!(rows(&mut eng, "SELECT ISNULL(dt, '2026-03-01 08:30') FROM tempo"), vec![v(&["2026-03-01 08:30:00"])]);
    let primeira = |eng: &mut Engine, q: &str| rows(eng, q).remove(0).remove(0);
    assert!(primeira(&mut eng, "SELECT ISNULL(d2, '2026-03-01') FROM tempo").starts_with("2026-03-01 00:00:00"));
    assert_eq!(rows(&mut eng, "SELECT ISNULL(sdt, '2026-03-01 08:30') FROM tempo"), vec![v(&["2026-03-01 08:30:00"])]);
    assert!(primeira(&mut eng, "SELECT ISNULL(tm, '08:30') FROM tempo").starts_with("08:30:00"));
    assert_eq!(
        rows(&mut eng, "SELECT ISNULL(g, '00000000-0000-0000-0000-000000000001') FROM tempo"),
        vec![v(&["00000000-0000-0000-0000-000000000001"])]
    );
    assert_eq!(rows(&mut eng, "SELECT ISNULL(bt, 'true') FROM tempo"), vec![v(&["1"])]);
    assert_eq!(rows(&mut eng, "SELECT CASE WHEN sd IS NULL THEN '1900-01-01' ELSE sd END FROM tempo"), vec![v(&["1900-01-01"])]);
    assert_eq!(rows(&mut eng, "SELECT * FROM (VALUES (CAST('2026-01-01' AS DATE)), ('2026-05-05')) AS v(x)"), vec![v(&["2026-01-01"]), v(&["2026-05-05"])]);
    // `''` em data/hora vira o valor zero do tipo (1900-01-01), como o SQL Server; em GUID segue sendo 8169
    assert_eq!(rows(&mut eng, "SELECT ISNULL(sd, '') FROM tempo"), vec![v(&["1900-01-01"])]);
    assert_eq!(rows(&mut eng, "SELECT ISNULL(dt, '') FROM tempo"), vec![v(&["1900-01-01 00:00:00"])]);
    assert_eq!(num(&mut eng, "SELECT ISNULL(g, '') FROM tempo"), 8169);
    // texto inválido: 241 (data/hora), 8169 (GUID), 245 (bit), nada gravado por SELECT INTO
    assert_eq!(num(&mut eng, "SELECT ISNULL(sd, 'abc') FROM tempo"), 241);
    assert_eq!(num(&mut eng, "SELECT ISNULL(tm, 'abc') FROM tempo"), 241);
    assert_eq!(num(&mut eng, "SELECT ISNULL(g, 'abc') FROM tempo"), 8169);
    assert_eq!(num(&mut eng, "SELECT ISNULL(bt, 'abc') FROM tempo"), 245);
    assert_eq!(num(&mut eng, "SELECT ISNULL(sd, 'abc') AS a INTO t_data_err FROM tempo"), 241);
    assert_eq!(num(&mut eng, "SELECT * FROM t_data_err"), 208);
    // `SELECT INTO` grava o valor certo
    eng.execute("SELECT ISNULL(sd, '1900-01-01') AS a INTO t_data FROM tempo").unwrap();
    assert_eq!(rows(&mut eng, "SELECT a FROM t_data"), vec![v(&["1900-01-01"])]);
    // o que já estava certo segue: a coluna preenchida e o valor de tipo data
    eng.execute("INSERT tempo (k, sd) VALUES (2, '2026-01-01')").unwrap();
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(sd, '1900-01-01') FROM tempo ORDER BY k"), vec![v(&["1", "1900-01-01"]), v(&["2", "2026-01-01"])]);
    // Neo, rodada 5: inteiro estreito no 1º argumento. O 2º é convertido ao tipo do 1º; antes o encoder TDS cortava os
    // bytes altos (`ISNULL(t, 300)` = 44, `ISNULL(i, 3000000000)` = -1294967296) e `SELECT INTO` gravava o valor cortado.
    eng.execute("CREATE TABLE inteiros (k INT, t TINYINT, sm SMALLINT, i INT, b BIGINT, bt BIT)").unwrap();
    eng.execute("INSERT inteiros VALUES (1, 7, 7, 7, 7, 1), (2, NULL, NULL, NULL, NULL, NULL)").unwrap();
    for (q, n) in [
        ("SELECT ISNULL(t, 300) FROM inteiros", 220),
        ("SELECT ISNULL(t, -1) FROM inteiros", 220),
        ("SELECT ISNULL(sm, 100000) FROM inteiros", 220),
        ("SELECT ISNULL(i, 3000000000) FROM inteiros", 8115),
        ("SELECT ISNULL(sm, 100000) AS a INTO t_int_err FROM inteiros", 220),
    ] {
        assert_eq!(num(&mut eng, q), n, "{q}");
    }
    assert_eq!(num(&mut eng, "SELECT * FROM t_int_err"), 208);
    // o que já funcionava segue: cabe, trunca a fração como o SQL Server, bit aceita qualquer inteiro, bigint
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(t, 255) FROM inteiros ORDER BY k"), vec![v(&["1", "7"]), v(&["2", "255"])]);
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(i, 2.7) FROM inteiros ORDER BY k"), vec![v(&["1", "7"]), v(&["2", "2"])]);
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(b, 3000000000) FROM inteiros ORDER BY k"), vec![v(&["1", "7"]), v(&["2", "3000000000"])]);
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(i, 2147483647) FROM inteiros ORDER BY k"), vec![v(&["1", "7"]), v(&["2", "2147483647"])]);
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(bt, 5) FROM inteiros ORDER BY k"), vec![v(&["1", "1"]), v(&["2", "1"])]);
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(sm, '300') FROM inteiros ORDER BY k"), vec![v(&["1", "7"]), v(&["2", "300"])]);
    // money: `''` vira 0.00 (como o SQL Server; em decimal é 8114); `ISNULL(money, '')` não pode virar erro
    assert_eq!(rows(&mut eng, "SELECT CAST('' AS MONEY), CAST(' ' AS SMALLMONEY)"), vec![v(&["0.0000", "0.0000"])]);
    assert_eq!(rows(&mut eng, "SELECT ISNULL(CAST(NULL AS MONEY), '')"), vec![v(&["0.0000"])]);
    assert_eq!(num(&mut eng, "SELECT CAST('abc' AS MONEY)"), 8114);
    assert_eq!(num(&mut eng, "SELECT CAST('' AS DECIMAL(5,3))"), 8114);
    // o que já estava certo segue: coluna de texto, número em número, NULL
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(nv, 0) FROM r ORDER BY k"), vec![v(&["1", "abc"]), v(&["2", "0"])]);
    assert_eq!(rows(&mut eng, "SELECT k, ISNULL(n, 0) FROM r ORDER BY k"), vec![v(&["1", "5"]), v(&["2", "0"])]);
    assert_eq!(rows(&mut eng, "SELECT k, CASE WHEN k = 1 THEN 1 ELSE 2.5 END FROM r ORDER BY k"), vec![v(&["1", "1.0"]), v(&["2", "2.5"])]);
    drop(eng);
}

/// Neo, rodada 7 (anterior à missão, igual na v0.1.1): `CAST`/`CONVERT` para texto sem tamanho anunciavam `varchar(1)`
/// (a regra do `DECLARE`; no SQL Server valem 30), o valor chegava inteiro e `SELECT INTO` criava a tabela com
/// `varchar(1)`, que depois recusava os próprios dados (2628).
#[test]
fn cast_e_convert_sem_tamanho_valem_30() {
    use cassql_types::SqlType;
    let dir = temp_dir("cast_30");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE r (k INT, sd DATE, n INT)").unwrap();
    eng.execute("INSERT r VALUES (1, '2026-01-15', 123456789)").unwrap();
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();
    assert!(matches!(tipo(&mut eng, "SELECT CONVERT(varchar, sd, 120) FROM r"), SqlType::VarChar { max: Some(30) }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(n AS varchar) FROM r"), SqlType::VarChar { max: Some(30) }));
    assert!(matches!(tipo(&mut eng, "SELECT CONVERT(nvarchar, n) FROM r"), SqlType::NVarChar { max: Some(30) }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(n AS char) FROM r"), SqlType::Char { len: 30 }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(n AS varchar(5)) FROM r"), SqlType::VarChar { max: Some(5) }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(n AS varchar(max)) FROM r"), SqlType::VarChar { max: None }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(0x01 AS varbinary) FROM r"), SqlType::VarBinary { max: Some(30) }));
    assert_eq!(rows(&mut eng, "SELECT CONVERT(varchar, sd, 120) FROM r"), vec![v(&["2026-01-15 00:00:00"])]);
    // SELECT INTO cria varchar(30): a tabela aceita os próprios dados (antes varchar(1) e erro 2628)
    eng.execute("SELECT k, CONVERT(varchar, sd, 120) AS a, CAST(n AS varchar) AS b INTO r_into FROM r").unwrap();
    eng.execute("UPDATE r_into SET a = a, b = b WHERE k = 1").unwrap();
    assert_eq!(rows(&mut eng, "SELECT a, b FROM r_into"), vec![v(&["2026-01-15 00:00:00", "123456789"])]);
    eng.execute("INSERT r_into SELECT k + 1, a, b FROM r_into").unwrap();
    drop(eng);
}

/// Neo, rodada 7 (anterior à missão, igual na v0.1.1): `CREATE FUNCTION ... RETURNS TABLE AS RETURN SELECT ...` sem
/// parênteses (sintaxe oficial `RETURN [ ( ] select_stmt [ ) ]`) executava o corpo no `CREATE` e a função devolvia 0 linhas.
#[test]
fn tvf_inline_com_return_select_sem_parenteses() {
    let dir = temp_dir("tvf_sem_parenteses");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE r (k INT, t NVARCHAR(10))").unwrap();
    eng.execute("INSERT r VALUES (1, N'a'), (2, N'b'), (3, N'c')").unwrap();
    eng.execute("CREATE FUNCTION dbo.f_sem() RETURNS TABLE AS RETURN SELECT k, t FROM r").unwrap();
    eng.execute("CREATE FUNCTION dbo.f_com() RETURNS TABLE AS RETURN (SELECT k, t FROM r)").unwrap();
    eng.execute("CREATE FUNCTION dbo.f_param(@min INT) RETURNS TABLE AS RETURN SELECT k FROM r WHERE k >= @min").unwrap();
    eng.execute("CREATE FUNCTION dbo.f_cte() RETURNS TABLE AS RETURN WITH x AS (SELECT k FROM r) SELECT k FROM x WHERE k > 1").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM dbo.f_sem()"), vec![v(&["3"])]);
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM dbo.f_com()"), vec![v(&["3"])]);
    assert_eq!(rows(&mut eng, "SELECT k FROM dbo.f_param(2) ORDER BY k"), vec![v(&["2"]), v(&["3"])]);
    assert_eq!(rows(&mut eng, "SELECT k FROM dbo.f_cte() ORDER BY k"), vec![v(&["2"]), v(&["3"])]);
    // o CREATE não devolve linhas (antes executava o corpo)
    assert!(eng.execute("CREATE FUNCTION dbo.f_sem2() RETURNS TABLE AS RETURN SELECT k FROM r").unwrap().rows.is_empty());
    drop(eng);
}

/// Neo, rodada 8 (regressão da correção anterior): `RETURN` sem valor, sem `;`, seguido de `SELECT`/`WITH` na linha
/// seguinte, em procedure, trigger ou lote, são DUAS instruções. A correção da função de tabela inline lia o `SELECT`
/// como valor do `RETURN` em qualquer contexto: com o `IF` falso o `SELECT` sumia (`INSERT` gravava 0 em vez de 30).
#[test]
fn return_sem_valor_seguido_de_select_nao_engole_a_instrucao() {
    let dir = temp_dir("return_sem_valor");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE s8 (k INT, v INT)").unwrap();
    eng.execute("INSERT s8 VALUES (1, 10), (2, 20)").unwrap();
    // 1. o caso do Neo: o SELECT depois do RETURN calcula o total que o INSERT grava
    eng.execute(
        "CREATE PROCEDURE dbo.ps8 @x INT AS\nDECLARE @tot INT = 0\nIF @x = 1 RETURN\nSELECT @tot = SUM(v) FROM s8\nINSERT INTO s8 VALUES (99, @tot)",
    )
    .unwrap();
    eng.execute("EXEC dbo.ps8 2").unwrap();
    assert_eq!(rows(&mut eng, "SELECT v FROM s8 WHERE k = 99"), vec![v(&["30"])]);
    eng.execute("EXEC dbo.ps8 1").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM s8 WHERE k = 99"), vec![v(&["1"])], "@x = 1 sai antes do INSERT");
    // 2. o SELECT depois do RETURN devolve o resultado quando o IF é falso
    eng.execute("CREATE PROCEDURE dbo.p_ret @x INT AS\nIF @x = 1 RETURN\nSELECT 'depois'").unwrap();
    assert_eq!(rows(&mut eng, "EXEC dbo.p_ret 2"), vec![v(&["depois"])]);
    assert!(rows(&mut eng, "EXEC dbo.p_ret 1").is_empty());
    // 3. dentro de BEGIN ... END
    eng.execute("CREATE PROCEDURE dbo.p_ret3 @x INT AS\nBEGIN\nIF @x = 1 BEGIN RETURN END\nSELECT 1\nEND").unwrap();
    assert_eq!(rows(&mut eng, "EXEC dbo.p_ret3 2"), vec![v(&["1"])]);
    // 4. SELECT ... INTO depois do RETURN
    eng.execute("CREATE PROCEDURE dbo.p_into @x INT AS\nIF @x = 1 RETURN\nSELECT k, v INTO s8_copia FROM s8").unwrap();
    eng.execute("EXEC dbo.p_into 2").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM s8_copia"), vec![v(&["3"])]);
    // 5. WITH ... UPDATE depois do RETURN (antes: o CREATE falhava com 156)
    eng.execute("CREATE PROCEDURE dbo.p_with @x INT AS\nIF @x = 1 RETURN\nWITH c AS (SELECT k FROM s8 WHERE k = 1) UPDATE s8 SET v = 111 WHERE k IN (SELECT k FROM c)").unwrap();
    eng.execute("EXEC dbo.p_with 2").unwrap();
    assert_eq!(rows(&mut eng, "SELECT v FROM s8 WHERE k = 1"), vec![v(&["111"])]);
    // 6. trigger: IF NOT EXISTS(...) RETURN + SELECT na linha seguinte
    eng.execute("CREATE TABLE tg (id INT, n INT)").unwrap();
    eng.execute("CREATE TABLE log8 (msg NVARCHAR(20))").unwrap();
    eng.execute(
        "CREATE TRIGGER trg8 ON tg AFTER INSERT AS\nIF NOT EXISTS (SELECT 1 FROM inserted WHERE n < 0) RETURN\nINSERT INTO log8 SELECT N'negativo' FROM inserted WHERE n < 0",
    )
    .unwrap();
    eng.execute("INSERT tg VALUES (1, -5)").unwrap();
    eng.execute("INSERT tg VALUES (2, 5)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT msg FROM log8"), vec![v(&["negativo"])]);
    // 7. RETURN com valor e RETURN em lote seguem iguais
    eng.execute("CREATE PROCEDURE dbo.p_val AS\nRETURN 7").unwrap();
    assert_eq!(rows(&mut eng, "DECLARE @r INT; EXEC @r = dbo.p_val; SELECT @r"), vec![v(&["7"])]);
    drop(eng);
}

/// Neo, rodada 8 (anterior à missão, igual na v0.1.1): `SELECT ... INTO t FROM a UNION [ALL] SELECT ...` devolvia as
/// linhas ao cliente e NÃO criava a tabela, sem erro. Em `SELECT ... INTO backup ... UNION ALL ...; DELETE FROM origem`
/// o backup não existia e a origem era apagada.
#[test]
fn select_into_com_union_cria_a_tabela() {
    let dir = temp_dir("into_union");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE a (k INT, t NVARCHAR(10))").unwrap();
    eng.execute("CREATE TABLE b (k INT, t NVARCHAR(10))").unwrap();
    eng.execute("INSERT a VALUES (1, N'a1'), (2, N'a2')").unwrap();
    eng.execute("INSERT b VALUES (2, N'a2'), (3, N'b3')").unwrap();
    let r = eng.execute("SELECT k, t INTO u_all FROM a UNION ALL SELECT k, t FROM b").unwrap();
    assert!(r.rows.is_empty(), "o SELECT ... INTO não devolve linhas ao cliente");
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM u_all"), vec![v(&["4"])]);
    eng.execute("SELECT k, t INTO u_dist FROM a UNION SELECT k, t FROM b").unwrap();
    assert_eq!(rows(&mut eng, "SELECT k FROM u_dist ORDER BY k"), vec![v(&["1"]), v(&["2"]), v(&["3"])]);
    eng.execute("SELECT k INTO u_exc FROM a EXCEPT SELECT k FROM b").unwrap();
    assert_eq!(rows(&mut eng, "SELECT k FROM u_exc"), vec![v(&["1"])]);
    eng.execute("SELECT k INTO u_int FROM a INTERSECT SELECT k FROM b").unwrap();
    assert_eq!(rows(&mut eng, "SELECT k FROM u_int"), vec![v(&["2"])]);
    // união de três ramos, com ORDER BY no fim
    eng.execute("SELECT k INTO u_tres FROM a UNION ALL SELECT k FROM b UNION ALL SELECT k + 10 FROM b").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM u_tres"), vec![v(&["6"])]);
    // Neo, rodada 9: a coluna de texto/binário criada tem o MAIOR tamanho entre os ramos (antes o do 1º: `'A'` ∪ `'Bbbbbbbbbb'`
    // criava `varchar(1)` com 10 caracteres gravados, o `UPDATE a = a` dava 2628 e o ODBC abortava a leitura)
    use cassql_types::SqlType;
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();
    assert!(matches!(tipo(&mut eng, "SELECT 'A' AS t UNION ALL SELECT 'Bbbbbbbbbb'"), SqlType::VarChar { max: Some(10) }));
    eng.execute("SELECT 'A' AS tipo INTO g_lit UNION ALL SELECT 'Bbbbbbbbbb'").unwrap();
    eng.execute("UPDATE g_lit SET tipo = tipo").unwrap();
    assert_eq!(rows(&mut eng, "SELECT DATALENGTH(tipo) FROM g_lit ORDER BY DATALENGTH(tipo)"), vec![v(&["1"]), v(&["10"])]);
    eng.execute("CREATE TABLE v10 (n VARCHAR(10))").unwrap();
    eng.execute("CREATE TABLE v50 (n VARCHAR(50))").unwrap();
    eng.execute("INSERT v10 VALUES ('abc')").unwrap();
    eng.execute(&format!("INSERT v50 VALUES ('{}')", "x".repeat(45))).unwrap();
    assert!(matches!(tipo(&mut eng, "SELECT n FROM v10 UNION ALL SELECT n FROM v50"), SqlType::VarChar { max: Some(50) }));
    assert!(matches!(tipo(&mut eng, "SELECT n FROM v50 UNION ALL SELECT n FROM v10"), SqlType::VarChar { max: Some(50) }));
    eng.execute("SELECT n INTO g_col FROM v10 UNION ALL SELECT n FROM v50").unwrap();
    eng.execute("INSERT g_col SELECT n FROM g_col").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM g_col"), vec![v(&["4"])]);
    // nvarchar vence varchar, `max` de um lado dá `max`, binário pelo maior tamanho
    assert!(matches!(tipo(&mut eng, "SELECT N'x' UNION ALL SELECT 'yyyyyyyy'"), SqlType::NVarChar { max: Some(8) }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST('a' AS varchar(5)) UNION ALL SELECT CAST('b' AS varchar(max))"), SqlType::VarChar { max: None }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(0x01 AS varbinary(4)) UNION ALL SELECT CAST(0x0102030405 AS varbinary(50))"), SqlType::VarBinary { max: Some(50) }));
    // `NULL` literal (anunciado int) de um lado não impõe o tipo ao outro: `SELECT NULL UNION ALL SELECT 'texto'` dava 0
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT 'texto'"), vec![v(&["NULL"]), v(&["texto"])]);
    assert_eq!(rows(&mut eng, "SELECT 'texto' UNION ALL SELECT NULL"), vec![v(&["texto"]), v(&["NULL"])]);
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT 2.5"), vec![v(&["NULL"]), v(&["2.5"])]);
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT CAST('2026-01-01' AS DATE)"), vec![v(&["NULL"]), v(&["2026-01-01"])]);
    // `len()` não bastava: a versão antiga também devolvia 3 linhas, com o `NULL` virando `0`
    assert_eq!(rows(&mut eng, "SELECT k FROM a UNION ALL SELECT NULL ORDER BY 1"), vec![v(&["NULL"]), v(&["1"]), v(&["2"])]);
    // o que já funcionava: união de tipos iguais, de números e a união sem INTO
    assert_eq!(rows(&mut eng, "SELECT k FROM a UNION ALL SELECT k FROM b").len(), 4);
    assert_eq!(rows(&mut eng, "SELECT 1 UNION ALL SELECT 2.5")[1], v(&["2.5"]));
    // o tipo da coluna criada é o da união (int), e a tabela aceita novas linhas
    eng.execute("INSERT u_all VALUES (9, N'z')").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM u_all"), vec![v(&["5"])]);
    // tabela que já existe: erro (2714 no fio TDS), nada é gravado
    let msg = erro(&mut eng, "SELECT k, t INTO u_all FROM a UNION ALL SELECT k, t FROM b");
    assert!(msg.contains("exists") || msg.contains("2714"), "{msg}");
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM u_all"), vec![v(&["5"])]);
    // o SELECT ... INTO simples e a união sem INTO seguem iguais
    eng.execute("SELECT k INTO u_simples FROM a").unwrap();
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM u_simples"), vec![v(&["2"])]);
    assert_eq!(rows(&mut eng, "SELECT k FROM a UNION ALL SELECT k FROM b").len(), 4);
    drop(eng);
}

/// Neo, rodada 10: a matriz fechada de `unify_set_columns`, que as correções caso a caso não fechavam (3 delas introduziram
/// um defeito novo). Tipo do ramo (int, decimal, money, date, datetime, bit, GUID, texto, binário) x formato do ramo
/// (valor, `NULL` literal, `CAST(NULL AS t)`, coluna tipada só com NULL, 0 linhas) x consumidor (`SELECT`, `INTO`,
/// `INSERT ... SELECT`). O tipo da união vem do tipo DECLARADO de cada ramo, nunca dos dados.
#[test]
fn uniao_matriz_de_tipos_formatos_e_consumidores() {
    use cassql_types::SqlType;
    let dir = temp_dir("matriz_uniao");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute(
        "CREATE TABLE t (k INT, i INT, d DECIMAL(5,2), m MONEY, sd DATE, dt DATETIME, bt BIT, g UNIQUEIDENTIFIER, c CHAR(3), v VARCHAR(5), b VARBINARY(4))",
    )
    .unwrap();
    eng.execute("INSERT t (k) VALUES (1)").unwrap(); // todas as colunas tipadas só com NULL
    eng.execute("CREATE TABLE vazia (i INT, d DECIMAL(5,2), sd DATE, dt DATETIME, bt BIT, g UNIQUEIDENTIFIER)").unwrap(); // 0 linhas
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();

    // 1. P1-1: coluna TIPADA só com NULL (e `CAST(NULL AS t)`) mantém o tipo e não o cede ao outro ramo
    assert!(matches!(tipo(&mut eng, "SELECT d FROM t UNION ALL SELECT 0"), SqlType::Decimal { scale: 2, .. }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(NULL AS DECIMAL(5,2)) UNION ALL SELECT 0"), SqlType::Decimal { scale: 2, .. }));
    assert!(matches!(tipo(&mut eng, "SELECT dt FROM t UNION ALL SELECT 5"), SqlType::DateTime));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(NULL AS DATETIME) UNION ALL SELECT 5"), SqlType::DateTime));
    assert_eq!(num(&mut eng, "SELECT CAST(NULL AS INT) UNION ALL SELECT 'abc'"), 245);
    assert_eq!(num(&mut eng, "SELECT CAST(NULL AS DATE) UNION ALL SELECT 'xyz'"), 241);
    assert_eq!(num(&mut eng, "SELECT i FROM t UNION ALL SELECT 'abc'"), 245);
    assert_eq!(num(&mut eng, "SELECT g FROM t UNION ALL SELECT 'nao-guid'"), 8169);
    assert_eq!(num(&mut eng, "SELECT bt FROM t UNION ALL SELECT 'x'"), 245);
    // o `rel10` do Neo: a tabela criada é decimal e guarda 12.75 (antes nascia `int` e gravava 12)
    eng.execute("SELECT d INTO rel10 FROM t UNION ALL SELECT 0").unwrap();
    eng.execute("INSERT rel10 VALUES (12.75)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT d FROM rel10 WHERE d > 1"), vec![v(&["12.75"])]);
    eng.execute("SELECT sd INTO e10_sd FROM t UNION ALL SELECT '2026-03-03'").unwrap();
    assert_eq!(rows(&mut eng, "SELECT sd FROM e10_sd ORDER BY sd"), vec![v(&["NULL"]), v(&["2026-03-03"])]);
    // money x decimal: `decimal` tem precedência maior que `money` (documentação, "Data Type Precedence"), então a união é
    // decimal e a maior escala vale (6 casas do literal; não há arredondamento a 4 casas)
    assert_eq!(rows(&mut eng, "SELECT m FROM t UNION ALL SELECT 1.234567")[1], v(&["1.234567"]));
    assert!(matches!(tipo(&mut eng, "SELECT m FROM t UNION ALL SELECT 1.5"), SqlType::Decimal { scale: 4, .. }));

    // 2. P1-2: ramo com 0 LINHAS e tipado converte o outro ramo (ou dá o erro), nunca devolve valor errado
    assert_eq!(num(&mut eng, "SELECT i FROM vazia UNION ALL SELECT 'abc'"), 245);
    assert_eq!(rows(&mut eng, "SELECT d FROM vazia UNION ALL SELECT '3.5'"), vec![v(&["3.50"])]);
    assert_eq!(rows(&mut eng, "SELECT sd FROM vazia UNION ALL SELECT '2026-03-03'"), vec![v(&["2026-03-03"])]);
    assert_eq!(rows(&mut eng, "SELECT d FROM vazia UNION ALL SELECT 12345678901"), vec![v(&["12345678901.00"])]);
    assert_eq!(num(&mut eng, "SELECT bt FROM vazia UNION ALL SELECT 'x'"), 245);
    assert_eq!(num(&mut eng, "SELECT g FROM vazia UNION ALL SELECT 'nao-guid'"), 8169);
    // o `INTO` com erro NÃO cria a tabela
    assert_eq!(num(&mut eng, "SELECT i AS a INTO e10_bad FROM vazia UNION ALL SELECT 'abc'"), 245);
    assert_eq!(num(&mut eng, "SELECT * FROM e10_bad"), 208);
    // `INSERT ... SELECT` de uma união usa o tipo certo
    eng.execute("CREATE TABLE destino (x DECIMAL(9,2))").unwrap();
    eng.execute("INSERT destino SELECT d FROM t UNION ALL SELECT 7.5").unwrap();
    assert_eq!(rows(&mut eng, "SELECT x FROM destino WHERE x IS NOT NULL"), vec![v(&["7.50"])]);

    // 3. `NULL` literal SEM tipo toma o tipo do outro ramo (o caso original da rodada 9), também por `INTO` e em 3 ramos
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT 'texto'"), vec![v(&["NULL"]), v(&["texto"])]);
    assert_eq!(rows(&mut eng, "SELECT 'texto' UNION ALL SELECT NULL"), vec![v(&["texto"]), v(&["NULL"])]);
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT 2.5"), vec![v(&["NULL"]), v(&["2.5"])]);
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT CAST('2026-01-01' AS DATE)"), vec![v(&["NULL"]), v(&["2026-01-01"])]);
    assert_eq!(rows(&mut eng, "SELECT NULL AS x UNION ALL SELECT 'a' UNION ALL SELECT 'b'").len(), 3);
    assert_eq!(rows(&mut eng, "SELECT NULL UNION ALL SELECT NULL").len(), 2);
    eng.execute("SELECT NULL AS x INTO n_lit UNION ALL SELECT 'texto'").unwrap();
    eng.execute("UPDATE n_lit SET x = x").unwrap();
    assert_eq!(rows(&mut eng, "SELECT x FROM n_lit WHERE x IS NOT NULL"), vec![v(&["texto"])]);

    // 4. char(n)/binary(n) do ramo menor são completados (`'ab '` numa união com char(8) = `'ab      '`)
    eng.execute("CREATE TABLE cc (c3 CHAR(3), c8 CHAR(8), b2 BINARY(2), b4 BINARY(4))").unwrap();
    eng.execute("INSERT cc VALUES ('ab', 'abcdefgh', 0x0102, 0x01020304)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT c3 FROM cc UNION ALL SELECT c8 FROM cc"), vec![v(&["ab      "]), v(&["abcdefgh"])]);
    assert_eq!(rows(&mut eng, "SELECT c3 FROM cc EXCEPT SELECT 'zz'")[0], v(&["ab "]));
    assert_eq!(rows(&mut eng, "SELECT DATALENGTH(x) FROM (SELECT b2 AS x FROM cc UNION ALL SELECT b4 FROM cc) u ORDER BY 1"), vec![v(&["4"]), v(&["4"])]);

    // 5. `binary` tem a MENOR precedência (documentação): converte ao tipo do outro ramo; `xml` (precedência alta) não recebe
    // número, data nem GUID. Antes o binário era "opaco": `7 UNION ALL 0x0102` dava `0`, `xml` com número dava `0` sem erro e
    // o `SELECT INTO` criava a tabela `int` com o texto xml.
    assert_eq!(rows(&mut eng, "SELECT 7 UNION ALL SELECT 0x0102"), vec![v(&["7"]), v(&["258"])]);
    assert_eq!(rows(&mut eng, "SELECT 0x0102 UNION ALL SELECT 7"), vec![v(&["258"]), v(&["7"])]);
    assert_eq!(rows(&mut eng, "SELECT CAST(NULL AS BINARY(2)) UNION ALL SELECT 7"), vec![v(&["NULL"]), v(&["7"])]);
    assert!(matches!(tipo(&mut eng, "SELECT CAST(NULL AS BINARY(2)) UNION ALL SELECT GETDATE()"), SqlType::DateTime));
    assert_eq!(rows(&mut eng, "SELECT 'ab' UNION ALL SELECT 0x6162"), vec![v(&["ab"]), v(&["ab"])]);
    assert!(matches!(tipo(&mut eng, "SELECT CAST('ab' AS VARCHAR(5)) UNION ALL SELECT CAST(0x0102 AS VARBINARY(4))"), SqlType::VarChar { max: Some(5) }));
    // ramo VAZIO de expressão sem tipo conhecido (tipo-reserva `nvarchar(max)`) não transforma o binário do outro ramo em texto
    // (a v18 devolvia os bytes crus como caracteres)
    assert!(matches!(tipo(&mut eng, "SELECT 0x01 AS x WHERE 1=0 UNION ALL SELECT 0x01"), SqlType::VarBinary { .. }));
    assert!(matches!(tipo(&mut eng, "SELECT 0x01 AS x UNION ALL SELECT 0x01 WHERE 1=0"), SqlType::VarBinary { .. }));
    assert!(matches!(tipo(&mut eng, "SELECT HASHBYTES('SHA1','a') AS x WHERE 1=0 UNION ALL SELECT HASHBYTES('SHA1','a')"), SqlType::VarBinary { .. }));
    assert_eq!(rows(&mut eng, "SELECT HASHBYTES('SHA1','a') AS x WHERE 1=0 UNION ALL SELECT HASHBYTES('SHA1','a')"), vec![v(&["86f7e437faa5a7fce15d1ddcb9eaeaea377667b8"])]);
    assert_eq!(num(&mut eng, "SELECT 7 UNION ALL SELECT CAST('<a/>' AS XML)"), 257);
    assert_eq!(num(&mut eng, "SELECT CAST('<a/>' AS XML) UNION ALL SELECT CAST('2026-01-01' AS DATE)"), 257);
    assert_eq!(num(&mut eng, "SELECT i INTO e10_xml FROM vazia UNION ALL SELECT CAST('<a/>' AS XML)"), 257);
    assert_eq!(num(&mut eng, "SELECT * FROM e10_xml"), 208);
    // `TYPE_NAME` reconhece `json` e `sql_variant` (a coluna `json` aparecia com `TYPE_NAME(system_type_id)` NULL)
    assert_eq!(rows(&mut eng, "SELECT TYPE_NAME(244), TYPE_NAME(98), TYPE_ID('json'), TYPE_ID('sql_variant')"), vec![v(&["json", "sql_variant", "244", "98"])]);

    // 6. Neo, rodada 11: a fração de segundo NÃO é cortada (a escala da união é a MAIOR dos dois ramos), `vector` com texto não
    // corta o vetor e o `NULL` literal que vem antes de um `*` segue sem tipo.
    eng.execute("CREATE TABLE tt (d0 DATETIME2(0), d3 DATETIME2(3), d7 DATETIME2(7), t3 TIME(3), t7 TIME(7), o3 DATETIMEOFFSET(3), o7 DATETIMEOFFSET(7))").unwrap();
    eng.execute(
        "INSERT tt VALUES ('2026-01-02 03:04:05', '2026-01-02 03:04:05.123', '2026-01-02 03:04:05.1234567', '10:11:12.345', '10:11:12.3456789', \
         '2026-01-02 03:04:05.123 +03:00', '2026-01-02 03:04:05.1234567 +03:00')",
    )
    .unwrap();
    let ns = |eng: &mut Engine, q: &str| rows(eng, &format!("SELECT DATEPART(NANOSECOND, x) FROM ({q}) u ORDER BY 1"));
    assert!(matches!(tipo(&mut eng, "SELECT d3 FROM tt UNION ALL SELECT d7 FROM tt"), SqlType::DateTime2 { scale: 7 }));
    assert!(matches!(tipo(&mut eng, "SELECT d7 FROM tt UNION ALL SELECT d3 FROM tt"), SqlType::DateTime2 { scale: 7 }));
    assert!(matches!(tipo(&mut eng, "SELECT t3 FROM tt UNION ALL SELECT t7 FROM tt"), SqlType::Time { scale: 7 }));
    assert!(matches!(tipo(&mut eng, "SELECT o3 FROM tt UNION ALL SELECT o7 FROM tt"), SqlType::DateTimeOffset { scale: 7 }));
    assert_eq!(ns(&mut eng, "SELECT d3 AS x FROM tt UNION ALL SELECT d7 FROM tt"), vec![v(&["123000000"]), v(&["123456700"])]);
    assert_eq!(ns(&mut eng, "SELECT d0 AS x FROM tt UNION ALL SELECT d7 FROM tt"), vec![v(&["0"]), v(&["123456700"])]);
    assert_eq!(ns(&mut eng, "SELECT t3 AS x FROM tt UNION ALL SELECT t7 FROM tt"), vec![v(&["345000000"]), v(&["345678900"])]);
    assert_eq!(ns(&mut eng, "SELECT o3 AS x FROM tt UNION ALL SELECT o7 FROM tt"), vec![v(&["123000000"]), v(&["123456700"])]);
    // ramo VAZIO ou `CAST(NULL AS datetime2(3))` não corta o `datetime2(7)` do outro ramo
    assert_eq!(ns(&mut eng, "SELECT d3 AS x FROM tt WHERE 1 = 0 UNION ALL SELECT d7 FROM tt"), vec![v(&["123456700"])]);
    assert_eq!(
        rows(&mut eng, "SELECT DATEPART(NANOSECOND, x) FROM (SELECT CAST(NULL AS DATETIME2(3)) AS x UNION ALL SELECT d7 FROM tt) u WHERE x IS NOT NULL"),
        vec![v(&["123456700"])]
    );
    eng.execute("SELECT d3 AS x INTO f11_d FROM tt UNION ALL SELECT d7 FROM tt").unwrap();
    assert_eq!(rows(&mut eng, "SELECT DATEPART(NANOSECOND, x) FROM f11_d ORDER BY 1"), vec![v(&["123000000"]), v(&["123456700"])]);
    // Neo, rodada 12: `datetime` tem escala implícita 3. Com `datetime2(0)`/`datetimeoffset(0)` (inclusive ramo vazio e
    // `CAST(NULL AS ...)`) o resultado é `(3)`, e o `.997` não vira o segundo seguinte.
    eng.execute("CREATE TABLE tq (d0 DATETIME2(0), o0 DATETIMEOFFSET(0), dt DATETIME, sdt SMALLDATETIME, dd DATE)").unwrap();
    eng.execute("INSERT tq VALUES ('2026-01-02 03:04:05', '2026-01-02 03:04:05 +03:00', '2026-01-02 03:04:05.997', '2026-01-02 03:04:00', '2026-01-02')").unwrap();
    assert!(matches!(tipo(&mut eng, "SELECT d0 FROM tq UNION ALL SELECT dt FROM tq"), SqlType::DateTime2 { scale: 3 }));
    assert!(matches!(tipo(&mut eng, "SELECT dt FROM tq UNION ALL SELECT d0 FROM tq"), SqlType::DateTime2 { scale: 3 }));
    assert!(matches!(tipo(&mut eng, "SELECT d0 FROM tq WHERE 1 = 0 UNION ALL SELECT dt FROM tq"), SqlType::DateTime2 { scale: 3 }));
    assert!(matches!(tipo(&mut eng, "SELECT CAST(NULL AS DATETIME2(0)) UNION ALL SELECT dt FROM tq"), SqlType::DateTime2 { scale: 3 }));
    assert!(matches!(tipo(&mut eng, "SELECT o0 FROM tq UNION ALL SELECT dt FROM tq"), SqlType::DateTimeOffset { scale: 3 }));
    assert!(matches!(tipo(&mut eng, "SELECT sdt FROM tq UNION ALL SELECT d0 FROM tq"), SqlType::DateTime2 { scale: 0 }));
    assert!(matches!(tipo(&mut eng, "SELECT dd FROM tq UNION ALL SELECT dt FROM tq"), SqlType::DateTime));
    assert_eq!(ns(&mut eng, "SELECT d0 AS x FROM tq UNION ALL SELECT dt FROM tq"), vec![v(&["0"]), v(&["997000000"])]);
    assert_eq!(ns(&mut eng, "SELECT d0 AS x FROM tq WHERE 1 = 0 UNION ALL SELECT dt FROM tq"), vec![v(&["997000000"])]);
    assert_eq!(ns(&mut eng, "SELECT o0 AS x FROM tq UNION ALL SELECT dt FROM tq"), vec![v(&["0"]), v(&["997000000"])]);
    eng.execute("SELECT d0 AS x INTO f12_d FROM tq UNION ALL SELECT dt FROM tq").unwrap();
    assert_eq!(rows(&mut eng, "SELECT DATEPART(NANOSECOND, x) FROM f12_d ORDER BY 1"), vec![v(&["0"]), v(&["997000000"])]);
    eng.execute("CREATE TABLE vv (vec VECTOR(3))").unwrap();
    eng.execute("INSERT vv VALUES ('[1,2,3]')").unwrap();
    assert!(matches!(tipo(&mut eng, "SELECT vec FROM vv UNION ALL SELECT '[4,5,6]'"), SqlType::VarChar { max: None }));
    assert!(matches!(tipo(&mut eng, "SELECT vec FROM vv UNION ALL SELECT N'[4,5,6]'"), SqlType::NVarChar { max: None }));
    assert_eq!(rows(&mut eng, "SELECT LEN(x) FROM (SELECT vec AS x FROM vv UNION ALL SELECT '[4,5,6]') u ORDER BY 1"), vec![v(&["7"]), v(&["46"])]);
    assert_eq!(
        rows(&mut eng, "SELECT NULL AS a, * FROM (SELECT 1 AS z) q UNION ALL SELECT 'x', 2"),
        vec![v(&["NULL", "1"]), v(&["x", "2"])]
    );

    // 7. o que já funcionava segue
    assert_eq!(rows(&mut eng, "SELECT 1 UNION ALL SELECT 2.5"), vec![v(&["1.0"]), v(&["2.5"])]);
    assert_eq!(num(&mut eng, "SELECT 1 UNION ALL SELECT 'abc'"), 245);
    assert_eq!(rows(&mut eng, "SELECT 1 UNION ALL SELECT '2'"), vec![v(&["1"]), v(&["2"])]);
    assert_eq!(rows(&mut eng, "SELECT 1 UNION ALL SELECT NULL"), vec![v(&["1"]), v(&["NULL"])]);
    drop(eng);
}

/// Neo, rodada 8 (anterior à missão, igual na v0.1.1): `DEFAULT` e coluna computada com `CAST(... AS varchar)` sem tamanho
/// eram guardados como `varchar(max)` (a regra da COLUNA) e avaliavam com 40 caracteres onde o SQL Server corta em 30.
#[test]
fn default_e_coluna_computada_com_cast_sem_tamanho_valem_30() {
    let dir = temp_dir("default_cast30");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute(
        "CREATE TABLE d (k INT, b VARCHAR(50) DEFAULT CAST(REPLICATE('d', 40) AS varchar), \
         x AS CAST(REPLICATE('x', 40) AS varchar), y VARBINARY(50) DEFAULT CAST(0x01 AS binary))",
    )
    .unwrap();
    eng.execute("INSERT d (k) VALUES (1)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT LEN(b), LEN(x), DATALENGTH(y) FROM d"), vec![v(&["30", "30", "30"])]);
    // a definição guardada preserva o `varchar` sem tamanho (nada de `varchar(max)`) e continua dando 30 depois de reler
    let def = rows(&mut eng, "SELECT COLUMN_DEFAULT FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 'd' AND COLUMN_NAME = 'b'");
    assert!(!def[0][0].contains("max"), "{:?}", def);
    // com tamanho explícito nada muda
    eng.execute("CREATE TABLE e (k INT, b VARCHAR(50) DEFAULT CAST(REPLICATE('d', 40) AS varchar(5)), c VARCHAR(50) DEFAULT CAST(REPLICATE('d', 40) AS varchar(max)))").unwrap();
    eng.execute("INSERT e (k) VALUES (1)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT b, LEN(c) FROM e"), vec![v(&["ddddd", "40"])]);
    drop(eng);
}

/// Neo, rodada 6 (anterior à missão, igual na v0.1.1): `SUM(tinyint)` e `SUM(smallint)` somavam no próprio tipo e davam
/// erro 8115 falso (`200 + 200` = "overflow de tinyint"); o SQL Server devolve `int`.
#[test]
fn sum_de_tinyint_e_smallint_e_int() {
    use cassql_types::SqlType;
    let dir = temp_dir("sum_pequenos");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE s (g INT, t TINYINT, sm SMALLINT, i INT)").unwrap();
    eng.execute("INSERT s VALUES (1, 200, 30000, 2147483647), (1, 200, 30000, 1), (2, 7, 7, 7)").unwrap();
    assert_eq!(rows(&mut eng, "SELECT SUM(t), SUM(sm) FROM s WHERE g = 1"), vec![v(&["400", "60000"])]);
    assert_eq!(rows(&mut eng, "SELECT g, SUM(t) FROM s GROUP BY g ORDER BY g"), vec![v(&["1", "400"]), v(&["2", "7"])]);
    assert_eq!(rows(&mut eng, "SELECT SUM(t) OVER (ORDER BY sm, t ROWS UNBOUNDED PRECEDING) FROM s WHERE g = 1"), vec![v(&["200"]), v(&["400"])]);
    let tipo = |eng: &mut Engine, q: &str| eng.execute(q).unwrap().typed_columns.last().unwrap().sql_type.clone();
    assert!(matches!(tipo(&mut eng, "SELECT SUM(t) FROM s WHERE g = 2"), SqlType::Int));
    assert!(matches!(tipo(&mut eng, "SELECT SUM(sm) FROM s WHERE g = 2"), SqlType::Int));
    // int estoura em 8115 como no SQL Server; os demais tipos não mudam
    assert_eq!(num(&mut eng, "SELECT SUM(i) FROM s WHERE g = 1"), 8115);
    assert_eq!(rows(&mut eng, "SELECT SUM(CAST(i AS BIGINT)) FROM s WHERE g = 1"), vec![v(&["2147483648"])]);
    drop(eng);
}

/// QA do upgrade (anterior à missão, igual na v0.1.1): `AVG(decimal)` somava num `SqlDecimal` acumulado cuja precisão
/// crescia 1 dígito por linha; ao passar de 38 a escala era cortada e `2.28` virava `2.000000` a partir de 40 linhas.
#[test]
fn avg_decimal_com_muitas_linhas_mantem_as_casas_decimais() {
    let dir = temp_dir("avg_muitas_linhas");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE TABLE a (d DECIMAL(4,2), n NUMERIC(10,3), w DECIMAL(18,2))").unwrap();
    for n in [2usize, 5, 36, 39, 40, 41, 60, 139, 300] {
        eng.execute("DELETE FROM a").unwrap();
        let linhas: Vec<&str> = vec!["(2.28, 2.283, 2.28)"; n];
        eng.execute(&format!("INSERT a VALUES {}", linhas.join(","))).unwrap();
        assert_eq!(
            rows(&mut eng, "SELECT AVG(d), AVG(n), AVG(w) FROM a"),
            vec![v(&["2.280000", "2.283000", "2.280000"])],
            "AVG de {n} linhas iguais"
        );
        // O SUM nunca teve o defeito; confere que continua exato.
        let soma = format!("{:.2}", 2.28 * n as f64);
        assert_eq!(rows(&mut eng, "SELECT SUM(d) FROM a")[0][0], soma, "SUM de {n} linhas");
    }
    // Média exata de valores diferentes: (100 x 2.50 + 39 x 0.20) / 139 = 257.80 / 139 = 1.854676.
    eng.execute("DELETE FROM a").unwrap();
    let mut linhas = vec!["(2.50, 2.500, 2.50)"; 100];
    linhas.extend(vec!["(0.20, 0.200, 0.20)"; 39]);
    eng.execute(&format!("INSERT a VALUES {}", linhas.join(","))).unwrap();
    assert_eq!(rows(&mut eng, "SELECT AVG(d), AVG(w) FROM a"), vec![v(&["1.854676", "1.854676"])]);
    // Por grupo e com DISTINCT.
    assert_eq!(rows(&mut eng, "SELECT AVG(DISTINCT d) FROM a"), vec![v(&["1.350000"])]);
    // Soma que não cabe em decimal(38,0): erro 8115 (como o SQL Server), nunca resultado truncado.
    eng.execute("CREATE TABLE g (x DECIMAL(38,0))").unwrap();
    eng.execute("INSERT g VALUES (99999999999999999999999999999999999999), (99999999999999999999999999999999999999)").unwrap();
    assert_eq!(num(&mut eng, "SELECT AVG(x) FROM g"), 8115);
    drop(eng);
}

#[test]
fn atribuicao_a_variavel_converte_para_o_tipo_declarado() {
    let dir = temp_dir("atribuicao_variavel");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    assert_eq!(rows(&mut eng, "DECLARE @i int; SET @i = 3.7; SELECT @i"), vec![v(&["3"])]);
    assert_eq!(rows(&mut eng, "DECLARE @d decimal(5,2); SET @d = 1.239; SELECT @d"), vec![v(&["1.24"])]);
    assert_eq!(rows(&mut eng, "DECLARE @v varchar(2); SET @v = 'abc'; SELECT @v"), vec![v(&["ab"])]);
    assert_eq!(num(&mut eng, "DECLARE @t tinyint; SET @t = 300; SELECT @t"), 220);
    assert_eq!(num(&mut eng, "DECLARE @i int; SET @i = 'abc'; SELECT @i"), 245);
    assert_eq!(num(&mut eng, "DECLARE @d decimal(5,2); SET @d = 12345; SELECT @d"), 8115);
    assert_eq!(rows(&mut eng, "DECLARE @v varchar(5); SELECT @v = 'abcdefgh'; SELECT @v"), vec![v(&["abcde"])]);
    // 257 encerra o lote; 220 deixa o lote seguir
    let sql = "DECLARE @i int; SET @i = GETDATE(); SELECT 1";
    assert_eq!(num(&mut eng, sql), 257);
    if let Ok(r) = eng.execute(sql) {
        assert!(r.rows.is_empty(), "{:?}", r.rows);
    }
    let sql = "DECLARE @t tinyint; SET @t = 300; SELECT 1";
    assert_eq!(num(&mut eng, sql), 220);
    assert_eq!(rows(&mut eng, sql), vec![v(&["1"])]);
    drop(eng);
}

#[test]
fn atribuicao_varchar_usa_colacao_do_banco() {
    let dir = temp_dir("variavel_utf8");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    eng.execute("CREATE DATABASE utf8m; ALTER DATABASE utf8m COLLATE Latin1_General_100_CI_AS_SC_UTF8").unwrap();
    let sql = "DECLARE @x varchar(3), @y varchar(3); SET @x = N'漢x'; SELECT @y = N'漢x'; SELECT @x, @y";
    assert_eq!(rows(&mut eng, sql), vec![v(&["?x", "?x"])]);
    assert_eq!(rows(&mut eng, &format!("USE utf8m; {sql}")), vec![v(&["漢", "漢"])]);
}

#[test]
fn criar_banco_aceita_colacoes_sem_comparacao_implementada() {
    let dir = temp_dir("colacao_banco");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    for (i, collation) in ["Latin1_General_CS_AS", "Latin1_General_BIN2"].into_iter().enumerate() {
        for (method, prefix) in [("create", format!("CREATE DATABASE c{i} COLLATE {collation}; USE c{i}")),
            ("alter", format!("CREATE DATABASE a{i}; ALTER DATABASE a{i} COLLATE {collation}; USE a{i}"))] {
            eng.execute(&format!("{prefix}; CREATE TABLE dbo.Mista(v varchar(8)); CREATE INDEX ix ON dbo.Mista(v); INSERT dbo.Mista VALUES ('AB')")).unwrap();
            assert_eq!(rows(&mut eng, "SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS varchar(80))"),
                vec![v(&[collation])], "{method}");
            assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM dbo.mista WHERE v = 'ab'"), vec![v(&["0"])], "{method}");
            assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM dbo.mista WHERE v = 'AB'"), vec![v(&["1"])], "{method}");
            assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM dbo.mista WHERE v + '' = 'ab'"), vec![v(&["1"])], "{method}");
            assert_eq!(rows(&mut eng, "SELECT CASE WHEN 'AB' = 'ab' THEN 1 ELSE 0 END"), vec![v(&["1"])], "{method}");
        }
    }
    for (i, collation) in ["Latin1_General_100_CI_AS", "Latin1_General_100_CI_AS_SC", "Modern_Spanish_CI_AS",
        "Portuguese_CI_AS", "Japanese_CI_AS", "Inexistente"].into_iter().enumerate() {
        eng.execute(&format!("CREATE DATABASE padrao{i} COLLATE {collation}; USE padrao{i}")).unwrap();
        assert_eq!(rows(&mut eng, "SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS varchar(80)), CAST(N'漢' AS varchar(3))"),
            vec![v(&["SQL_Latin1_General_CP1_CI_AS", "?"])], "{collation}");
        assert_eq!(num(&mut eng, &format!("ALTER DATABASE padrao{i} COLLATE {collation}")), 448);
    }
    eng.execute("CREATE DATABASE udesconhecido COLLATE Inexistente_UTF8; USE udesconhecido; \
        CREATE TABLE dbo.t(v varchar(3)); CREATE INDEX ix ON dbo.t(v); INSERT dbo.t VALUES ('AB'), (N'漢')").unwrap();
    assert_eq!(rows(&mut eng, "SELECT CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS varchar(80)), CAST(N'漢' AS varchar(3))"),
        vec![v(&["Inexistente_UTF8", "漢"])]);
    assert_eq!(rows(&mut eng, "SELECT COUNT(*) FROM dbo.t WHERE v = 'ab'"), vec![v(&["1"])]);
    assert_eq!(num(&mut eng, "ALTER DATABASE udesconhecido COLLATE Inexistente_UTF8"), 448);
}

#[test]
fn atribuicao_e_cast_binarios_alinham_inteiros_a_direita() {
    let dir = temp_dir("atribuicao_binaria");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    assert_eq!(rows(&mut eng, "DECLARE @x binary(2), @y varbinary(2), @z varbinary(8), @w binary(6); \
        SET @x = 123456; SET @y = 123456; SELECT @z = 123456; SET @w = 258; SELECT @x, CAST(@x AS int), @y, @z, @w"),
        vec![v(&["e240", "57920", "e240", "0001e240", "000000000102"])]);
    let casts = "SELECT CAST(123456 AS binary(2)), CAST(258 AS binary(6)), CAST(0x010203 AS binary(2)), CAST(0x01 AS binary(3))";
    assert_eq!(rows(&mut eng, casts), vec![v(&["e240", "000000000102", "0102", "010000"])]);
    assert_eq!(num(&mut eng, "DECLARE @x varbinary(8); SET @x = CAST(N'AB' AS nvarchar(5))"), 257);
    assert_eq!(num(&mut eng, "DECLARE @x varbinary(8), @s nvarchar(5) = N'AB'; SELECT @x = @s"), 257);
    assert_eq!(rows(&mut eng, "DECLARE @x varbinary(8); SET @x = CONVERT(varbinary(8), N'AB'); SELECT @x"), vec![v(&["41004200"])]);

    use cassql_core::det::{self, DetSeed};
    det::scope(DetSeed::fresh(), || {
        assert_eq!(rows(&mut eng, casts), vec![v(&["0001", "000001020000", "0102", "010000"])]);
        assert_eq!(rows(&mut eng, "DECLARE @x binary(2); SET @x = 123456; SELECT CAST(@x AS int)"), vec![v(&["123456"])]);
    });
}

#[test]
fn atribuicao_e_cast_uniqueidentifier_aceitam_sufixo_apos_guid() {
    let dir = temp_dir("atribuicao_guid");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    let guid = "6F9619FF-8B86-D011-B42D-00C04FC964FF";
    let sql = format!("DECLARE @x uniqueidentifier, @y uniqueidentifier; SET @x = '{guid}xyz'; \
        SELECT @y = N'{guid}漢'; SELECT @x, @y, CAST('{guid}xyz' AS uniqueidentifier)");
    let result = rows(&mut eng, &sql);
    assert_eq!(result[0].iter().map(|s| s.to_ascii_uppercase()).collect::<Vec<_>>(), v(&[guid, guid, guid]));
    assert_eq!(num(&mut eng, "SELECT CAST('guid inválido' AS uniqueidentifier)"), 8169);
}

#[test]
fn atribuicao_time_para_datetimeoffset_usa_data_base_e_fuso_zero() {
    let dir = temp_dir("atribuicao_datetimeoffset");
    let mut eng = Engine::open(dir.to_path_buf()).unwrap();
    assert_eq!(rows(&mut eng, "DECLARE @h time = '10:20:30', @x datetimeoffset(0), @y datetimeoffset(2); \
        SET @x = @h; SELECT @y = CAST('10:20:30.125' AS time); \
        SELECT CONVERT(varchar(40), @x, 121), @y, CAST(CAST('23:59:59.9999999' AS time(7)) AS datetimeoffset(0))"),
        vec![v(&["1900-01-01 10:20:30 +00:00", "1900-01-01 10:20:30.13 +00:00", "1900-01-02 00:00:00 +00:00"])]);
}
