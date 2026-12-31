//! Ledger: histórico, visão, verificação por digest, ROLLBACK, queda e adulteração.

use cassql_exec::{Engine, SessionState};
use cassql_types::SqlValue;
use std::path::{Path, PathBuf};

fn pasta(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("cassql_ledger_{tag}_{}", uuid::Uuid::new_v4()))
}

fn copiar(de: &Path, para: &Path) {
    std::fs::create_dir_all(para).unwrap();
    for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        let destino = para.join(item.file_name());
        if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
    }
}

struct Banco {
    dir: PathBuf,
    engine: Engine,
}

impl Banco {
    fn abrir(dir: PathBuf) -> Self {
        let engine = Engine::open_with_buffer_pool(dir.clone(), 256).unwrap_or_else(|e| panic!("abrir: {e}"));
        Self { dir, engine }
    }

    fn novo(tag: &str, sql: &str) -> Self {
        let banco = Self::abrir(pasta(tag));
        banco.run(&mut banco.engine.new_session(), "CREATE DATABASE Cofre");
        banco.run(&mut banco.sessao(), sql);
        banco
    }

    fn sessao(&self) -> SessionState {
        let mut s = self.engine.new_session();
        self.run(&mut s, "USE Cofre");
        s
    }

    #[track_caller]
    fn run(&self, sessao: &mut SessionState, sql: &str) {
        self.engine.execute_in_session_strict(sessao, sql).unwrap_or_else(|e| panic!("{sql:.300}: {e}"));
    }

    #[track_caller]
    fn sql(&self, sql: &str) {
        self.run(&mut self.sessao(), sql);
    }

    fn erro(&self, sessao: &mut SessionState, sql: &str) -> i32 {
        self.engine.execute_in_session_strict(sessao, sql).map_or_else(|e| cassql_exec::classify_error(&e).0, |_| 0)
    }

    fn ver(&self, sql: &str) -> String {
        match self.engine.execute_in_session_strict(&mut self.sessao(), sql) {
            Ok(r) => r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
            Err(e) => format!("erro {e}"),
        }
    }

    #[track_caller]
    fn digest(&self) -> String {
        let json = self.ver("EXEC sys.sp_generate_database_ledger_digest");
        assert!(json.starts_with('{'), "digest: {json}");
        json
    }

    #[track_caller]
    fn verificar(&self, digest: &str) {
        let sql = format!("EXEC sys.sp_verify_database_ledger N'{}'", digest.replace('\'', "''"));
        let r = self.ver(&sql);
        assert!(r.parse::<i64>().is_ok(), "verificação: {r}");
    }

    /// Gera um digest novo e verifica com ele.
    #[track_caller]
    fn confere(&self) {
        self.verificar(&self.digest());
    }

