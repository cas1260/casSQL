//! Collation gravada na coluna e busca de texto por igualdade com e sem índice.

use cassql_exec::{classify_error, Engine, SessionState};
use std::path::{Path, PathBuf};

const NAO_DISTINGUEM: [&str; 4] =
    ["SQL_Latin1_General_CP1_CI_AS", "Latin1_General_CI_AS", "Latin1_General_CI_AI", "Latin1_General_CS_AI"];
const DISTINGUEM: [&str; 4] =
    ["SQL_Latin1_General_CP1_CS_AS", "Latin1_General_CS_AS", "Latin1_General_100_CS_AS", "Latin1_General_100_BIN2"];
const TIPOS: [&str; 4] = ["varchar(9)", "nvarchar(9)", "char(6)", "nchar(6)"];

struct Banco {
    dir: PathBuf,
    engine: Engine,
}

impl Banco {
    fn abrir(dir: PathBuf) -> Self {
        let engine = Engine::open(dir.clone()).unwrap();
        Self { dir, engine }
    }

    fn novo(sql: &str) -> Self {
        let b = Self::abrir(std::env::temp_dir().join(format!("cassql_colacao_{}", uuid::Uuid::new_v4())));
        assert_eq!(b.ver(sql), "", "{sql}");
        b
    }

    fn em(&self, s: &mut SessionState, sql: &str) -> String {
        match self.engine.execute_in_session_strict(s, sql) {
            Ok(r) => r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
            Err(e) => format!("erro {} {e}", classify_error(&e).0),
        }
    }

    fn ver(&self, sql: &str) -> String {
        self.em(&mut self.engine.new_session(), sql)
    }

    /// A pasta como estaria depois de uma queda agora.
    fn queda(&self) -> Self {
        let dir = std::env::temp_dir().join(format!("cassql_colacao_{}", uuid::Uuid::new_v4()));
        copiar(&self.dir, &dir);
        Self::abrir(dir)
    }

