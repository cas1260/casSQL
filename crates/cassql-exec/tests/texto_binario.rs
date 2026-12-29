//! CAST/CONVERT para binário: nvarchar gera UTF-16LE, varchar gera Windows-1252.

use cassql_exec::Engine;
use cassql_types::SqlValue;

fn bytes(b: &[u8]) -> SqlValue {
    SqlValue::Bytes(b.to_vec())
}

fn texto(s: &str) -> SqlValue {
    SqlValue::String(s.into())
}

#[test]
fn texto_para_binario_e_volta() {
    let dir = std::env::temp_dir().join(format!("cassql_textobin_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut eng = Engine::open(dir.clone()).unwrap();

    let r = eng
        .execute(
            "SELECT CAST(N'olá' AS varbinary(max)), CAST('olá' AS varbinary(max)), \
             CAST(N'abc' AS varbinary(4)), CONVERT(varbinary(max), N'ab'), \
             CAST(CAST(N'olá €' AS varbinary(max)) AS nvarchar(max)), \
             CAST(CAST('olá €' AS varbinary(max)) AS varchar(max)), \
             CAST(CAST(NULL AS nvarchar(10)) AS varbinary(max))",
        )
        .unwrap();
    assert_eq!(
        r.typed_rows[0],
        vec![
            bytes(&[b'o', 0, b'l', 0, 0xE1, 0]),
            bytes(&[b'o', b'l', 0xE1]),
            bytes(&[b'a', 0, b'b', 0]),
            bytes(&[b'a', 0, b'b', 0]),
            texto("olá €"),
            texto("olá €"),
            SqlValue::Null,
        ]
    );

    let r = eng
        .execute(
            "DECLARE @v varchar(20) = 'olá €', @n nvarchar(20) = N'olá €'; \
             SELECT CAST(CAST(@v AS varbinary(max)) AS varchar(20)), CAST(CAST(@n AS varbinary(max)) AS nvarchar(20)), \
             DATALENGTH(CAST(@v AS varbinary(max))), DATALENGTH(CAST(@n AS varbinary(max)))",
        )
        .unwrap();
    assert_eq!(r.typed_rows[0][..2], [texto("olá €"), texto("olá €")]);
    assert_eq!(r.typed_rows[0][2].to_i64().unwrap(), 5);
    assert_eq!(r.typed_rows[0][3].to_i64().unwrap(), 10);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn coluna_para_binario_usa_o_tipo_declarado() {
    let dir = std::env::temp_dir().join(format!("cassql_textobin_col_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut eng = Engine::open(dir.clone()).unwrap();
    eng.execute("CREATE TABLE t (v varchar(20), n nvarchar(20), c nchar(5), b varbinary(max))").unwrap();
    eng.execute("INSERT INTO t (v, n, c) VALUES ('olá €', N'olá €', N'olá €')").unwrap();

    let ida_e_volta = |x: &str, tipo: &str| format!("CAST(CAST({x} AS varbinary(max)) AS {tipo}(20))");
    let lista = |p: &str| {
        format!(
            "{}, {}, {}, DATALENGTH(CAST({p}v AS varbinary(max))), DATALENGTH(CAST({p}n AS varbinary(max))), \
             DATALENGTH(CONVERT(varbinary(max), {p}c))",
            ida_e_volta(&format!("{p}v"), "varchar"),
            ida_e_volta(&format!("{p}n"), "nvarchar"),
            ida_e_volta(&format!("{p}c"), "nvarchar"),
        )
    };
    for sql in [
        format!("SELECT {} FROM t", lista("")),
        format!("SELECT {} FROM t AS a", lista("a.")),
        format!("SELECT {} FROM (SELECT v, n, c FROM t) AS s", lista("s.")),
        format!("WITH q AS (SELECT v, n, c FROM t) SELECT {} FROM q", lista("")),
        format!("SELECT {} FROM t AS a JOIN t AS d ON a.v = d.v", lista("d.")),
    ] {
        let r = eng.execute(&sql).unwrap();
        let linha = &r.typed_rows[0];
        assert_eq!(linha[..3], [texto("olá €"), texto("olá €"), texto("olá €")], "{sql}");
        let tamanhos: Vec<_> = linha[3..].iter().map(|v| v.to_i64().unwrap()).collect();
        assert_eq!(tamanhos, [5, 10, 10], "{sql}");
    }

    eng.execute("UPDATE t SET b = CAST(n AS varbinary(max))").unwrap();
    let r = eng.execute("SELECT CAST(b AS nvarchar(20)), DATALENGTH(b) FROM t").unwrap();
    assert_eq!(r.typed_rows[0][0], texto("olá €"));
    assert_eq!(r.typed_rows[0][1].to_i64().unwrap(), 10);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expressao_varchar_continua_varchar() {
    let dir = std::env::temp_dir().join(format!("cassql_textobin_expr_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut eng = Engine::open(dir.clone()).unwrap();
    eng.execute("CREATE TABLE t (v varchar(20), n nvarchar(20))").unwrap();
    eng.execute("INSERT INTO t (v, n) VALUES ('olá €', N'olá €')").unwrap();
    let mut numero = |sql: &str| eng.execute(sql).unwrap().typed_rows[0][0].to_i64().unwrap();

    for (expr, chars) in [
        ("{c}", 5),
        ("UPPER({c})", 5),
        ("{c} + 'a'", 6),
        ("SUBSTRING({c}, 1, 3)", 3),
        ("ISNULL({c}, '')", 5),
        ("CASE WHEN 1 = 1 THEN {c} END", 5),
        ("MAX({c})", 5),
    ] {
        for (coluna, largura) in [("v", 1), ("n", 2)] {
            let e = expr.replace("{c}", coluna);
            for sql in [
                format!("SELECT DATALENGTH(CAST(x AS varbinary(max))) FROM (SELECT {e} AS x FROM t) AS s"),
                format!("WITH q AS (SELECT {e} AS x FROM t) SELECT DATALENGTH(CAST(x AS varbinary(max))) FROM q"),
            ] {
                assert_eq!(numero(&sql), chars * largura, "{sql}");
            }
        }
    }
    for (expr, bytes) in [("MAX(v)", 5), ("MAX(n)", 10), ("v + n", 20), ("ISNULL(v, N'')", 5)] {
        let sql = format!("SELECT DATALENGTH(CAST({expr} AS varbinary(max))) FROM t");
        assert_eq!(numero(&sql), bytes, "{sql}");
    }

    eng.execute("SELECT UPPER(v) AS x INTO t2 FROM t").unwrap();
    let r = eng.execute("SELECT DATA_TYPE FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_NAME = 't2'").unwrap();
    assert_eq!(r.typed_rows[0][0], texto("varchar"));
    let r = eng.execute("SELECT x FROM t2").unwrap();
    assert_eq!(r.typed_rows[0][0], texto("OLÁ €"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subconsulta_e_funcao_para_binario_usam_o_tipo_declarado() {
    let dir = std::env::temp_dir().join(format!("cassql_textobin_sub_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut eng = Engine::open(dir.clone()).unwrap();
    eng.execute("CREATE TABLE t (v varchar(20), n nvarchar(20), c char(5), nc nchar(5))").unwrap();
    eng.execute("INSERT INTO t VALUES ('olá €', N'olá €', 'olá €', N'olá €')").unwrap();
    eng.execute("CREATE VIEW dbo.textos AS SELECT UPPER(v) AS v, UPPER(n) AS n FROM t").unwrap();
    eng.execute("CREATE FUNCTION dbo.texto_v() RETURNS varchar(20) AS BEGIN RETURN N'olá €' END").unwrap();
    eng.execute("CREATE FUNCTION dbo.texto_n() RETURNS nvarchar(20) AS BEGIN RETURN 'olá €' END").unwrap();

    let ansi = bytes(&[b'o', b'l', 0xE1, b' ', 0x80]);
    let unicode = bytes(&[b'o', 0, b'l', 0, 0xE1, 0, b' ', 0, 0xAC, 0x20]);
    let ansi_maiusculo = bytes(&[b'O', b'L', 0xC1, b' ', 0x80]);
    let unicode_maiusculo = bytes(&[b'O', 0, b'L', 0, 0xC1, 0, b' ', 0, 0xAC, 0x20]);
    for (modelo, maiusculo) in [
        ("SELECT CAST((SELECT {c} FROM t) AS varbinary(max))", false),
        ("SELECT CAST((SELECT t.{c} AS x FROM t) AS varbinary(max))", false),
        ("SELECT CAST((SELECT UPPER({c}) FROM t) AS varbinary(max))", true),
        ("SELECT CAST((SELECT v FROM t UNION SELECT {c} FROM t) AS varbinary(max))", false),
        ("WITH q(x) AS (SELECT {c} FROM t) SELECT CAST((SELECT x FROM q) AS varbinary(max))", false),
        ("WITH q(x) AS (SELECT v FROM t UNION SELECT {c} FROM t) SELECT CAST((SELECT x FROM q) AS varbinary(max))", false),
        ("SELECT CAST((SELECT d.x FROM (SELECT {c} FROM t) AS d(x)) AS varbinary(max))", false),
        ("SELECT CAST((SELECT {c} FROM dbo.textos) AS varbinary(max))", true),
        ("SELECT CAST((SELECT (SELECT {c} FROM t)) AS varbinary(max))", false),
        ("SELECT CAST((SELECT (SELECT x) FROM (SELECT {c} AS x FROM t) AS i) AS varbinary(max)) FROM (SELECT v AS x FROM t) AS e", false),
        ("SELECT CAST((SELECT a.{c}) AS varbinary(max)) FROM t AS a", false),
        ("SELECT CAST((SELECT b.{c} FROM t AS b WHERE b.v = a.v) AS varbinary(max)) FROM t AS a", false),
        ("SELECT CAST(dbo.texto_{c}() AS varbinary(max))", false),
        ("SELECT CAST((SELECT dbo.texto_{c}()) AS varbinary(max))", false),
        ("SELECT CONVERT(varbinary(max), (SELECT {c} FROM t), 0)", false),
    ] {
        let (v, n) = if maiusculo { (&ansi_maiusculo, &unicode_maiusculo) } else { (&ansi, &unicode) };
        for (coluna, esperado) in [("v", v), ("n", n)] {
            let sql = modelo.replace("{c}", coluna);
            let r = eng.execute(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            assert_eq!(&r.typed_rows[0][0], esperado, "{sql}");
        }
    }

    let r = eng.execute("SELECT CAST((SELECT c FROM t) AS binary(5)), CAST((SELECT nc FROM t) AS binary(10)), \
        CONVERT(varbinary(max), dbo.texto_v(), 0), CONVERT(varbinary(max), dbo.texto_n(), 0)").unwrap();
    assert_eq!(r.typed_rows[0], [ansi.clone(), unicode.clone(), ansi, unicode]);
    for tipo in ["varchar", "nvarchar"] {
        let sql = format!("SELECT CONVERT(varbinary(max), (SELECT CAST('0xE1' AS {tipo}(4))), 1), \
            CONVERT(varbinary(max), (SELECT CAST('E1' AS {tipo}(2))), 2)");
        assert_eq!(eng.execute(&sql).unwrap().typed_rows[0], [bytes(&[0xE1]), bytes(&[0xE1])], "{sql}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