    fn copia(&self) -> PathBuf {
        let dir = pasta("copia");
        copiar(&self.dir, &dir);
        dir
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const ATUALIZAVEL: &str = "CREATE TABLE dbo.contas (id int NOT NULL PRIMARY KEY, saldo int NOT NULL) \
    WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.contas_hist), LEDGER = ON (LEDGER_VIEW = dbo.contas_livro))";
const INCLUSAO: &str = "CREATE TABLE dbo.eventos (id int NOT NULL PRIMARY KEY, v int NOT NULL) WITH (LEDGER = ON (APPEND_ONLY = ON))";

const TABELA: &str = "SELECT id, saldo FROM dbo.contas ORDER BY id";
const HISTORICO: &str = "SELECT id, saldo FROM dbo.contas_hist ORDER BY ledger_end_transaction_id, ledger_end_sequence_number";
const LIVRO: &str = "SELECT id, saldo, ledger_operation_type_desc FROM dbo.contas_livro \
    ORDER BY ledger_transaction_id, ledger_sequence_number";
const TRANSACOES: &str = "SELECT COUNT(*) FROM sys.database_ledger_transactions";
const BLOCOS: &str = "SELECT COUNT(*) FROM sys.database_ledger_blocks";

#[track_caller]
fn confere_ddl(b: &Banco, ddl: &str, consulta: &str, antes: &str, depois: &str, digests: &mut Vec<String>) {
    let mut s = b.sessao();
    b.run(&mut s, "BEGIN TRAN");
    b.run(&mut s, ddl);
    b.run(&mut s, "ROLLBACK");
    assert_eq!(b.ver(consulta), antes, "ROLLBACK: {ddl}");
    b.sql(ddl);
    assert_eq!(b.ver(consulta), depois, "COMMIT: {ddl}");
    b.verificar(digests.last().unwrap());
    digests.push(b.digest());
    b.verificar(&format!("[{}]", digests.join(",")));
}

fn reabre_e_restaura(b: &Banco, digests: &[String]) -> Banco {
    let volta = Banco::abrir(b.copia());
    let ancora = format!("[{}]", digests.join(","));
    let arquivo = volta.dir.join("ledger.bak");
    volta.verificar(&ancora);
    volta.run(&mut volta.engine.new_session(), &format!("BACKUP DATABASE Cofre TO DISK = '{}'", arquivo.display()));
    let restaurado = Banco::abrir(pasta("restaurado"));
    restaurado.run(&mut restaurado.engine.new_session(), &format!("RESTORE DATABASE Cofre FROM DISK = '{}'", arquivo.display()));
    restaurado.verificar(&ancora);
    restaurado
}

#[test]
fn ddl_de_restricoes_ledger_preserva_linhas_historico_e_digests() {
    let b = Banco::novo("restricoes", ATUALIZAVEL);
    b.sql("CREATE TABLE dbo.limites (id int NOT NULL PRIMARY KEY); INSERT dbo.limites VALUES (100), (200); \
           INSERT dbo.contas VALUES (1, 100); UPDATE dbo.contas SET saldo = 200 WHERE id = 1");
    let mut digests = vec![b.digest()];
    for (nome, definicao, catalogo) in [
        ("df_saldo", "DEFAULT 100 FOR saldo", "default_constraints"),
        ("ck_saldo", "CHECK (saldo >= 0)", "check_constraints"),
        ("fk_saldo", "FOREIGN KEY (saldo) REFERENCES dbo.limites(id)", "foreign_keys"),
    ] {
        confere_ddl(&b, &format!("ALTER TABLE dbo.contas ADD CONSTRAINT {nome} {definicao}"),
            &format!("SELECT COUNT(*) FROM sys.{catalogo} WHERE name = '{nome}'"), "0", "1", &mut digests);
    }
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas ADD DEFAULT 200 FOR saldo"), 1781);
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas ADD CHECK (saldo < 200)"), 547);
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas ADD FOREIGN KEY (id) REFERENCES dbo.limites(id)"), 547);
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas_hist ADD CHECK (saldo > 0)"), 37375);
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas_hist ADD z int NULL"), 13550);
    assert_eq!(b.erro(&mut b.sessao(), "TRUNCATE TABLE dbo.contas_hist"), 13545);
    assert_eq!(b.erro(&mut b.sessao(), "INSERT dbo.contas VALUES (2, 999)"), 547);
    assert_eq!(b.erro(&mut b.sessao(), "INSERT dbo.contas VALUES (2, -1)"), 547);
    b.sql("INSERT dbo.contas (id) VALUES (2)");
    assert_eq!(b.ver(TABELA), "1,200;2,100");
    assert_eq!(b.ver(HISTORICO), "1,100");
    let b = reabre_e_restaura(&b, &digests);
    assert_eq!(b.erro(&mut b.sessao(), "INSERT dbo.contas VALUES (3, 999)"), 547);
    for (nome, catalogo) in [("df_saldo", "default_constraints"), ("ck_saldo", "check_constraints"), ("fk_saldo", "foreign_keys")] {
        confere_ddl(&b, &format!("ALTER TABLE dbo.contas DROP CONSTRAINT {nome}"),
            &format!("SELECT COUNT(*) FROM sys.{catalogo} WHERE name = '{nome}'"), "1", "0", &mut digests);
    }
    let consulta = "SELECT COUNT(*) FROM sys.check_constraints WHERE name = 'ck_nova' AND CAST(is_disabled AS int) = 0";
    b.sql("INSERT dbo.contas VALUES (3, -1)");
    confere_ddl(&b, "ALTER TABLE dbo.contas WITH NOCHECK ADD CONSTRAINT ck_nova CHECK (saldo >= 0)", consulta, "0", "1", &mut digests);
    confere_ddl(&b, "ALTER TABLE dbo.contas NOCHECK CONSTRAINT ck_nova", consulta, "1", "0", &mut digests);
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas WITH CHECK CHECK CONSTRAINT ck_nova"), 547);
    confere_ddl(&b, "ALTER TABLE dbo.contas CHECK CONSTRAINT ck_nova", consulta, "0", "1", &mut digests);
    b.sql("UPDATE dbo.contas SET saldo = 0 WHERE id = 3");
    confere_ddl(&b, "ALTER TABLE dbo.contas WITH CHECK CHECK CONSTRAINT ck_nova",
        "SELECT CAST(is_not_trusted AS int) FROM sys.check_constraints WHERE name = 'ck_nova'", "1", "0", &mut digests);
    let b = reabre_e_restaura(&b, &digests);
    assert_eq!(b.ver(TABELA), "1,200;2,100;3,0");
    let mut falhas = Vec::new();
    confere_acusa(&b, "restrições", ("dbo", "contas_hist"), Some(|l| l[1] = SqlValue::I32(999)), &format!("[{}]", digests.join(",")), &mut falhas);
    assert!(falhas.is_empty(), "{falhas:?}");
}

#[test]
fn remover_pk_de_ledger_so_de_inclusao_preserva_indice_no_rollback_e_digest() {
    let b = Banco::novo("drop_pk", "CREATE TABLE dbo.eventos (id int NOT NULL CONSTRAINT pk_eventos PRIMARY KEY, v int NOT NULL) \
        WITH (LEDGER = ON (APPEND_ONLY = ON)); INSERT dbo.eventos VALUES (1, 10)");
    b.sql("CREATE TABLE dbo.referencia (id int REFERENCES dbo.eventos(id))");
    let ddl = "ALTER TABLE dbo.eventos DROP CONSTRAINT pk_eventos";
    assert_eq!(b.erro(&mut b.sessao(), ddl), 3725);
    b.sql("DROP TABLE dbo.referencia");
    let consulta = "SELECT COUNT(*) FROM sys.indexes WHERE object_id = OBJECT_ID('dbo.eventos') AND name = 'pk_eventos'";
    let mut digests = vec![b.digest()];
    let mut s = b.sessao();
    b.run(&mut s, "BEGIN TRAN");
    b.run(&mut s, ddl);
    b.run(&mut s, "INSERT dbo.eventos VALUES (1, 30)");
    b.run(&mut s, "ROLLBACK");
    assert_eq!(b.erro(&mut s, "INSERT dbo.eventos VALUES (1, 40)"), 2627);
    b.verificar(digests.last().unwrap());
    confere_ddl(&b, ddl, consulta, "1", "0", &mut digests);
    let b = Banco::abrir(b.copia());
    assert_eq!(b.ver(consulta), "0");
    b.sql("INSERT dbo.eventos VALUES (1, 20)");
    assert_eq!(b.ver("SELECT v FROM dbo.eventos WHERE id = 1 ORDER BY v"), "10;20");
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.eventos ADD CONSTRAINT pk_eventos PRIMARY KEY (id)"), 1505);
    b.verificar(&format!("[{}]", digests.join(",")));
    b.confere();
}

#[test]
fn chaves_ledger_validam_linhas_e_preservam_digests() {
    for (modo, opcoes) in [("inclusao", "LEDGER = ON (APPEND_ONLY = ON)"), ("atualizavel", "SYSTEM_VERSIONING = ON, LEDGER = ON")] {
        let b = Banco::novo(modo, &format!("CREATE TABLE dbo.t (id int NOT NULL, v int NULL, sobra int NULL) WITH ({opcoes})"));
        b.sql("INSERT dbo.t (id, v) VALUES (1, NULL), (2, NULL); ALTER TABLE dbo.t DROP COLUMN sobra");
        let mut digests = vec![b.digest()];
        let erro = |sql| b.erro(&mut b.sessao(), sql);
        assert_eq!(erro("ALTER TABLE dbo.t ADD PRIMARY KEY (v)"), 8111);
        assert_eq!(erro("ALTER TABLE dbo.t WITH NOCHECK ADD UNIQUE (v)"), 1505);
        assert_eq!(erro("ALTER TABLE dbo.t ADD UNIQUE (sobra)"), 1911);
        assert_eq!(erro("ALTER TABLE dbo.t ADD UNIQUE (ledger_start_sequence_number)"), 37512);
        confere_ddl(&b, "ALTER TABLE dbo.t ADD CONSTRAINT pk_t PRIMARY KEY CLUSTERED (id DESC)",
            "SELECT type FROM sys.indexes WHERE name = 'pk_t'", "", "1", &mut digests);
        assert_eq!(b.ver("SELECT CAST(is_descending_key AS int) FROM sys.index_columns WHERE object_id = OBJECT_ID('dbo.t') AND index_id = 1"), "1");
        assert_eq!(erro("ALTER TABLE dbo.t ADD CONSTRAINT i2 UNIQUE CLUSTERED (id)"), 1902);
        confere_ddl(&b, "ALTER TABLE dbo.t ADD CONSTRAINT uq_t UNIQUE NONCLUSTERED (id, v)",
            "SELECT type FROM sys.indexes WHERE name = 'uq_t'", "", "2", &mut digests);
        b.sql("CREATE TABLE dbo.ref_t (id int, v int, FOREIGN KEY (id, v) REFERENCES dbo.t(id, v))");
        assert_eq!(erro("ALTER TABLE dbo.t DROP CONSTRAINT uq_t"), 3725);
        b.sql("DROP TABLE dbo.ref_t");
        assert_eq!(erro("DROP INDEX uq_t ON dbo.t"), 3723);
        let b = reabre_e_restaura(&b, &digests);
        confere_ddl(&b, "ALTER TABLE dbo.t DROP CONSTRAINT uq_t", "SELECT type FROM sys.indexes WHERE name = 'uq_t'", "2", "", &mut digests);
        b.sql("CREATE TABLE dbo.ref_pk (id int REFERENCES dbo.t(id))");
        assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.t DROP CONSTRAINT pk_t"), 3725);
        b.sql("DROP TABLE dbo.ref_pk");
        confere_ddl(&b, "ALTER TABLE dbo.t DROP CONSTRAINT pk_t", "SELECT type FROM sys.indexes WHERE name = 'pk_t'", "1", "", &mut digests);
        if modo == "atualizavel" {
            // Sem a chave, UPDATE, DELETE, histórico e verificação continuam certos.
            b.sql("INSERT dbo.t (id, v) VALUES (3, 30); UPDATE dbo.t SET v = 31 WHERE id = 3; DELETE dbo.t WHERE id = 3");
            // A visão tem as quatro operações: INSERT, o par do UPDATE e o DELETE.
            assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.t_Ledger WHERE id = 3"), "4");
            b.confere();
            digests.push(b.digest());
        }
        let indice = "SELECT COUNT(*) FROM sys.indexes WHERE name = 'ix_v'";
        confere_ddl(&b, "CREATE INDEX ix_v ON dbo.t(v)", indice, "0", "1", &mut digests);
        confere_ddl(&b, "DROP INDEX ix_v ON dbo.t", indice, "1", "0", &mut digests);
        let b = reabre_e_restaura(&b, &digests);
        assert_eq!(b.ver("SELECT id FROM dbo.t ORDER BY id"), "1;2");
    }
    let b = Banco::novo("chave_historico", ATUALIZAVEL);
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.contas_hist ADD UNIQUE (id)"), 37375);
    assert_eq!(b.erro(&mut b.sessao(), "CREATE UNIQUE INDEX ix ON dbo.contas_hist(id)"), 37380);
}

#[test]
fn alternar_gatilho_de_ledger_so_de_inclusao_preserva_digests() {
    let b = Banco::novo("gatilho", INCLUSAO);
    b.sql("CREATE TABLE dbo.diario (id int NOT NULL)");
    b.sql("CREATE TRIGGER dbo.anotar ON dbo.eventos AFTER INSERT AS INSERT dbo.diario SELECT id FROM inserted");
    b.sql("INSERT dbo.eventos VALUES (1, 10)");
    let estado = "SELECT CAST(is_disabled AS int) FROM sys.triggers WHERE name = 'anotar'";
    let mut digests = vec![b.digest()];
    confere_ddl(&b, "ALTER TABLE dbo.eventos DISABLE TRIGGER anotar", estado, "0", "1", &mut digests);
    let b = reabre_e_restaura(&b, &digests);
    b.sql("INSERT dbo.eventos VALUES (2, 20)");
    assert_eq!(b.ver("SELECT id FROM dbo.diario ORDER BY id"), "1");
    assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.eventos ENABLE TRIGGER anotar, ausente"), 1088);
    confere_ddl(&b, "ALTER TABLE dbo.eventos ENABLE TRIGGER ALL", estado, "1", "0", &mut digests);
    let b = reabre_e_restaura(&b, &digests);
    b.sql("INSERT dbo.eventos VALUES (3, 30)");
    assert_eq!(b.ver("SELECT id FROM dbo.diario ORDER BY id"), "1;3");
    b.confere();
    let mut falhas = Vec::new();
    confere_acusa(&b, "gatilho", ("dbo", "eventos"), Some(|l| l[1] = SqlValue::I32(999)), &format!("[{}]", digests.join(",")), &mut falhas);
    assert!(falhas.is_empty(), "{falhas:?}");
}

#[test]
fn transferir_tabela_ledger_sem_alter_ledger_nao_muda_nada() {
    let b = Banco::novo("transferir_sem_alter_ledger", ATUALIZAVEL);
    b.sql("CREATE SCHEMA financeiro; CREATE USER operador WITHOUT LOGIN; \
        GRANT CONTROL ON OBJECT::dbo.contas TO operador; GRANT ALTER ON SCHEMA::financeiro TO operador; \
        INSERT dbo.contas VALUES (1, 100)");
    let digest = b.digest();
    let transacoes = b.ver(TRANSACOES);
    let ddl = "ALTER SCHEMA financeiro TRANSFER OBJECT::dbo.contas";
    let mut s = b.sessao();
    b.run(&mut s, "EXECUTE AS USER = 'operador'");
    assert_eq!(b.erro(&mut s, ddl), 262);
    b.run(&mut s, "REVERT");
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.tables WHERE object_id = OBJECT_ID('financeiro.contas')"), "0");
    assert_eq!(b.ver(TABELA), "1,100");
    assert_eq!(b.ver("SELECT COUNT(*) FROM sys.ledger_table_history WHERE operation_type = 2"), "0");
    assert_eq!(b.ver(TRANSACOES), transacoes);
    b.verificar(&digest);
}

#[test]
fn transferir_tabela_ledger_preserva_visao_historico_e_digests() {
    let b = Banco::novo("transferir", ATUALIZAVEL);
    b.sql("CREATE SCHEMA financeiro; CREATE USER leitor WITHOUT LOGIN; \
           GRANT SELECT ON dbo.contas TO leitor; GRANT SELECT ON dbo.contas_livro TO leitor; GRANT SELECT ON dbo.contas_hist TO leitor; \
           CREATE TABLE dbo.referencia (id int REFERENCES dbo.contas(id)); \
           INSERT dbo.contas VALUES (1, 100); UPDATE dbo.contas SET saldo = 200 WHERE id = 1");
    let mut digests = vec![b.digest()];
    let ddl = "ALTER SCHEMA financeiro TRANSFER OBJECT::dbo.contas";
    let mut s = b.sessao();
    b.run(&mut s, &format!("BEGIN TRAN; {ddl}; ROLLBACK; EXECUTE AS USER = 'leitor'; SELECT id FROM dbo.contas; REVERT"));
    confere_ddl(&b, ddl, "SELECT schema_name FROM sys.ledger_table_history WHERE operation_type_desc = 'RENAME' AND table_name = 'contas'", "", "financeiro", &mut digests);
    assert_eq!(b.ver(LIVRO), "1,100,INSERT;1,100,DELETE;1,200,INSERT");
    assert_eq!(b.ver(HISTORICO), "1,100");
    b.run(&mut s, "EXECUTE AS USER = 'leitor'");
    assert_eq!(b.erro(&mut s, "SELECT id FROM financeiro.contas"), 229);
    b.run(&mut s, "SELECT id FROM dbo.contas_livro; SELECT id FROM dbo.contas_hist; REVERT");
    assert_eq!(b.erro(&mut s, "INSERT dbo.contas_hist (id, saldo) VALUES (2, 200)"), 37361);
    let b = reabre_e_restaura(&b, &digests);
    b.sql("INSERT dbo.referencia VALUES (1); UPDATE financeiro.contas SET saldo = 300 WHERE id = 1");
    assert_eq!(b.ver(HISTORICO), "1,100;1,200");
    assert_eq!(b.erro(&mut b.sessao(), "DELETE financeiro.contas WHERE id = 1"), 547);
    b.confere();
    let mut falhas = Vec::new();
    confere_acusa(&b, "transferência", ("financeiro", "contas"), Some(|l| l[1] = SqlValue::I32(999)), &format!("[{}]", digests.join(",")), &mut falhas);
    assert!(falhas.is_empty(), "{falhas:?}");
}

/// Uma linha por regra medida no SQL Server 2025: o código na tabela comum e na Ledger, que recusa antes a troca de tipo base.
#[test]
fn alter_column_respeita_quem_depende_da_coluna() {
    for (modo, com) in [("comum", ""), ("ledger", " WITH (SYSTEM_VERSIONING = ON, LEDGER = ON)")] {
        let ledger = !com.is_empty();
        let b = Banco::novo(&format!("dependencia_{modo}"), &format!("CREATE TABLE dbo.t (id int NOT NULL CONSTRAINT pk PRIMARY KEY, \
            u nvarchar(10) COLLATE Latin1_General_CS_AS NOT NULL CONSTRAINT uq UNIQUE, k nvarchar(10) NOT NULL CONSTRAINT uq_k UNIQUE, \
            i nvarchar(10) NULL, inc nvarchar(10) NULL, d int NULL CONSTRAINT df DEFAULT 1, e nvarchar(10) NULL CONSTRAINT df_e DEFAULT 'x', \
            c nvarchar(10) NULL CONSTRAINT ck CHECK (c <> 'z'), f int NULL, n nvarchar(10) NULL, calc AS (UPPER(n)), \
            ch char(5) NULL, nc nchar(5) NULL, bi binary(5) NULL, dc decimal(5,2) NULL, oi int NULL, ov varchar(5) NULL){com}"));
        b.sql(&format!("CREATE TABLE dbo.r (k nvarchar(10) NOT NULL REFERENCES dbo.t(k)){com}"));
        b.sql("CREATE INDEX ix ON dbo.t(i) INCLUDE (inc); CREATE INDEX fil ON dbo.t(id) WHERE f > 0; \
            INSERT dbo.t (id, u, k, i, inc, c, f, n) VALUES (1, N'a', N'a', N'b', N'b', N'c', 1, N'd'), (2, N'b', N'b', N'b', N'b', N'c', 1, N'd')");
        b.sql("CREATE INDEX tam ON dbo.t(ch, nc, bi, dc); CREATE INDEX off ON dbo.t(oi, ov); ALTER INDEX off ON dbo.t DISABLE");
        let cs = "nvarchar(10) COLLATE Latin1_General_CS_AS";
        for (alter, muda_tipo) in [("id bigint NOT NULL".to_string(), true), ("d bigint NULL".into(), true),
            ("ch char(10) NULL".into(), true), ("nc nchar(10) NULL".into(), true), ("bi binary(10) NULL".into(), true),
            ("dc decimal(9,2) NULL".into(), true), ("oi bigint NULL".into(), true),
            ("u nvarchar(8) COLLATE Latin1_General_CS_AS NOT NULL".into(), true),
            ("u nvarchar(max) COLLATE Latin1_General_CS_AS NOT NULL".into(), false), ("u nvarchar(10) NOT NULL".into(), false),
            ("u nvarchar(10) COLLATE Latin1_General_CI_AS NOT NULL".into(), false), ("i nvarchar(10) NOT NULL".into(), false),
            ("inc nvarchar(max) NULL".into(), false), ("k nvarchar(20) NOT NULL".into(), false), ("f int NULL".into(), false),
            ("n nvarchar(10) NULL".into(), false)] {
            let esperado = if ledger && muda_tipo { 37391 } else { 4922 };
            assert_eq!(b.erro(&mut b.sessao(), &format!("ALTER TABLE dbo.t ALTER COLUMN {alter}")), esperado, "{modo}: {alter}");
        }
        assert_eq!(b.erro(&mut b.sessao(), "ALTER TABLE dbo.r ALTER COLUMN k nvarchar(20) NOT NULL"), 4922, "{modo}: FK filha");
        for alter in ["id int NOT NULL".to_string(), format!("u {cs} NOT NULL"), "u nvarchar(20) COLLATE Latin1_General_CS_AS NOT NULL".into(),
            "u nvarchar(20) COLLATE Latin1_General_CS_AS NULL".into(), "i nvarchar(20) NULL".into(), "inc nvarchar(20) NULL".into(),
            "e nvarchar(20) NULL".into(), "c nvarchar(20) NULL".into(), "ov varchar(20) NULL".into()] {
            b.sql(&format!("ALTER TABLE dbo.t ALTER COLUMN {alter}"));
        }
        assert_eq!(b.ver("SELECT id FROM dbo.t WHERE u = N'a'"), "1", "{modo}");
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"), "{modo}");
        if ledger { b.confere(); }
    }
}

#[test]
fn alter_column_ledger_preserva_collation_e_dependencias_do_historico() {
    let b = Banco::novo("alter_collation", "ALTER DATABASE Cofre COLLATE Latin1_General_CI_AS; \
        CREATE TABLE dbo.l (id int NOT NULL PRIMARY KEY, i nvarchar(10) NULL, \
        inc varchar(10) COLLATE Latin1_General_CS_AS NULL, m nvarchar(10) COLLATE Latin1_General_CS_AS NULL, \
        h nvarchar(10) COLLATE Latin1_General_CS_AS NULL, v varchar(10) COLLATE Latin1_General_CS_AS NULL, \
        c char(5) COLLATE Latin1_General_CS_AS NULL) \
        WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.lh), LEDGER = ON (LEDGER_VIEW = dbo.lv))");
    b.sql("CREATE INDEX ix_inc ON dbo.l(i) INCLUDE (inc); CREATE INDEX ix_h ON dbo.lh(h); \
        INSERT dbo.l VALUES (1, N'a', 'b', N'c', N'd', 'v', 'c'); UPDATE dbo.l SET m = N'e' WHERE id = 1");
    let mut digests = vec![b.digest()];
    for (alter, column, expected) in [
        ("inc varchar(20) COLLATE Latin1_General_CS_AS NULL", "inc", "20,Latin1_General_CS_AS"),
        ("m nvarchar(10) COLLATE database_default NULL", "m", "20,Latin1_General_CI_AS"),
        ("h nvarchar(20) COLLATE Latin1_General_CS_AS NULL", "h", "40,Latin1_General_CS_AS"),
        ("v varchar(20) NULL", "v", "20,Latin1_General_CI_AS"),
        ("c char(5) COLLATE Latin1_General_CI_AS NULL", "c", "5,Latin1_General_CI_AS"),
        ("m nvarchar(10) COLLATE Cyrillic_General_CI_AS NULL", "m", "20,Cyrillic_General_CI_AS"),
    ] {
        b.sql(&format!("ALTER TABLE dbo.l ALTER COLUMN {alter}"));
        let reaberto = Banco::abrir(b.copia());
        for banco in [&b, &reaberto] {
            for objeto in ["l", "lh", "lv"] {
                assert_eq!(banco.ver(&format!("SELECT max_length, collation_name FROM sys.columns \
                    WHERE object_id = OBJECT_ID('dbo.{objeto}') AND name = '{column}'")), expected);
            }
            banco.verificar(&format!("[{}]", digests.join(",")));
            assert!(banco.ver("DBCC CHECKDB").ends_with(",OK"));
        }
        b.confere();
        digests.push(b.digest());
    }
    for alter in ["inc varchar(20) NULL", "h nvarchar(20) NULL", "h nvarchar(20) COLLATE Latin1_General_CI_AS NULL"] {
        assert_eq!(b.erro(&mut b.sessao(), &format!("ALTER TABLE dbo.l ALTER COLUMN {alter}")), 4922, "{alter}");
    }
    for collation in ["Cyrillic_General_CI_AS", "Latin1_General_100_CI_AS_SC_UTF8"] {
        assert_eq!(b.erro(&mut b.sessao(), &format!("ALTER TABLE dbo.l ALTER COLUMN v varchar(20) COLLATE {collation} NULL")), 37391);
    }
    b.verificar(&format!("[{}]", digests.join(",")));
}

/// Medido no SQL Server 2025: a calculada continua assim na tabela e vira coluna comum no histórico.
#[test]
fn coluna_calculada_entra_no_historico_e_na_visao() {
    for (modo, opcoes) in [("atualizavel", "SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.h), LEDGER = ON"), ("inclusao", "LEDGER = ON (APPEND_ONLY = ON)")] {
        let b = Banco::novo(&format!("calculada_{modo}"), &format!("CREATE TABLE dbo.t (id int NOT NULL, n nvarchar(10) NULL, a int NULL, \
            d decimal(9,2) NULL, calc AS (UPPER(n)), p AS (a + 1) PERSISTED, m AS (a * d), s AS (n + N'x'), l AS (LEN(n)), \
            v AS (CONVERT(varchar(20), a))) WITH ({opcoes})"));
        b.sql("INSERT dbo.t (id, n, a, d) VALUES (1, N'a', 2, 1.50), (2, N'z', 3, 2.00)");
        let linha = "SELECT calc, p, m, s, l, v FROM";
        let antes = "A,3,3.00,ax,1,2";
        assert_eq!(b.ver(&format!("{linha} dbo.t WHERE id = 1")), antes);
        let mut digests = vec![b.digest()];
        if modo == "atualizavel" {
            b.sql("UPDATE dbo.t SET n = N'b', a = 4 WHERE id = 1; DELETE dbo.t WHERE id = 2");
            assert_eq!(b.ver(&format!("{linha} dbo.t")), "B,5,6.00,bx,1,4");
            assert_eq!(b.ver(&format!("{linha} dbo.h WHERE id = 1")), antes);
            assert_eq!(b.ver("SELECT calc FROM dbo.t_Ledger WHERE id = 1 ORDER BY ledger_transaction_id, ledger_sequence_number"), "A;A;B");
            assert_eq!(b.ver("SELECT SUM(CAST(is_computed AS int)) FROM sys.columns WHERE object_id = OBJECT_ID('dbo.h')"), "0");
            digests.push(b.digest());
        }
        assert_eq!(b.ver("SELECT SUM(CAST(is_computed AS int)) FROM sys.columns WHERE object_id = OBJECT_ID('dbo.t')"), "6");
        reabre_e_restaura(&b, &digests).confere();
        let tipos = format!("CREATE TABLE dbo.g (id int NOT NULL, a int, b bigint, s smallint, d decimal(9,2), m money, \
            c1 AS (a * d), c2 AS (a + d), c3 AS (a / d), c4 AS (d * d), c5 AS (d / d), c6 AS (b * d), c7 AS (s * d), \
            c8 AS (IIF(a > 1, a, d)), c9 AS (m * d), c10 AS (-d), c11 AS (ABS(d)), c12 AS (SIGN(d)), c13 AS (POWER(a, 1)), \
            c14 AS (CHECKSUM(a)), c15 AS (HASHBYTES('SHA2_256', 'x')), c16 AS (STR(a))) WITH ({})", opcoes.replace("dbo.h)", "dbo.g_h)"));
        b.sql(&tipos);
        assert_eq!(b.ver("SELECT precision, scale FROM sys.columns WHERE object_id = OBJECT_ID('dbo.g') AND name IN \
            ('c1','c2','c3','c4','c5','c6','c7','c8','c9','c10','c11','c12') ORDER BY column_id"),
            "20,2;13,2;22,10;19,4;21,12;29,2;15,2;12,2;29,6;9,2;9,2;9,2");
        b.sql("INSERT dbo.g (id, a, b, s, d, m) VALUES (1, 2000000000, 2000000000, 2, 9999999.99, 1)");
        let grandes = "SELECT c1, c2, c6, c8, c12, c13 FROM";
        let valores = "19999999980000000.00,2009999999.99,19999999980000000.00,2000000000.00,1.00,2000000000";
        assert_eq!(b.ver(&format!("{grandes} dbo.g")), valores);
        if modo == "atualizavel" {
            b.sql("UPDATE dbo.g SET id = 2");
            assert_eq!(b.ver(&format!("{grandes} dbo.g_h")), valores);
            assert_eq!(b.ver("SELECT c1 FROM dbo.g_Ledger WHERE id = 1 AND ledger_operation_type = 2"), "19999999980000000.00");
        }
        for expressao in ["GETDATE()", "SYSDATETIME()", "NEWID()", "RAND()", "CURRENT_TIMESTAMP"] {
            for persisted in ["", " PERSISTED"] {
                let ddl = format!("CREATE TABLE dbo.ruim (a int, calc AS ({expressao}){persisted}) WITH ({})", opcoes.replace("dbo.h)", "dbo.ruim_h)"));
                assert_eq!(b.erro(&mut b.sessao(), &ddl), 4936, "{modo}: {expressao}{persisted}");
            }
        }
        for expressao in ["CAST(a AS sql_variant)", "CAST(n AS xml)", "CONVERT(rowversion, a)"] {
            let ddl = format!("CREATE TABLE dbo.ruim (a int, n nvarchar(10), calc AS ({expressao})) WITH ({})", opcoes.replace("dbo.h)", "dbo.ruim_h)"));
            assert_eq!(b.erro(&mut b.sessao(), &ddl), 37379, "{modo}: {expressao}");
        }
        // Medidas no SQL Server 2025: determinismo de funções do usuário e de conversões texto/data.
        for funcao in ["dbo.pura(@a int) RETURNS int WITH SCHEMABINDING AS BEGIN RETURN @a + 1 END",
            "dbo.cadeia(@a int) RETURNS int WITH SCHEMABINDING AS BEGIN DECLARE @r int = dbo.pura(@a); RETURN @r END",
            "dbo.solta(@a int) RETURNS int AS BEGIN RETURN @a END",
            "dbo.relogio(@a int) RETURNS int WITH SCHEMABINDING AS BEGIN RETURN YEAR(GETDATE()) END",
            "dbo.leitora(@a int) RETURNS int WITH SCHEMABINDING AS BEGIN RETURN (SELECT COUNT(*) FROM dbo.g) END"] {
            b.sql(&format!("CREATE FUNCTION {funcao}"));
        }
        let criar = |nome: &str, expressao: &str| format!("CREATE TABLE dbo.{nome} (a int, v varchar(30), dt datetime, \
            [current_timestamp] int, calc AS ({expressao})) WITH ({})", opcoes.replace("dbo.h)", &format!("dbo.{nome}_h)")));
        for (i, expressao) in ["dbo.pura(a)", "dbo.cadeia(a)", "CONVERT(date, v, 112)", "CONVERT(datetime2, v, 126)",
            "TRY_CONVERT(date, v, 112)", "CONVERT(varchar(30), dt, 126)", "DATEPART(year, dt)", "RAND(a)", "[current_timestamp] + 1"]
            .into_iter().enumerate() {
            b.sql(&criar(&format!("bom{i}"), expressao));
        }
        for (numero, expressao) in [(4936, "dbo.solta(a)"), (4936, "dbo.relogio(a)"), (4934, "dbo.leitora(a)"),
            (4936, "CONVERT(date, v)"), (4936, "CAST(v AS datetime)"), (4936, "CONVERT(varchar(30), dt)"),
            (4936, "CONVERT(varchar(30), dt, 100)"), (4936, "DATENAME(month, dt)"), (4936, "DATEPART(weekday, dt)"),
            (4936, "DATEPART(week, dt)"), (4936, "DATEADD(day, 1, v)"), (4936, "DATEDIFF(day, v, dt)"), (4936, "YEAR(v)"),
            (4936, "ISDATE(v)"), (4936, "FORMAT(dt, 'd')"), (1789, "CHECKSUM(*)"), (4936, "ERROR_MESSAGE()"), (4936, "ERROR_NUMBER()"),
            (4936, "ERROR_LINE()"), (4936, "XACT_STATE()"), (4936, "@@SPID"), (4936, "@@TRANCOUNT"), (4936, "SERVERPROPERTY('Edition')"),
            (4936, "CONNECTIONPROPERTY('net_transport')"), (4936, "IS_MEMBER('db_owner')"), (4936, "COL_LENGTH('dbo.g', 'a')"),
            (4936, "TYPE_NAME(a)"), (4936, "OBJECTPROPERTY(a, 'IsTable')"), (4936, "DATABASEPROPERTYEX('master', 'Status')")] {
            assert_eq!(b.erro(&mut b.sessao(), &criar("ruim", expressao)), numero, "{modo}: {expressao}");
        }
        assert_eq!(b.erro(&mut b.sessao(), "CREATE TABLE dbo.ruim (a int, calc AS (CHECKSUM(*)))"), 1789);
        for ddl in ["DROP FUNCTION dbo.pura", "ALTER FUNCTION dbo.pura(@a int) RETURNS int WITH SCHEMABINDING AS BEGIN RETURN @a END",
            "DROP FUNCTION dbo.cadeia"] {
            assert_eq!(b.erro(&mut b.sessao(), ddl), 3729, "{modo}: {ddl}");
        }
        b.sql("CREATE SCHEMA outro");
        assert_eq!(b.erro(&mut b.sessao(), "EXEC sp_rename 'dbo.pura', 'nova'"), 15336, "{modo}");
        assert_eq!(b.erro(&mut b.sessao(), "ALTER SCHEMA outro TRANSFER dbo.pura"), 15348, "{modo}");
        b.sql("DROP FUNCTION dbo.solta");
    }
}

#[test]
fn ledger_recusa_estreitar_coluna_ou_mudar_tipo_base() {
    let b = Banco::novo("tipo_coluna", "CREATE TABLE dbo.eventos (v varchar(10) NULL) WITH (LEDGER = ON (APPEND_ONLY = ON)); \
        INSERT dbo.eventos VALUES ('1234567890')");
    let digest = b.digest();
    for tipo in ["varchar(8)", "nvarchar(20)"] {
        assert_eq!(b.erro(&mut b.sessao(), &format!("ALTER TABLE dbo.eventos ALTER COLUMN v {tipo} NULL")), 37391);
    }
    b.verificar(&digest);
}

#[test]
fn renomear_visao_ledger_registra_evento_e_preserva_digests() {
    let b = Banco::novo("rename_view", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100)");
    let antes = b.digest();
    b.verificar(&antes);
    let ddl = "EXEC sp_rename 'dbo.contas_livro', 'contas_copia'";
    let evento = "SELECT operation_type_desc, ledger_view_name FROM sys.ledger_table_history WHERE operation_type = 3";
    let mut s = b.sessao();
    b.run(&mut s, "BEGIN TRAN");
    b.run(&mut s, ddl);
    b.run(&mut s, "ROLLBACK");
    assert_eq!(b.ver(evento), "");
    assert_eq!(b.ver(LIVRO), "1,100,INSERT");
    b.sql(ddl);
    assert_eq!(b.ver(evento), "RENAME_VIEW,contas_copia");
    assert_eq!(b.ver(&LIVRO.replace("contas_livro", "contas_copia")), "1,100,INSERT");
    b.verificar(&format!("[{},{}]", antes, b.digest()));
}

#[test]
fn renomear_gatilho_de_ledger_so_de_inclusao() {
    let b = Banco::novo("rename_trigger", INCLUSAO);
    b.sql("CREATE TABLE dbo.diario (id int NOT NULL)");
    b.sql("CREATE TRIGGER dbo.anotar ON dbo.eventos AFTER INSERT AS INSERT dbo.diario SELECT id FROM inserted");
    b.sql("EXEC sp_rename 'dbo.anotar', 'anotar_evento'; INSERT dbo.eventos VALUES (1, 10)");
    assert_eq!(b.ver("SELECT name FROM sys.triggers"), "anotar_evento");
    assert_eq!(b.ver("SELECT id FROM dbo.diario"), "1");
    b.confere();
}

#[test]
fn insert_update_delete_gravam_historico_visao_e_passam_na_verificacao() {
    let b = Banco::novo("dml", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100), (2, 200)");
    assert_eq!(b.ver(HISTORICO), "");
    b.sql("UPDATE dbo.contas SET saldo = 80 WHERE id = 1");
    assert_eq!(b.ver(HISTORICO), "1,100");
    b.sql("DELETE dbo.contas WHERE id = 2");
    assert_eq!(b.ver(TABELA), "1,80");
    assert_eq!(b.ver(HISTORICO), "1,100;2,200");
    assert_eq!(b.ver(LIVRO), "1,100,INSERT;2,200,INSERT;1,100,DELETE;1,80,INSERT;2,200,DELETE");
    b.confere();
}

fn confere_delete(tag: &str, chave: &str, sql: &str, tabela: &str, historico: &str) {
    let b = Banco::novo(tag, &format!("CREATE TABLE dbo.contas (id int NOT NULL {chave}, saldo int NOT NULL) \
        WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.contas_hist), LEDGER = ON (LEDGER_VIEW = dbo.contas_livro))"));
    b.sql("INSERT dbo.contas VALUES (1, 10), (2, 20), (3, 30)");
    b.sql(sql);
    assert_eq!(b.ver(TABELA), tabela, "tabela");
    assert_eq!(b.ver("SELECT id, saldo FROM dbo.contas_hist ORDER BY id"), historico, "histórico");
    assert_eq!(b.ver("SELECT id, saldo FROM dbo.contas_livro WHERE ledger_operation_type = 2 ORDER BY id"), historico, "visão");
    b.confere();
}

#[test]
fn delete_com_chave_primaria_grava_historico() {
    confere_delete("del_pk", "PRIMARY KEY", "DELETE dbo.contas WHERE id = 2", "1,10;3,30", "2,20");
}

#[test]
fn delete_sem_chave_grava_historico() {
    confere_delete("del_heap", "", "DELETE dbo.contas WHERE id = 2", "1,10;3,30", "2,20");
}

#[test]
fn delete_de_varias_linhas_grava_historico() {
    for (tag, chave) in [("del_varias_pk", "PRIMARY KEY"), ("del_varias_heap", "")] {
        confere_delete(tag, chave, "DELETE dbo.contas", "", "1,10;2,20;3,30");
    }
}

#[test]
fn tabela_so_de_inclusao_recusa_update_delete_merge_e_truncate() {
    let b = Banco::novo("inclusao", INCLUSAO);
    b.sql("INSERT dbo.eventos VALUES (1, 10), (2, 20)");
    let (transacoes, digest) = (b.ver(TRANSACOES), b.digest());
    for (sql, numero) in [
        ("UPDATE dbo.eventos SET v = 0", 37359),
        ("DELETE dbo.eventos WHERE id = 1", 37359),
        ("EXEC sp_executesql N'DELETE dbo.eventos'", 37359),
        ("MERGE dbo.eventos AS t USING (SELECT 1 AS id) AS s ON t.id = s.id WHEN MATCHED THEN UPDATE SET v = 0;", 37359),
        ("TRUNCATE TABLE dbo.eventos", 37360),
    ] {
        assert_eq!(b.erro(&mut b.sessao(), sql), numero, "{sql}");
        assert_eq!(b.ver("SELECT id, v FROM dbo.eventos ORDER BY id"), "1,10;2,20", "{sql}");
        assert_eq!(b.ver(TRANSACOES), transacoes, "{sql}");
    }
    b.verificar(&digest);
    b.confere();
}

#[test]
fn digest_anterior_continua_valendo_depois_de_novas_gravacoes() {
    let b = Banco::novo("digest", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100)");
    let primeiro = b.digest();
    b.sql("UPDATE dbo.contas SET saldo = 80 WHERE id = 1");
    b.sql("INSERT dbo.contas VALUES (2, 200)");
    b.verificar(&primeiro);
    let segundo = b.digest();
    assert_ne!(primeiro, segundo);
    b.sql("DELETE dbo.contas WHERE id = 2");
    b.verificar(&primeiro);
    b.verificar(&segundo);
    b.verificar(&format!("[{primeiro},{segundo}]"));
}

/// A transação mais antiga confirma por último e altera o que a mais nova já confirmou.
#[test]
fn transacoes_cruzadas_passam_na_verificacao() {
    let b = Banco::novo("cruzadas", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 10), (2, 20)");
    let antes = b.digest();
    let mut antiga = b.sessao();
    b.run(&mut antiga, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 11 WHERE id = 1");
    b.sql("UPDATE dbo.contas SET saldo = 21 WHERE id = 2");
    b.run(&mut antiga, "UPDATE dbo.contas SET saldo = 22 WHERE id = 2; COMMIT");
    assert_eq!(b.ver(TABELA), "1,11;2,22");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.contas_hist WHERE ledger_end_transaction_id < ledger_start_transaction_id"), "1");
    b.confere();
    reabre_e_restaura(&b, &[antes, b.digest()]);
}

#[test]
fn ddl_em_transacoes_cruzadas_passa_na_verificacao() {
    let b = Banco::novo("ddl_cruzado", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 10)");
    let mut antiga = b.sessao();
    b.run(&mut antiga, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 11 WHERE id = 1");
    b.sql(INCLUSAO);
    b.run(&mut antiga, "EXEC sp_rename 'dbo.eventos.v', 'valor', 'COLUMN'");
    b.run(&mut antiga, "EXEC sp_rename 'dbo.eventos', 'fatos'; COMMIT");
    b.sql("INSERT dbo.fatos (id, valor) VALUES (1, 5)");
    b.confere();
    reabre_e_restaura(&b, &[b.digest()]);
}

#[test]
fn rollback_e_savepoint_nao_deixam_rastro() {
    let b = Banco::novo("rollback", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100), (2, 200)");
    let digest = b.digest();
    let estado = |b: &Banco| [TABELA, HISTORICO, LIVRO, TRANSACOES, BLOCOS].map(|sql| b.ver(sql));
    let antes = estado(&b);
    let mut s = b.sessao();
    b.run(&mut s, "BEGIN TRAN; INSERT dbo.contas VALUES (3, 300); UPDATE dbo.contas SET saldo = 1 WHERE id = 1; DELETE dbo.contas WHERE id = 2");
    b.run(&mut s, "ROLLBACK");
    assert_eq!(estado(&b), antes, "ROLLBACK");
    b.verificar(&digest);

    b.run(&mut s, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 111 WHERE id = 1; SAVE TRAN p; \
        INSERT dbo.contas VALUES (3, 300); UPDATE dbo.contas SET saldo = 1 WHERE id = 1; DELETE dbo.contas WHERE id = 2; ROLLBACK TRAN p; COMMIT");
    assert_eq!(b.ver(TABELA), "1,111;2,200");
    assert_eq!(b.ver(HISTORICO), "1,100");
    assert_eq!(b.ver(LIVRO), "1,100,INSERT;2,200,INSERT;1,100,DELETE;1,111,INSERT");
    b.verificar(&digest);
    b.confere();
}

/// Queda agora (e, na segunda cópia, outra durante a recuperação): dados certos, verificação passa e a cadeia continua.
#[track_caller]
fn confere_queda(b: &Banco, digest: &str, estado: &[String; 3]) {
    for durante_recuperacao in [false, true] {
        let dir = b.copia();
        if durante_recuperacao {
            let trava = dir.join("catalog.json.tmp");
            std::fs::create_dir(&trava).unwrap();
            let _ = Engine::open_with_buffer_pool(dir.clone(), 256);
            std::fs::remove_dir(trava).unwrap();
        }
        let caido = Banco::abrir(dir);
        assert_eq!([TABELA, HISTORICO, LIVRO].map(|sql| caido.ver(sql)), *estado, "recuperação: {durante_recuperacao}");
        caido.verificar(digest);
        caido.confere();
        caido.sql("INSERT dbo.contas VALUES (50, 500); UPDATE dbo.contas SET saldo = 501 WHERE id = 50; DELETE dbo.contas WHERE id = 50");
        caido.verificar(digest);
        caido.confere();
        // Segunda abertura: a cadeia continuada é relida do disco.
        let de_novo = Banco::abrir(caido.copia());
        de_novo.verificar(digest);
        de_novo.confere();
    }
}

#[test]
fn queda_depois_do_commit_recupera_e_continua_a_cadeia() {
    let b = Banco::novo("queda_commit", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100), (2, 200)");
    let digest = b.digest();
    b.sql("BEGIN TRAN; UPDATE dbo.contas SET saldo = 80 WHERE id = 1; DELETE dbo.contas WHERE id = 2; COMMIT");
    let estado = ["1,80", "1,100;2,200", "1,100,INSERT;2,200,INSERT;1,100,DELETE;1,80,INSERT;2,200,DELETE"].map(String::from);
    confere_queda(&b, &digest, &estado);
}

#[test]
fn queda_com_transacao_aberta_desfaz_e_continua_a_cadeia() {
    let b = Banco::novo("queda_aberta", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100), (2, 200)");
    let digest = b.digest();
    let mut s = b.sessao();
    b.run(&mut s, "BEGIN TRAN; INSERT dbo.contas VALUES (3, 300); UPDATE dbo.contas SET saldo = 80 WHERE id = 1; DELETE dbo.contas WHERE id = 2");
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let estado = ["1,100;2,200", "", "1,100,INSERT;2,200,INSERT"].map(String::from);
    confere_queda(&b, &digest, &estado);
    b.run(&mut s, "ROLLBACK");
}

/// Grava direto no armazenamento, sem passar pelo SQL: a linha `linha` de `tabela` é trocada por `estragar`, ou apagada.
fn adulterar(b: &Banco, tabela: (&str, &str), linha: usize, estragar: Option<fn(&mut Vec<SqlValue>)>) {
    let mut cat = b.engine.catalog.lock().unwrap();
    let chave = if tabela.0 == "sys" {
        cat.get_internal_table("Cofre", tabela.1).unwrap().storage_key.clone()
    } else {
        cat.storage_key_for("Cofre", tabela.0, tabela.1).unwrap()
    };
    let (rid, bruto) = cat.storage_ref().scan_rows_with_ids(&chave).unwrap().swap_remove(linha);
    match estragar {
        Some(estragar) => {
            let mut valores: Vec<SqlValue> = serde_json::from_slice(&bruto).unwrap();
            estragar(&mut valores);
            cat.storage().update_row(&chave, rid, serde_json::to_vec(&valores).unwrap()).unwrap();
        }
        None => assert!(cat.storage().delete_row(&chave, rid).unwrap()),
    }
    cat.storage().checkpoint().unwrap();
}

type Adulteracao = (&'static str, &'static str, Option<fn(&mut Vec<SqlValue>)>);

fn confere_acusa(b: &Banco, caso: &str, tabela: (&str, &str), estragar: Option<fn(&mut Vec<SqlValue>)>, digest: &str, falhas: &mut Vec<String>) {
    adulterar(b, tabela, 0, estragar);
    let sql = format!("EXEC sys.sp_verify_database_ledger N'{}'", digest.replace('\'', "''"));
    let numero = b.erro(&mut b.sessao(), &sql);
    println!("{caso}: erro {numero}: {}", b.ver(&sql));
    // 37366 raiz do bloco, 37367 encadeamento, 37371 versões de linha, 37392 digest ou correspondência.
    if ![37366, 37367, 37371, 37392].contains(&numero) { falhas.push(format!("{caso}: {numero}")); }
}

#[test]
fn adulteracao_por_fora_do_sql_faz_a_verificacao_falhar() {
    let casos: [Adulteracao; 6] = [
        ("linha da tabela", "contas", Some(|l| l[1] = SqlValue::I32(999))),
        ("linha do histórico", "contas_hist", Some(|l| l[1] = SqlValue::I32(999))),
        ("histórico apagado", "contas_hist", None),
        ("linha apagada", "contas", None),
        ("transação", "database_ledger_transactions", Some(|l| l[4] = SqlValue::String("outro".into()))),
        ("bloco", "database_ledger_blocks", Some(|l| l[1] = SqlValue::Bytes(vec![0; 32]))),
    ];
    let mut falhas = Vec::new();
    for (caso, nome, estragar) in casos {
        let b = Banco::novo("adulterar", ATUALIZAVEL);
        b.sql("INSERT dbo.contas VALUES (1, 100), (2, 200)");
        b.sql("UPDATE dbo.contas SET saldo = 80 WHERE id = 1");
        let digest = b.digest();
        b.verificar(&digest);
        let schema = if nome.starts_with("database_") { "sys" } else { "dbo" };
        confere_acusa(&b, caso, (schema, nome), estragar, &digest, &mut falhas);
    }
    assert!(falhas.is_empty(), "{falhas:?}");
}

#[test]
fn divergencia_so_de_indice_faz_a_verificacao_falhar() {
    let b = Banco::novo("indice", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100), (2, 200)");
    let digest = b.digest();
    {
        // A mesma linha é regravada em outra posição: o conteúdo confere, o índice aponta para a antiga.
        let mut cat = b.engine.catalog.lock().unwrap();
        let chave = cat.storage_key_for("Cofre", "dbo", "contas").unwrap();
        let (rid, bruto) = cat.storage_ref().scan_rows_with_ids(&chave).unwrap().swap_remove(0);
        assert!(cat.storage().delete_row(&chave, rid).unwrap());
        cat.storage().insert_row(&chave, bruto).unwrap();
        cat.storage().checkpoint().unwrap();
    }
    let sql = format!("EXEC sys.sp_verify_database_ledger N'{}'", digest.replace('\'', "''"));
    assert_eq!(b.erro(&mut b.sessao(), &sql), 824, "{}", b.ver(&sql));
}

#[test]
fn insert_por_lista_select_e_merge_grava_e_recusa_valor_em_coluna_gerada() {
    let b = Banco::novo("insert_formas", ATUALIZAVEL);
    b.sql("CREATE TABLE dbo.fonte (id int NOT NULL, saldo int NOT NULL); INSERT dbo.fonte VALUES (2, 200)");
    b.sql("INSERT dbo.contas (saldo, id) VALUES (100, 1)");
    b.sql("INSERT dbo.contas SELECT id, saldo FROM dbo.fonte");
    b.sql("MERGE dbo.contas AS t USING (SELECT 3 AS id) AS s ON t.id = s.id WHEN NOT MATCHED THEN INSERT (id, saldo) VALUES (s.id, 300);");
    for sql in [
        "INSERT dbo.contas (id, saldo, ledger_start_transaction_id) VALUES (4, 400, 1)",
        "MERGE dbo.contas AS t USING (SELECT 4 AS id) AS s ON t.id = s.id WHEN NOT MATCHED THEN INSERT (id, saldo, ledger_start_sequence_number) VALUES (s.id, 400, 1);",
    ] {
        assert_eq!(b.erro(&mut b.sessao(), sql), 13537, "{sql}");
    }
    assert_eq!(b.ver(TABELA), "1,100;2,200;3,300");
    assert_eq!(b.ver(LIVRO), "1,100,INSERT;2,200,INSERT;3,300,INSERT");
    b.confere();

    let b = Banco::novo("merge_inclusao", INCLUSAO);
    b.sql("MERGE dbo.eventos AS t USING (SELECT 1 AS id) AS s ON t.id = s.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, 10);");
    assert_eq!(b.ver("SELECT id, v FROM dbo.eventos"), "1,10");
    b.confere();
}

#[test]
fn colunas_geradas_ficam_ocultas_no_asterisco_e_respondem_pelo_nome() {
    let b = Banco::novo("ocultas", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100)");
    b.sql("CREATE VIEW dbo.tudo AS SELECT * FROM dbo.contas");
    b.sql("CREATE VIEW dbo.nomeadas AS SELECT id, ledger_start_transaction_id, ledger_end_transaction_id, \
        ledger_start_sequence_number, ledger_end_sequence_number FROM dbo.contas");
    const NOMES: &str = "COUNT(ledger_start_transaction_id), COUNT(ledger_end_transaction_id), \
        COUNT(ledger_start_sequence_number), COUNT(ledger_end_sequence_number)";

    assert_eq!(b.ver("SELECT * FROM (VALUES (7)) x(n) CROSS APPLY (SELECT * FROM dbo.contas) a"), "7,1,100");
    assert_eq!(b.ver("WITH c AS (SELECT * FROM dbo.contas) SELECT * FROM c"), "1,100");
    assert_eq!(b.ver("SELECT * FROM dbo.tudo"), "1,100");

    let apply = "FROM (VALUES (7)) x(n) CROSS APPLY (SELECT ledger_start_transaction_id, ledger_end_transaction_id, \
        ledger_start_sequence_number, ledger_end_sequence_number FROM dbo.contas) a";
    for consulta in [
        format!("SELECT {NOMES} {apply}"),
        format!("WITH c AS (SELECT ledger_start_transaction_id, ledger_end_transaction_id, ledger_start_sequence_number, \
            ledger_end_sequence_number FROM dbo.contas) SELECT {NOMES} FROM c"),
        format!("SELECT {NOMES} FROM dbo.nomeadas"),
    ] {
        // Linha atual: início preenchido e fim nulo.
        assert_eq!(b.ver(&consulta), "1,0,1,0", "{consulta}");
    }

    let colunas = |tabela: &str| b.ver(&format!("SELECT name FROM sys.columns WHERE object_id = OBJECT_ID('{tabela}') ORDER BY column_id"));
    b.sql("SELECT * INTO dbo.copia FROM dbo.contas");
    assert_eq!(colunas("dbo.copia"), "id;saldo");
    assert_eq!(b.ver("SELECT * FROM dbo.copia"), "1,100");
    b.sql("CREATE TABLE dbo.destino (id int, saldo int); INSERT dbo.destino SELECT * FROM dbo.contas");
    assert_eq!(b.ver("SELECT * FROM dbo.destino"), "1,100");
}

// Os casos abaixo carregam as linhas por SELECT INTO num banco Ledger, sem passar pelo caminho do INSERT.
// Cobrem UPDATE, DELETE, digest, ROLLBACK, queda e adulteração.

struct Semeado {
    b: Banco,
    historico: String,
}

impl Semeado {
    /// Tabela atualizável sem chave, com (1,100), (2,200) e (3,300).
    fn novo(tag: &str) -> Self {
        let b = Banco::abrir(pasta(tag));
        let mut s = b.engine.new_session();
        b.run(&mut s, "CREATE TABLE dbo.fonte (id int NOT NULL, saldo int NOT NULL); INSERT dbo.fonte VALUES (1, 100), (2, 200), (3, 300)");
        b.run(&mut s, "CREATE DATABASE Cofre WITH LEDGER = ON");
        b.run(&mut b.sessao(), "SELECT id, saldo INTO dbo.contas FROM master.dbo.fonte");
        let historico = format!("dbo.{}", b.ver("SELECT name FROM sys.tables WHERE name LIKE 'MSSQL_TemporalHistoryFor%'"));
        Self { b, historico }
    }

    fn estado(b: &Banco, historico: &str) -> [String; 3] {
        [TABELA.to_string(), format!("SELECT id, saldo FROM {historico} ORDER BY ledger_end_transaction_id, ledger_end_sequence_number, id"),
            "SELECT id, saldo, ledger_operation_type_desc FROM dbo.contas_Ledger ORDER BY ledger_transaction_id, ledger_sequence_number".into()]
            .map(|sql| b.ver(&sql))
    }

    fn ver(&self) -> [String; 3] {
        Self::estado(&self.b, &self.historico)
    }
}

const CARGA: &str = "1,100,INSERT;2,200,INSERT;3,300,INSERT";

#[test]
fn semeado_update_e_delete_gravam_historico_e_passam_na_verificacao() {
    let s = Semeado::novo("s_dml");
    assert_eq!(s.ver(), ["1,100;2,200;3,300", "", CARGA].map(String::from));
    s.b.confere();
    s.b.sql("UPDATE dbo.contas SET saldo = 80 WHERE id = 1");
    s.b.sql("DELETE dbo.contas WHERE id = 2");
    assert_eq!(s.ver(), ["1,80;3,300", "1,100;2,200", &format!("{CARGA};1,100,DELETE;1,80,INSERT;2,200,DELETE")].map(String::from));
    s.b.confere();
    s.b.sql("DELETE dbo.contas");
    assert_eq!(s.ver()[..2], ["", "1,100;2,200;1,80;3,300"].map(String::from));
    s.b.confere();
}

// Append-only não dá para semear (SELECT INTO cria tabela atualizável): só a recusa, com a tabela vazia.
#[test]
fn semeado_tabela_so_de_inclusao_vazia_recusa_update_delete_merge_e_truncate() {
    let b = Banco::novo("s_inclusao", INCLUSAO);
    let transacoes = b.ver(TRANSACOES);
    for (sql, numero) in [
        ("UPDATE dbo.eventos SET v = 0", 37359),
        ("DELETE dbo.eventos WHERE id = 1", 37359),
        ("EXEC sp_executesql N'DELETE dbo.eventos'", 37359),
        ("MERGE dbo.eventos AS t USING (SELECT 1 AS id) AS s ON t.id = s.id WHEN MATCHED THEN UPDATE SET v = 0;", 37359),
        ("TRUNCATE TABLE dbo.eventos", 37360),
    ] {
        assert_eq!(b.erro(&mut b.sessao(), sql), numero, "{sql}");
        assert_eq!(b.ver("SELECT id, v FROM dbo.eventos"), "", "{sql}");
        assert_eq!(b.ver(TRANSACOES), transacoes, "{sql}");
    }
}

#[test]
fn semeado_digest_anterior_continua_valendo() {
    let s = Semeado::novo("s_digest");
    let primeiro = s.b.digest();
    s.b.sql("UPDATE dbo.contas SET saldo = 80 WHERE id = 1");
    s.b.verificar(&primeiro);
    let segundo = s.b.digest();
    assert_ne!(primeiro, segundo);
    s.b.sql("DELETE dbo.contas WHERE id = 2");
    s.b.verificar(&primeiro);
    s.b.verificar(&segundo);
    s.b.verificar(&format!("[{primeiro},{segundo}]"));
}

#[test]
fn semeado_rollback_e_savepoint_nao_deixam_rastro() {
    let s = Semeado::novo("s_rollback");
    let digest = s.b.digest();
    let tudo = || (s.ver(), s.b.ver(TRANSACOES), s.b.ver(BLOCOS));
    let antes = tudo();
    let mut sessao = s.b.sessao();
    s.b.run(&mut sessao, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 1 WHERE id = 1; DELETE dbo.contas WHERE id = 2");
    s.b.run(&mut sessao, "ROLLBACK");
    assert_eq!(tudo(), antes, "ROLLBACK");
    s.b.verificar(&digest);
    s.b.confere();

    s.b.run(&mut sessao, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 111 WHERE id = 1; SAVE TRAN p; \
        UPDATE dbo.contas SET saldo = 1 WHERE id = 1; DELETE dbo.contas WHERE id = 2; ROLLBACK TRAN p; COMMIT");
    let estado = s.ver();
    assert_eq!(estado[1], "1,100");
    assert_eq!(estado[2], format!("{CARGA};1,100,DELETE;1,111,INSERT"));
    assert_eq!(s.b.ver(TABELA), "1,111;2,200;3,300");
    s.b.verificar(&digest);
    s.b.confere();
}

fn semeado_queda(s: &Semeado, digest: &str, estado: &[String; 3]) {
    for durante_recuperacao in [false, true] {
        let dir = s.b.copia();
        if durante_recuperacao {
            let trava = dir.join("catalog.json.tmp");
            std::fs::create_dir(&trava).unwrap();
            let _ = Engine::open_with_buffer_pool(dir.clone(), 256);
            std::fs::remove_dir(trava).unwrap();
        }
        let caido = Banco::abrir(dir);
        assert_eq!(Semeado::estado(&caido, &s.historico), *estado, "recuperação: {durante_recuperacao}");
        caido.verificar(digest);
        caido.confere();
        caido.sql("UPDATE dbo.contas SET saldo = 301 WHERE id = 3; DELETE dbo.contas WHERE id = 3");
        caido.verificar(digest);
        caido.confere();
        let de_novo = Banco::abrir(caido.copia());
        de_novo.verificar(digest);
        de_novo.confere();
    }
}

#[test]
fn semeado_queda_depois_do_commit() {
    let s = Semeado::novo("s_queda_commit");
    let digest = s.b.digest();
    s.b.sql("BEGIN TRAN; UPDATE dbo.contas SET saldo = 80 WHERE id = 1; DELETE dbo.contas WHERE id = 2; COMMIT");
    let estado = ["1,80;3,300", "1,100;2,200", &format!("{CARGA};1,100,DELETE;1,80,INSERT;2,200,DELETE")].map(String::from);
    semeado_queda(&s, &digest, &estado);
}

#[test]
fn semeado_queda_com_transacao_aberta() {
    let s = Semeado::novo("s_queda_aberta");
    let digest = s.b.digest();
    let mut sessao = s.b.sessao();
    s.b.run(&mut sessao, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 80 WHERE id = 1; DELETE dbo.contas WHERE id = 2");
    s.b.engine.wal.lock().unwrap().flush().unwrap();
    s.b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let estado = ["1,100;2,200;3,300", "", CARGA].map(String::from);
    semeado_queda(&s, &digest, &estado);
    s.b.run(&mut sessao, "ROLLBACK");
}

#[test]
fn semeado_adulteracao_faz_a_verificacao_falhar() {
    let casos: [Adulteracao; 6] = [
        ("linha da tabela", "contas", Some(|l| l[1] = SqlValue::I32(999))),
        ("linha do histórico", "historico", Some(|l| l[1] = SqlValue::I32(999))),
        ("histórico apagado", "historico", None),
        ("linha apagada", "contas", None),
        ("transação", "database_ledger_transactions", Some(|l| l[4] = SqlValue::String("outro".into()))),
        ("bloco", "database_ledger_blocks", Some(|l| l[1] = SqlValue::Bytes(vec![0; 32]))),
    ];
    let mut falhas = Vec::new();
    for (caso, alvo, estragar) in casos {
        let s = Semeado::novo("s_adulterar");
        s.b.sql("UPDATE dbo.contas SET saldo = 80 WHERE id = 1");
        let digest = s.b.digest();
        s.b.verificar(&digest);
        let tabela = match alvo {
            "contas" => ("dbo", "contas"),
            "historico" => ("dbo", &s.historico["dbo.".len()..]),
            interna => ("sys", interna),
        };
        confere_acusa(&s.b, caso, tabela, estragar, &digest, &mut falhas);
    }
    assert!(falhas.is_empty(), "{falhas:?}");
}

#[test]
fn historico_ledger_aceita_indice_comum_e_o_mantem() {
    let b = Banco::novo("indice_historico", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100); UPDATE dbo.contas SET saldo = 200 WHERE id = 1");
    b.sql("CREATE INDEX ix_saldo ON dbo.contas_hist(saldo)");
    b.sql("UPDATE dbo.contas SET saldo = 300 WHERE id = 1");
    let busca = "SELECT saldo FROM dbo.contas_hist WITH (INDEX(ix_saldo)) WHERE saldo = 200";
    assert_eq!(b.ver(busca), "200");
    b.sql("ALTER INDEX ix_saldo ON dbo.contas_hist REBUILD");
    b.sql("BEGIN TRAN; UPDATE dbo.contas SET saldo = 400 WHERE id = 1; ROLLBACK");
    let conta = |b: &Banco, dica: &str| b.ver(&format!("SELECT COUNT(*) FROM dbo.contas_hist {dica} WHERE saldo >= 0"));
    assert_eq!(b.ver(&busca.replace("200", "300")), "");
    assert_eq!([conta(&b, "WITH (INDEX(ix_saldo))"), conta(&b, "")], ["2", "2"]);
    assert!(b.ver("DBCC CHECKDB").ends_with(",OK"));
    b.sql("EXEC sp_rename 'dbo.contas_hist.ix_saldo', 'ix_novo', 'INDEX'");
    assert_eq!(b.erro(&mut b.sessao(), "CREATE UNIQUE INDEX u ON dbo.contas_hist(id)"), 37380);
    // Queda: uma alteração confirmada e outra em transação aberta.
    b.sql("UPDATE dbo.contas SET saldo = 500 WHERE id = 1");
    let mut s = b.sessao();
    b.run(&mut s, "BEGIN TRAN; UPDATE dbo.contas SET saldo = 600 WHERE id = 1");
    b.engine.wal.lock().unwrap().flush().unwrap();
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let caido = Banco::abrir(b.copia());
    b.run(&mut s, "ROLLBACK");
    let busca = busca.replace("ix_saldo", "ix_novo");
    assert_eq!(caido.ver(&busca.replace("200", "300")), "300");
    assert_eq!(caido.ver(&busca.replace("200", "500")), "");
    assert_eq!([conta(&caido, "WITH (INDEX(ix_novo))"), conta(&caido, "")], ["3", "3"]);
    assert!(caido.ver("DBCC CHECKDB").ends_with(",OK"));
    caido.confere();
    caido.sql("DROP INDEX ix_novo ON dbo.contas_hist");
}

#[test]
fn ledger_removida_aceita_indice_e_recusa_o_resto() {
    let b = Banco::novo("indice_removida", ATUALIZAVEL);
    b.sql("INSERT dbo.contas VALUES (1, 100); UPDATE dbo.contas SET saldo = 200 WHERE id = 1; DROP TABLE dbo.contas");
    let [tabela, historico] = ["MSSQL_DroppedLedgerTable_", "MSSQL_DroppedLedgerHistory_"]
        .map(|p| b.ver(&format!("SELECT name FROM sys.tables WHERE name LIKE '{p}%'")));
    let linhas = |b: &Banco| [&tabela, &historico].map(|n| b.ver(&format!("SELECT id, saldo FROM dbo.[{n}]")));
    let antes = linhas(&b);
    for (nome, removida) in [(&tabela, true), (&historico, false)] {
        let t = format!("dbo.[{nome}]");
        let erro = |sql: String| b.erro(&mut b.sessao(), &sql);
        assert_eq!(erro(format!("CREATE UNIQUE INDEX u ON {t}(id)")), if removida { 0 } else { 37380 });
        b.sql(&format!("CREATE INDEX ix ON {t}(saldo); ALTER INDEX ix ON {t} REBUILD; ALTER INDEX ix ON {t} DISABLE"));
        b.sql(&format!("EXEC sp_rename '{t}.ix', 'iy', 'INDEX'; DROP INDEX iy ON {t}"));
        for (comando, codigo) in [("ADD CHECK (id > 0)", 37375), ("ADD UNIQUE (id)", 37375), ("ADD z int NULL", 13550)] {
            assert_eq!(erro(format!("ALTER TABLE {t} {comando}")), if removida { 37427 } else { codigo }, "{comando}");
        }
        assert_eq!(erro(format!("ALTER TABLE {t} DISABLE TRIGGER ALL")), if removida { 37427 } else { 0 });
        assert_eq!(erro(format!("TRUNCATE TABLE {t}")), 13545);
        assert_eq!(erro(format!("DELETE {t}")), if removida { 37440 } else { 37361 });
    }
    let pk = b.ver(&format!("SELECT name FROM sys.indexes WHERE object_id = OBJECT_ID('dbo.[{tabela}]') AND is_primary_key = 1"));
    assert_eq!(b.erro(&mut b.sessao(), &format!("DROP INDEX [{pk}] ON dbo.[{tabela}]")), 3723);
    for b in [&b, &Banco::abrir(b.copia())] {
        assert_eq!(linhas(b), antes);
        assert!(b.ver("DBCC CHECKDB").ends_with(",OK"));
        b.confere();
    }
}

#[test]
fn historico_ledger_ativo_ignora_disable_trigger_all() {
    let b = Banco::novo("gatilho_historico", ATUALIZAVEL);
    b.sql("ALTER TABLE dbo.contas_hist DISABLE TRIGGER ALL");
    b.confere();
}