    fn colacoes(&self, tabela: &str) -> String {
        self.ver(&format!("SELECT name, ISNULL(collation_name, '-') FROM {tabela} ORDER BY column_id"))
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn copiar(de: &Path, para: &Path) {
    std::fs::create_dir_all(para).unwrap();
    for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        let destino = para.join(item.file_name());
        if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
    }
}

/// Tabela com espaços, controles, texto vazio, caixa e acento. A linha 7 termina em NUL.
fn variada(tipo: &str, colacao: &str, indice: &str) -> Banco {
    let valores = ["'AB'", "'AB '", "'AB   '", "'AB'+CHAR(9)", "'AB'+CHAR(10)", "'AB '+CHAR(9)", "'AB'+CHAR(0)", "'AB'+CHAR(31)", "'AB!'",
        "''", "' '", "'   '", "CHAR(9)", "'ABC'", "'ab'", "'ab  '", "'ção'", "'ÇÃO'", "'cao'", "'AB z'"];
    let linhas: Vec<String> = valores.iter().enumerate().map(|(i, v)| format!("({}, {v})", i + 1)).collect();
    Banco::novo(&format!("CREATE TABLE t(id int NOT NULL, k {tipo} COLLATE {colacao} NOT NULL); {indice}; INSERT t VALUES {}", linhas.join(", ")))
}

const INDICES: [&str; 5] = ["CREATE INDEX ix ON t(k)", "CREATE INDEX ix ON t(k) INCLUDE (id)", "CREATE INDEX ix ON t(k) WHERE id > 1",
    "CREATE INDEX ix ON t(k, id)", "CREATE INDEX ix ON t(id, k)"];

#[test]
fn a_mesma_resposta_com_e_sem_indice() {
    let procurados = ["'AB'", "'AB '", "N'AB'", "'ab  '", "'ção'", "'ÇÃO '", "''", "' '"];
    let mut consultas: Vec<(bool, String)> = Vec::new();
    for p in procurados {
        consultas.extend([format!("k = {p}"), format!("{p} = k"), format!("k = {p} AND id > 0")].map(|w| (true, w)));
        consultas.extend([format!("k IN ({p}, 'zz')"), format!("k BETWEEN {p} AND {p}"), format!("k > {p}"), format!("k < {p}"),
            format!("k LIKE {p}"), format!("EXISTS (SELECT 1 FROM t x WHERE x.k = t.k AND x.k = {p})")].map(|w| (false, w)));
    }
    for colacao in NAO_DISTINGUEM.iter().chain(&DISTINGUEM) {
        for tipo in TIPOS {
            let sem = variada(tipo, colacao, "");
            for indice in INDICES {
                let com = variada(tipo, colacao, indice);
                for (igualdade, w) in &consultas {
                    // Com índice só em `k`, a coluna que distingue responde como o SQL Server 2025: ver o teste seguinte.
                    if *igualdade && DISTINGUEM.contains(colacao) && !indice.contains(", ") {
                        continue;
                    }
                    let q = format!("SELECT id FROM t WHERE {w} ORDER BY id");
                    assert_eq!(com.ver(&q), sem.ver(&q), "{colacao} {tipo} {indice}: {w}");
                }
            }
        }
    }
}

/// Respostas do SQL Server 2025. Exceção: ele também devolve a linha 7, a do NUL no fim, nas `_CS_AS`; aqui o NUL conta, com ou
/// sem índice.
#[test]
fn coluna_que_distingue_com_indice_responde_como_o_sql_server() {
    for colacao in DISTINGUEM {
        for tipo in TIPOS {
            for indice in &INDICES[..3] {
                let b = variada(tipo, colacao, indice);
                for (p, esperado) in [("'AB'", "1;2;3"), ("'AB '", "1;2;3"), ("N'AB'", "1;2;3"), ("'ab  '", "15;16"), ("'ab'", "15;16"),
                    ("'ção'", "17"), ("'ÇÃO '", "18"), ("''", "10;11;12"), ("' '", "10;11;12"), ("'aB'", "")] {
                    assert_eq!(b.ver(&format!("SELECT id FROM t WHERE k = {p} ORDER BY id")), esperado, "{colacao} {tipo} {indice}: {p}");
                }
            }
        }
    }
}

/// Centenas de chaves com controles entre 'AB' e 'AB ', e a partir do texto vazio.
#[test]
fn chaves_com_controles_nao_escondem_o_texto() {
    let b = Banco::novo("CREATE TABLE t(id int NOT NULL, k varchar(20) COLLATE Latin1_General_BIN2 NOT NULL); CREATE INDEX ix ON t(k)");
    let mut linhas = vec!["(1, 'AB')".to_string(), "(2, 'AB  ')".into(), "(3, '')".into(), "(4, '   ')".into()];
    linhas.extend((0..900).map(|i| format!("({}, '{}'+CHAR({})+'{i}')", i + 10, if i % 2 == 0 { "AB" } else { "" }, i % 31 + 1)));
    for lote in linhas.chunks(300) {
        assert_eq!(b.ver(&format!("INSERT t VALUES {}", lote.join(", "))), "");
    }
    for (p, esperado) in [("'AB'", "1;2"), ("'AB '", "1;2"), ("''", "3;4"), ("'  '", "3;4")] {
        assert_eq!(b.ver(&format!("SELECT id FROM t WHERE k = {p} ORDER BY id")), esperado, "{p}");
    }
}

#[test]
fn chave_de_texto_e_achada_alterada_e_excluida() {
    for colacao in NAO_DISTINGUEM.iter().chain(&DISTINGUEM) {
        for tipo in TIPOS {
            for chave in ["PRIMARY KEY", "UNIQUE", ""] {
                let caso = format!("{colacao} {tipo} {chave}");
                let distingue = DISTINGUEM.contains(colacao);
                let b = Banco::novo(&format!("CREATE TABLE t(k {tipo} COLLATE {colacao} NOT NULL {chave}, n int NOT NULL); {}; \
                    INSERT t VALUES ('AB', 0), ('ABC', 0), ('', 0), ('cd ', 0)", if chave.is_empty() { "CREATE UNIQUE INDEX ux ON t(k)" } else { "" }));
                for (p, n) in [("'AB'", 1), ("'AB '", 1), ("N'AB'", 1), ("''", 1), ("'cd'", 1), ("'ab'", i32::from(!distingue))] {
                    assert_eq!(b.ver(&format!("SELECT COUNT(*) FROM t WHERE k = {p}")), n.to_string(), "{caso}: {p}");
                }
                for (sql, n) in [("UPDATE t SET n = 1 WHERE k = 'AB'", 1), ("UPDATE x SET n = 2 FROM t x WHERE x.k = 'AB '", 2),
                    ("UPDATE x SET n = 3 FROM t x WHERE x.k = N'AB'", 3)] {
                    assert_eq!(b.ver(&format!("{sql}; SELECT n FROM t WHERE k + '' = 'AB'")), n.to_string(), "{caso}: {sql}");
                }
                assert_eq!(b.ver("DELETE x FROM t x WHERE x.k = 'AB'; SELECT COUNT(*) FROM t"), "3", "{caso}: DELETE FROM");
                assert_eq!(b.ver("DELETE t WHERE k = 'cd'; SELECT COUNT(*) FROM t"), "2", "{caso}: DELETE");
            }
        }
    }
}

#[test]
fn sys_columns_mostra_a_collation_declarada_ou_a_do_banco() {
    let b = Banco::novo("CREATE DATABASE b1; ALTER DATABASE b1 COLLATE Latin1_General_CI_AI");
    let mut s = b.engine.new_session();
    for sql in ["USE b1", "CREATE TYPE codigo FROM varchar(9)", "CREATE TYPE lista AS TABLE (a varchar(9), b varchar(9) COLLATE Latin1_General_BIN2, c int)",
        "CREATE TABLE t(a varchar(9), b char(3) COLLATE Latin1_General_CS_AS NOT NULL, c nvarchar(9) COLLATE database_default, d codigo, e int)",
        "ALTER TABLE t ADD f varchar(9) COLLATE Latin1_General_100_CS_AS", "ALTER TABLE t ADD g varchar(9)",
        "ALTER TABLE t ADD h varchar(9)", "ALTER TABLE t ALTER COLUMN h varchar(20) COLLATE Latin1_General_BIN2 NOT NULL",
        "ALTER TABLE t ADD i varchar(9) COLLATE Latin1_General_BIN2", "ALTER TABLE t ALTER COLUMN i varchar(9) NULL",
        "ALTER TABLE t ADD j varchar(9) COLLATE Latin1_General_BIN2", "ALTER TABLE t ALTER COLUMN j varchar(9) COLLATE database_default",
        "CREATE TABLE #t(a varchar(9), b varchar(9) COLLATE Latin1_General_BIN2)", "ALTER TABLE #t ADD c varchar(9)"] {
        assert_eq!(b.em(&mut s, sql), "", "{sql}");
    }
    let t = "a,Latin1_General_CI_AI;b,Latin1_General_CS_AS;c,Latin1_General_CI_AI;d,Latin1_General_CI_AI;e,-;f,Latin1_General_100_CS_AS;\
        g,Latin1_General_CI_AI;h,Latin1_General_BIN2;i,Latin1_General_CI_AI;j,Latin1_General_CI_AI";
    assert_eq!(b.colacoes("b1.sys.columns WHERE object_id = OBJECT_ID('b1.dbo.t')"), t);
    assert_eq!(b.colacoes("b1.sys.columns WHERE object_id IN (SELECT type_table_object_id FROM b1.sys.table_types)"),
        "a,Latin1_General_CI_AI;b,Latin1_General_BIN2;c,-");
    let temp: Vec<_> = s.temp_tables["#t"].0.columns.iter().map(|c| c.collation.as_str()).collect();
    assert_eq!(temp, ["SQL_Latin1_General_CP1_CI_AS", "Latin1_General_BIN2", "SQL_Latin1_General_CP1_CI_AS"]);

    let bak = b.dir.join("b1.bak").display().to_string();
    assert_eq!(b.em(&mut s, &format!("BACKUP DATABASE b1 TO DISK = '{bak}'; RESTORE DATABASE b2 FROM DISK = '{bak}'")), "");
    assert_eq!(b.colacoes("b2.sys.columns WHERE object_id = OBJECT_ID('b2.dbo.t')"), t, "RESTORE");
    assert_eq!(b.queda().colacoes("b1.sys.columns WHERE object_id = OBJECT_ID('b1.dbo.t')"), t, "queda");
}

#[test]
fn alter_column_troca_a_collation_nos_dois_sentidos() {
    for (chave, indice) in [("", "CREATE INDEX ix ON t(k)"), ("", "CREATE UNIQUE INDEX ix ON t(k)"), ("PRIMARY KEY", ""), ("UNIQUE", "")] {
        let b = Banco::novo(&format!("CREATE TABLE t(k varchar(9) NOT NULL {chave}); {indice}; INSERT t VALUES ('AB '), ('cd')"));
        let conta = |b: &Banco| b.ver("SELECT COUNT(*) FROM t WHERE k = 'ab'") + &b.ver("SELECT COUNT(*) FROM t WHERE k = 'AB'");
        assert_eq!(conta(&b), "11", "{chave}{indice}: antes");
        let mut s = b.engine.new_session();
        assert_eq!(b.em(&mut s, "BEGIN TRAN; ALTER TABLE t ALTER COLUMN k varchar(9) COLLATE Latin1_General_CS_AS NOT NULL; ROLLBACK"), "");
        assert_eq!(conta(&b), "11", "{chave}{indice}: ROLLBACK");
        assert_eq!(b.em(&mut s, "ALTER TABLE t ALTER COLUMN k varchar(9) COLLATE Latin1_General_CS_AS NOT NULL"), "");
        assert_eq!(conta(&b), "01", "{chave}{indice}: distingue");
        assert_eq!(conta(&b.queda()), "01", "{chave}{indice}: queda");
        assert_eq!(b.em(&mut s, "ALTER TABLE t ALTER COLUMN k varchar(9) COLLATE Latin1_General_CI_AS NOT NULL"), "");
        assert_eq!(conta(&b), "11", "{chave}{indice}: de volta");
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{chave}{indice}");
    }
}

/// As formas que até a 0.2.0 perdiam linha com o valor escrito no texto, e as que já acertavam.
#[test]
fn toda_forma_de_comando_acha_as_mesmas_linhas_com_e_sem_indice() {
    let formas = ["UPDATE t SET n = 9 WHERE k = 'AB'", "DELETE t WHERE k = N'AB'", "UPDATE x SET n = 9 FROM t x WHERE x.k = 'AB'",
        "UPDATE t SET n = 9 FROM t WHERE t.k = 'AB'", "DELETE x FROM t x WHERE x.k = 'AB'", "DELETE FROM x FROM t x WHERE x.k = 'AB'",
        "UPDATE x SET n = 9 FROM t x JOIN s ON s.id = x.id WHERE x.k = 'AB'", "DELETE x FROM t x JOIN s ON s.id = x.id WHERE x.k = 'AB'",
        "DECLARE @p varchar(9) = 'AB'; UPDATE x SET n = 9 FROM t x WHERE x.k = @p", "UPDATE t SET n = 9 WHERE id IN (SELECT id FROM t WHERE k = 'AB')",
        "DELETE t WHERE id IN (SELECT id FROM t WHERE k = 'AB')", "UPDATE t SET n = 9 WHERE EXISTS (SELECT 1 FROM t y WHERE y.k = 'AB' AND y.id = t.id)",
        "WITH c AS (SELECT * FROM t WHERE k = 'AB') UPDATE c SET n = 9", "WITH c AS (SELECT * FROM t WHERE k = 'AB') DELETE c",
        "UPDATE vw SET n = 9 WHERE k = 'AB'", "INSERT d SELECT id, n FROM t WHERE k = 'AB'",
        "MERGE t USING (SELECT id FROM t WHERE k = 'AB') s ON t.id = s.id WHEN MATCHED THEN UPDATE SET n = 9;"];
    for tipo in TIPOS {
        for (chave, indice, linhas) in [("", "CREATE INDEX ix ON t(k)", "(1, 'AB', 0), (2, 'AB  ', 0), (3, 'ab', 0), (4, 'cd', 0)"),
            ("PRIMARY KEY", "", "(1, 'ab ', 0), (4, 'cd', 0)"), ("UNIQUE", "", "(1, 'AB ', 0), (4, 'cd', 0)")] {
            for forma in formas {
                let depois = |chave: &str, indice: &str| {
                    let b = Banco::novo(&format!("CREATE TABLE t(id int NOT NULL, k {tipo} NOT NULL {chave}, n int NOT NULL); CREATE TABLE s(id int NOT NULL); \
                        CREATE TABLE d(id int, n int); {indice}; INSERT t VALUES {linhas}; INSERT s VALUES (1), (2), (3), (4)"));
                    assert_eq!(b.ver("CREATE VIEW vw AS SELECT id, k, n FROM t"), "");
                    [forma, "SELECT id, n FROM t ORDER BY id", "SELECT id FROM d ORDER BY id"].map(|sql| b.ver(sql))
                };
                let sem = depois("", "");
                assert_ne!(sem[1..], [linhas.matches('(').count().to_string(), String::new()], "{forma}");
                assert_eq!(depois(chave, indice), sem, "{tipo} {chave}{indice}: {forma}");
            }
        }
    }
}

/// Todo caractere que o `=` considera igual a outro é achado pelo índice.
#[test]
fn caixa_de_todos_os_caracteres() {
    let b = Banco::novo("CREATE TABLE t(id int NOT NULL, k nvarchar(9) NOT NULL); CREATE INDEX ix ON t(k)");
    let pares: Vec<(char, char)> = (0x80..=0xFFFFu32).filter_map(char::from_u32).flat_map(|c| c.to_lowercase().chain(c.to_uppercase()).map(move |o| (c, o)))
        .filter(|(c, o)| c != o).collect();
    for lote in pares.chunks(500).enumerate() {
        let linhas: Vec<String> = lote.1.iter().enumerate().map(|(i, (c, _))| format!("({}, N'x{c}')", lote.0 * 500 + i)).collect();
        assert_eq!(b.ver(&format!("INSERT t VALUES {}", linhas.join(", "))), "");
    }
    let mut s = b.engine.new_session();
    for (c, outro) in pares.iter().step_by(37).chain(pares.iter().filter(|(c, _)| "İıſßẞΣςǅK".contains(*c))) {
        let [pelo_indice, varrendo] = ["k", "k + ''"].map(|k| format!("SELECT id FROM t WHERE {k} = N'x{outro}' ORDER BY id")).map(|q| b.em(&mut s, &q));
        assert_eq!(pelo_indice, varrendo, "{c} {outro}");
    }
}

/// Coluna calculada: a gravada (PERSISTED) usa o índice, e a recalculada lê a tabela. Vale o valor que a leitura mostra.
#[test]
fn coluna_calculada_com_indice() {
    for persisted in ["", "PERSISTED"] {
        let b = Banco::novo(&format!("CREATE TABLE t(id int NOT NULL, a varchar(9) NULL, k AS (a + 'x') {persisted}); INSERT t(id, a) VALUES (1, 'q'), (2, 'Q'), (3, 'w'); \
            CREATE INDEX ix ON t(k)"));
        for (sql, k, ids) in [("SELECT 1 WHERE 1 = 0", "QX", "1;2"), ("UPDATE t SET a = 'w' WHERE id = 1", "wx", "1;3"), ("DELETE t WHERE id = 3", "WX ", "1")] {
            assert_eq!(b.ver(sql), "");
            assert_eq!(b.ver(&format!("SELECT id FROM t WHERE k = '{k}' ORDER BY id")), ids, "{persisted} {sql}");
        }
    }
}

/// Buscas e inclusões ao mesmo tempo, com o índice ainda não pesquisado: nenhuma vê menos linhas do que as já confirmadas.
#[test]
fn inclusao_durante_a_primeira_busca_nao_fica_de_fora() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let linhas = |de: usize, k: &str| (de..de + 1000).map(|i| format!("({i}, '{k}')")).collect::<Vec<_>>().join(", ");
    for volta in 0..6 {
        let b = Banco::novo(&format!("CREATE TABLE t(id int NOT NULL, k varchar(9) NOT NULL); CREATE INDEX ix ON t(k); INSERT t VALUES {}; INSERT t VALUES {}",
            linhas(0, "outro"), linhas(1000, "Ana ")));
        let (feitas, largada) = (AtomicUsize::new(1000), std::sync::Barrier::new(4));
        std::thread::scope(|s| {
            for grava in [true, false, false, false] {
                let (b, feitas, largada) = (&b, &feitas, &largada);
                s.spawn(move || {
                    let mut sessao = b.engine.new_session();
                    largada.wait();
                    for i in 0..60 {
                        if grava {
                            assert_eq!(b.em(&mut sessao, &format!("INSERT t VALUES ({}, 'ANA')", 5000 + i)), "");
                            feitas.fetch_add(1, SeqCst);
                        } else {
                            let antes = feitas.load(SeqCst);
                            let vistas: usize = b.em(&mut sessao, "SELECT COUNT(*) FROM t WHERE k = 'ana'").parse().unwrap();
                            assert!(vistas >= antes, "volta {volta}: {vistas} de {antes}");
                        }
                    }
                });
            }
        });
        assert_eq!(b.ver("SELECT COUNT(*) FROM t WHERE k = 'ana'"), "1060");
    }
}

/// Com alteração aberta em outra sessão, o índice, de texto ou de número, responde o mesmo que a leitura da tabela.
#[test]
fn alteracao_aberta_em_outra_sessao() {
    let grande = "x".repeat(6000);
    let mover = format!("UPDATE t SET p = '{grande}', k = 'cd', n = 20 WHERE id = 1");
    // (comando aberto, muda linhas de t)
    let casos = [("INSERT t VALUES (5, 'AB ', 10, '')", true), ("UPDATE t SET k = 'cd', n = 20 WHERE id = 1", true), ("UPDATE t SET k = 'ab', n = 10 WHERE id = 3", true),
        ("DELETE t WHERE id = 1", true), (mover.as_str(), true), ("TRUNCATE TABLE t", true), ("INSERT g VALUES (1)", true), ("DELETE pai WHERE id = 1", true),
        ("UPDATE o SET k = 'zz'", false), ("INSERT o VALUES (9, 'AB')", false), ("CREATE TABLE nova(id int); INSERT nova VALUES (1)", false),
        ("CREATE INDEX i2 ON t(p)", false), ("DROP INDEX ik ON t", false), ("DROP TABLE o", false), ("EXEC sp_rename 't.p', 'p2', 'COLUMN'", false),
        ("ALTER TABLE t ADD CONSTRAINT ck CHECK (id > 0)", false), ("ALTER TABLE t ADD c int NOT NULL DEFAULT 1", false)];
    let niveis = ["READ COMMITTED", "SNAPSHOT", "READ UNCOMMITTED", "REPEATABLE READ", "SERIALIZABLE"];
    for (aberto, muda) in casos {
        for fim in ["ROLLBACK", "COMMIT"] {
            let b = Banco::novo("CREATE TABLE pai(id int NOT NULL PRIMARY KEY); INSERT pai VALUES (1), (2); CREATE TABLE g(id int); CREATE TABLE o(id int, k varchar(9)); \
                CREATE TABLE t(id int NOT NULL REFERENCES pai(id) ON DELETE CASCADE, k varchar(9) NOT NULL, n int NOT NULL, p varchar(8000) NOT NULL); \
                ALTER TABLE t NOCHECK CONSTRAINT ALL; CREATE INDEX ik ON t(k); CREATE INDEX jn ON t(n); INSERT o VALUES (1, 'AB'); \
                INSERT t VALUES (1, 'AB', 10, ''), (2, 'ab  ', 10, ''), (3, 'cd', 20, ''); ALTER TABLE t CHECK CONSTRAINT ALL; INSERT pai VALUES (3), (5), (7)");
            assert_eq!(b.ver("CREATE TRIGGER tg ON g AFTER INSERT AS BEGIN INSERT t VALUES (7, 'AB', 10, ''); DELETE t WHERE id = 2 END"), "");
            // Resposta de cada nível a cada busca, já conferida contra a leitura da tabela.
            let ver = |quando: &str, propria: &str| niveis.map(|nivel| {
                let mut s = b.engine.new_session();
                assert_eq!(b.em(&mut s, &format!("SET LOCK_TIMEOUT 50; SET TRANSACTION ISOLATION LEVEL {nivel}")), "");
                if !propria.is_empty() { assert_eq!(b.em(&mut s, &format!("BEGIN TRAN; {propria}")), "", "{aberto}"); }
                let vistas = ["k|'ab'", "k|'CD'", "n|10", "n|20"].map(|busca| {
                    let (coluna, valor) = busca.split_once('|').unwrap();
                    let nada = if coluna == "k" { "''" } else { "0" };
                    let [pelo_indice, varrendo] = [coluna.to_string(), format!("{coluna} + {nada}")]
                        .map(|c| b.em(&mut s, &format!("SELECT id FROM t WHERE {c} = {valor} ORDER BY id")));
                    assert_eq!(pelo_indice, varrendo, "{aberto}, {quando}, {nivel}: {busca}");
                    pelo_indice
                });
                b.em(&mut s, "IF @@TRANCOUNT > 0 ROLLBACK");
                vistas
            });
            let antes = ver("antes", "");
            assert_eq!(antes[0], ["1;2", "3", "1;2", "3"]);
            let mut outra = b.engine.new_session();
            let resposta = b.em(&mut outra, &format!("BEGIN TRAN; {aberto}"));
            assert!(!resposta.starts_with("erro"), "{aberto}: {resposta}");
            let durante = ver("aberta", "");
            if muda {
                assert_eq!([&durante[0], &durante[1]], [&antes[0], &antes[1]], "{aberto}: só o confirmado");
                assert_ne!(durante[2], antes[2], "{aberto}: READ UNCOMMITTED vê o que está aberto");
            }
            // Os demais travam a tabela inteira ou a própria linha 2.
            if !["TRUNCATE", "INSERT g", "CREATE INDEX", "DROP INDEX", "EXEC", "ALTER"].iter().any(|c| aberto.starts_with(c)) {
                ver("aberta, com alteração própria", "UPDATE t SET k = 'cd', n = 20 WHERE id = 2");
            }
            assert_eq!(b.em(&mut outra, fim), "", "{aberto}");
            let depois = ver(fim, "");
            assert_eq!(depois == antes, fim == "ROLLBACK" || !muda, "{aberto}, {fim}");
            assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{aberto}, {fim}");
        }
    }
}

/// Como no SQL Server, trocar só a collation é trocar o tipo: 4922 se CHECK, FOREIGN KEY ou coluna calculada usam a coluna.
/// Diferente dele, índice, PRIMARY KEY e UNIQUE são aceitos.
#[test]
fn alter_column_so_da_collation_com_a_coluna_em_uso() {
    for (extra, recusa) in [("", false), ("DEFAULT 'a'", false), ("UNIQUE", false), ("CHECK (k <> 'x')", true), ("REFERENCES p(k)", true), (", c AS (k + 'x')", true)] {
        let b = Banco::novo(&format!("CREATE TABLE p(k varchar(9) COLLATE Latin1_General_CI_AS NOT NULL PRIMARY KEY); INSERT p VALUES ('a'); \
            CREATE TABLE t(id int NOT NULL, k varchar(9) COLLATE Latin1_General_CI_AS NOT NULL {extra}); INSERT t(id, k) VALUES (1, 'a')"));
        let atual = || b.ver("SELECT collation_name FROM sys.columns WHERE object_id = OBJECT_ID('t') AND name = 'k'");
        assert_eq!(b.ver("ALTER TABLE t ALTER COLUMN k varchar(9) COLLATE latin1_general_ci_as NOT NULL"), "", "{extra}: a mesma");
        for (collate, nova) in [("COLLATE Latin1_General_CS_AS", "Latin1_General_CS_AS"), ("", "SQL_Latin1_General_CP1_CI_AS")] {
            let antes = atual();
            let resposta = b.ver(&format!("ALTER TABLE t ALTER COLUMN k varchar(9) {collate} NOT NULL"));
            assert_eq!((resposta.starts_with("erro 4922"), resposta.is_empty()), (recusa, !recusa), "{extra} {collate}: {resposta}");
            assert_eq!(atual(), if recusa { antes.as_str() } else { nova }, "{extra} {collate}");
        }
    }
}

/// Com transação aberta em outra tabela a busca usa o índice: trava, lê e deixa as outras sessões gravarem como a varredura.
#[test]
fn busca_pelo_indice_trava_o_mesmo_que_a_varredura() {
    for nivel in ["READ COMMITTED", "SNAPSHOT", "READ UNCOMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        for dica in ["", "WITH (UPDLOCK, HOLDLOCK)", "WITH (XLOCK)", "WITH (READPAST)", "WITH (NOLOCK)"] {
            let [texto, texto_varrendo, numero, numero_varrendo] = ["k = 'AB'", "k + '' = 'AB'", "n = 10", "n + 0 = 10"].map(|w| {
                let b = Banco::novo("CREATE TABLE o(id int); INSERT o VALUES (1); CREATE TABLE t(id int NOT NULL, k varchar(9) NOT NULL, n int NOT NULL); \
                    CREATE INDEX ik ON t(k); CREATE INDEX jn ON t(n); INSERT t VALUES (1, 'AB', 10), (2, 'cd', 20)");
                let [mut outra, mut s, mut terceira] = [(); 3].map(|_| b.engine.new_session());
                assert_eq!(b.em(&mut outra, "BEGIN TRAN; UPDATE o SET id = 2"), "");
                let ler = format!("SELECT id FROM t {dica} WHERE {w} ORDER BY id");
                let antes = b.em(&mut s, &format!("SET TRANSACTION ISOLATION LEVEL {nivel}; BEGIN TRAN; {ler}"));
                let travas = b.em(&mut s, "SELECT resource_type, request_mode FROM sys.dm_tran_locks ORDER BY 1, 2");
                let gravou = ["SET LOCK_TIMEOUT 50", "INSERT t VALUES (3, 'ab ', 10)", "UPDATE t SET k = 'zz', n = 0 WHERE id = 1"].map(|sql| b.em(&mut terceira, sql));
                (antes, travas, gravou, b.em(&mut s, &ler))
            });
            assert_eq!(texto, texto_varrendo, "{nivel} {dica}");
            assert_eq!(numero, numero_varrendo, "{nivel} {dica}");
            assert_eq!(texto.0, "1", "{nivel} {dica}");
        }
    }
}

/// O SELECT INTO não registra as linhas uma a uma: pelo índice elas aparecem, ou não, como na varredura.
#[test]
fn tabela_criada_carregada_e_indexada_por_transacao_aberta() {
    for cria in [&["SELECT id, k, n INTO x FROM t"][..], &["SELECT id, k, n INTO x FROM t", "INSERT x VALUES (9, 'AB', 10)"],
        &["CREATE TABLE x(id int, k varchar(9), n int)", "INSERT x SELECT id, k, n FROM t"]] {
        for fim in ["ROLLBACK", "COMMIT"] {
            let b = Banco::novo("CREATE TABLE t(id int NOT NULL, k varchar(9) NOT NULL, n int NOT NULL); INSERT t VALUES (1, 'AB', 10), (2, 'cd', 20)");
            let mut outra = b.engine.new_session();
            for sql in [&["BEGIN TRAN"][..], cria, &["CREATE INDEX xk ON x(k)", "CREATE INDEX xn ON x(n)"]].concat() { assert_eq!(b.em(&mut outra, sql), "", "{sql}"); }
            let confere = |quando: &str| for (pelo_indice, varrendo) in [("k = 'ab '", "k + '' = 'ab '"), ("n = 10", "n + 0 = 10")] {
                let [a, c] = [pelo_indice, varrendo].map(|w| b.ver(&format!("SELECT id FROM x WHERE {w} ORDER BY id")));
                assert_eq!(a, c, "{cria:?}, {quando}: {pelo_indice}");
            };
            confere("aberta");
            assert_eq!(b.em(&mut outra, fim), "");
            confere(fim);
            assert_eq!(b.ver("SELECT COUNT(*) FROM x").starts_with("erro 208"), fim == "ROLLBACK", "{cria:?}");
        }
    }
}

/// Trocar a collation de coluna com chave não refaz o índice: a unicidade e o mapa, já montado, seguem certos ao gravar depois.
#[test]
fn unicidade_e_mapa_depois_de_trocar_a_collation() {
    for (chave, indice, repetida) in [("PRIMARY KEY", "", "erro 2627"), ("UNIQUE", "", "erro 2627"), ("", "CREATE UNIQUE INDEX ix ON t(k)", "erro 2601"), ("", "CREATE INDEX ix ON t(k)", "")] {
        let b = Banco::novo(&format!("CREATE TABLE t(id int NOT NULL, k varchar(9) COLLATE Latin1_General_CI_AS NOT NULL {chave}); {indice}; INSERT t VALUES (1, 'AB'), (2, 'cd')"));
        assert_eq!(b.ver("SELECT id FROM t WHERE k = 'ab'"), "1");
        for collate in ["COLLATE Latin1_General_CS_AS", "COLLATE Latin1_General_CI_AS", "COLLATE Latin1_General_BIN2", ""] {
            let caso = format!("{chave}{indice} {collate}");
            assert_eq!(b.ver(&format!("ALTER TABLE t ALTER COLUMN k varchar(9) {collate} NOT NULL")), "", "{caso}");
            let distingue = collate.contains("CS_AS") || collate.contains("BIN");
            for b in [&b, &b.queda()] {
                if !repetida.is_empty() { assert!(b.ver("INSERT t VALUES (9, 'AB')").starts_with(repetida), "{caso}"); }
                if !chave.is_empty() {
                    for k in ["ab", "AB  "] { assert!(b.ver(&format!("INSERT t VALUES (9, '{k}')")).starts_with(repetida), "{caso}: {k}"); }
                }
                let acha = |k: &str, id: &str| assert_eq!(b.ver(&format!("SELECT id FROM t WHERE k = '{k}'")), id, "{caso}: {k}");
                assert_eq!(b.ver("INSERT t VALUES (3, 'Ef'); UPDATE t SET k = 'gH' WHERE id = 2"), "", "{caso}");
                for (k, id) in [("AB", "1"), ("Ef ", "3"), ("gH", "2")] {
                    acha(k, id);
                    acha(&k.to_lowercase(), if distingue { "" } else { id });
                }
                acha("cd", "");
                assert_eq!(b.ver("DELETE t WHERE id = 3; UPDATE t SET k = 'cd' WHERE id = 2"), "", "{caso}");
                acha("Ef", "");
                acha("cd", "2");
                assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{caso}");
            }
        }
    }
}

/// `İ` e `i` são letras diferentes no `=`, pelo índice e pela leitura da tabela.
#[test]
fn i_com_ponto_e_i_sao_diferentes_com_e_sem_indice() {
    for colacao in NAO_DISTINGUEM.iter().chain(&DISTINGUEM) {
        let b = Banco::novo(&format!("CREATE TABLE t(id int NOT NULL, k nvarchar(9) COLLATE {colacao} NOT NULL); CREATE INDEX ix ON t(k); \
            INSERT t VALUES (1, N'xİ'), (2, N'xi'), (3, N'xI'), (4, N'xı')"));
        for (letra, todas, exata) in [("İ", "1", "1"), ("i", "2;3", "2"), ("I", "2;3", "3"), ("ı", "4", "4")] {
            let [pelo_indice, varrendo] = ["k", "k + N''"].map(|k| b.ver(&format!("SELECT id FROM t WHERE {k} = N'x{letra}' ORDER BY id")));
            assert_eq!(varrendo, todas, "{colacao}: {letra}");
            assert_eq!(pelo_indice, if DISTINGUEM.contains(colacao) { exata } else { todas }, "{colacao}: {letra}");
        }
    }
}

/// KILL e cancelamento no meio de uma gravação, com o mapa já montado: ele volta com as linhas.
#[test]
fn gravacao_interrompida_devolve_o_mapa() {
    let b = Banco::novo("CREATE TABLE t(id int NOT NULL, k varchar(20) NOT NULL); CREATE INDEX ix ON t(k)");
    for lote in 0..3 {
        let linhas: Vec<_> = (1..=1000).map(|i| lote * 1000 + i).map(|i| format!("({i}, '{}')", if i % 10 == 0 { "Ab ".into() } else { format!("nome{i}") })).collect();
        assert_eq!(b.ver(&format!("INSERT t VALUES {}", linhas.join(","))), "");
    }
    // O cancelamento é por spid no processo inteiro: longe dos spids que os testes em paralelo usam.
    for _ in 0..1000 { b.engine.close_session(&mut b.engine.new_session()); }
    let confere = |b: &Banco, caso: &str| {
        for k in ["ab", "nome7", "zz"] {
            let [pelo_indice, varrendo] = ["k", "k + ''"].map(|c| b.ver(&format!("SELECT id FROM t WHERE {c} = '{k}' ORDER BY id")));
            assert_eq!(pelo_indice, varrendo, "{caso}: {k}");
        }
        assert_eq!(b.ver("SELECT COUNT(*) FROM t WHERE k = 'AB'"), "300", "{caso}");
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{caso}");
    };
    confere(&b, "antes");
    for sql in ["UPDATE t SET k = 'zz'", "DELETE t", "INSERT t SELECT id + 3000, k FROM t"] {
        for (numero, kill) in [(596, true), (3617, false)] {
            let caso = format!("{sql}, {numero}");
            let mut s = b.engine.new_session();
            let spid = s.session_id;
            let lsn = || b.engine.wal.lock().unwrap().next_lsn();
            let inicio = lsn();
            let resposta = std::thread::scope(|escopo| {
                let comando = escopo.spawn(|| b.em(&mut s, sql));
                while !comando.is_finished() && lsn() < inicio + 20 { std::thread::yield_now(); }
                if kill { b.engine.diag.kill_session(spid.into()); } else { cassql_types::cancel::request(spid); }
                comando.join().unwrap()
            });
            cassql_types::cancel::clear(spid);
            assert!(resposta.starts_with(&format!("erro {numero} ")), "{caso}: {resposta}");
            b.engine.close_session(&mut s);
            confere(&b, &caso);
        }
    }
    confere(&b.queda(), "queda");
}
