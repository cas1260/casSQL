//! Índices desabilitados: comportamento medido no SQL Server 2025.

use cassql_exec::{Engine, ExecResult, SessionState};
use std::path::{Path, PathBuf};

struct Pasta(PathBuf);

impl Pasta {
    fn nova() -> Self {
        Self(std::env::temp_dir().join(format!("cassql_indice_desabilitado_{}", uuid::Uuid::new_v4())))
    }

    fn abrir(&self) -> Banco {
        let engine = Engine::open(self.0.clone()).unwrap();
        let sessao = engine.new_session();
        Banco { engine, sessao }
    }

    fn queda(&self) -> Self {
        fn copiar(de: &Path, para: &Path) {
            std::fs::create_dir_all(para).unwrap();
            for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
                let destino = para.join(item.file_name());
                if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
            }
        }
        let copia = Self::nova();
        copiar(&self.0, &copia.0);
        copia
    }
}

impl Drop for Pasta {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

struct Banco {
    engine: Engine,
    sessao: SessionState,
}

impl Banco {
    #[track_caller]
    fn run(&mut self, sql: &str) -> ExecResult {
        self.engine.execute_in_session_strict(&mut self.sessao, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    #[track_caller]
    fn erro(&mut self, sql: &str, numero: i32) {
        let e = self.engine.execute_in_session_strict(&mut self.sessao, sql).expect_err(sql);
        assert_eq!(cassql_exec::classify_error(&e).0, numero, "{sql}: {e}");
    }

    fn ver(&mut self, sql: &str) -> String {
        self.run(sql).rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";")
    }

    fn indices(&mut self, tabela: &str) -> String {
        self.ver(&format!("SELECT name, CAST(is_disabled AS int) FROM sys.indexes WHERE object_id = OBJECT_ID('{tabela}') AND name IS NOT NULL ORDER BY name"))
    }

    fn fks(&mut self) -> String {
        self.ver("SELECT name, CAST(is_disabled AS int), CAST(is_not_trusted AS int) FROM sys.foreign_keys ORDER BY name")
    }

    #[track_caller]
    fn checkdb(&mut self) {
        let resultado = self.ver("DBCC CHECKDB");
        assert!(resultado.ends_with(",OK"), "{resultado}");
    }
}

const MEDIDA: &str = "CREATE TABLE dbo.p (id int NOT NULL CONSTRAINT pk_p PRIMARY KEY, u int NOT NULL CONSTRAINT uq_p UNIQUE, a int NULL, b int NULL);
    CREATE INDEX ix_a ON dbo.p(a); CREATE UNIQUE INDEX ux_b ON dbo.p(b);
    CREATE TABLE dbo.f (id int NOT NULL PRIMARY KEY, pu int NULL CONSTRAINT fk_u REFERENCES dbo.p(u), pp int NULL CONSTRAINT fk_p REFERENCES dbo.p(id));
    INSERT dbo.p VALUES (1,1,1,1),(2,2,2,2); INSERT dbo.f VALUES (1,1,1)";

#[test]
fn nome_dicas_reorganize_rename_create_e_drop() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run(MEDIDA);
    assert!(!b.engine.has_new_features(None));
    assert_ne!(std::fs::read(pasta.0.join("catalog.json")).unwrap()[0], 0xFF);
    b.erro("ALTER INDEX nada ON dbo.p DISABLE", 2727);
    b.erro("ALTER INDEX ix_a ON dbo.nada DISABLE", 1088);
    b.run("ALTER INDEX IX_A ON dbo.p DISABLE; ALTER INDEX ix_a ON dbo.p DISABLE");
    assert!(b.engine.has_new_features(None));
    assert_eq!(std::fs::read(pasta.0.join("catalog.json")).unwrap()[0], 0xFF);
    assert_eq!(b.ver("SELECT a FROM dbo.p WHERE a = 1"), "1");
    for sql in ["SELECT a FROM dbo.p WITH (INDEX(ix_a)) WHERE a = 1",
        "SELECT a FROM dbo.p WITH (INDEX = ix_a)", "SELECT a FROM dbo.p WITH (INDEX(uq_p, [ix_a]), NOLOCK)",
        "SELECT p.a FROM dbo.p p WITH (INDEX(ix_a)) JOIN dbo.f f ON f.pp = p.id"] {
        b.erro(sql, 315);
    }
    let id = b.ver("SELECT index_id FROM sys.indexes WHERE name = 'ix_a'");
    b.erro(&format!("SELECT a FROM dbo.p WITH (INDEX({id}))"), 315);
    b.erro("ALTER INDEX ix_a ON dbo.p REORGANIZE", 1973);
    b.erro("ALTER INDEX ix_a ON dbo.p SET (IGNORE_DUP_KEY = OFF)", 1973);
    b.run("ALTER INDEX ALL ON dbo.p REORGANIZE; EXEC sp_rename 'dbo.p.ix_a', 'ix_a2', 'INDEX'");
    assert_eq!(b.ver("SELECT INDEXPROPERTY(OBJECT_ID('dbo.p'), 'ix_a2', 'IsDisabled')"), "1");
    b.erro("CREATE INDEX ix_a2 ON dbo.p(a) WITH (DROP_EXISTING = OFF)", 1913);
    b.run("CREATE INDEX ix_a2 ON dbo.p(a) WITH (FILLFACTOR = 80, DROP_EXISTING = ON)");
    assert_eq!(b.ver("SELECT INDEXPROPERTY(OBJECT_ID('dbo.p'), 'ix_a2', 'IsDisabled')"), "0");
    b.run("ALTER INDEX ix_a2 ON dbo.p DISABLE; DROP INDEX ix_a2 ON dbo.p");
    assert_eq!(b.ver("SELECT INDEXPROPERTY(OBJECT_ID('dbo.p'), 'ix_a2', 'IsDisabled')"), "NULL");
    b.run("CREATE TABLE #t(a int); CREATE INDEX ix ON #t(a)");
    b.erro("ALTER INDEX ix ON #t DISABLE", 40517);
    b.checkdb();
}

#[test]
fn chave_unica_desabilitada_so_volta_sem_duplicatas() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run(MEDIDA);
    b.erro("INSERT dbo.p VALUES (3,3,3,1)", 2601);
    b.run("ALTER INDEX ux_b ON dbo.p DISABLE; INSERT dbo.p VALUES (3,3,3,1); UPDATE dbo.p SET b = 1 WHERE id = 2");
    b.run("ALTER TABLE dbo.p SET (LOCK_ESCALATION = AUTO)");
    for sql in ["ALTER INDEX ux_b ON dbo.p REBUILD", "ALTER INDEX ALL ON dbo.p REBUILD", "ALTER TABLE dbo.p REBUILD",
        "CREATE UNIQUE INDEX ux_b ON dbo.p(b) WITH (DROP_EXISTING = ON)"] {
        b.erro(sql, 1505);
        assert_eq!(b.indices("dbo.p"), "ix_a,0;pk_p,0;uq_p,0;ux_b,1");
    }
    b.run("UPDATE dbo.p SET b = id; ALTER INDEX ux_b ON dbo.p REBUILD");
    b.erro("INSERT dbo.p VALUES (4,4,4,1)", 2601);
    b.run("ALTER INDEX ux_b ON dbo.p DISABLE; CREATE UNIQUE INDEX ux_b ON dbo.p(a) WITH (DROP_EXISTING = ON)");
    b.erro("INSERT dbo.p VALUES (4,4,1,4)", 2601);
    b.run("CREATE UNIQUE INDEX filtrado ON dbo.p(a) WHERE b > 2; ALTER INDEX filtrado ON dbo.p DISABLE;
        INSERT dbo.p VALUES (4,4,4,2); ALTER INDEX filtrado ON dbo.p REBUILD");
    b.checkdb();
}

#[test]
fn restricoes_e_fks_cascateiam_sem_religar_as_fks() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run(MEDIDA);
    let r = b.run("ALTER INDEX uq_p ON dbo.p DISABLE");
    assert_eq!(r.info_messages, ["Warning: Foreign key 'fk_u' on table 'f' referencing table 'p' was disabled as a result of disabling the index 'uq_p'."]);
    assert_eq!(b.fks(), "fk_p,0,0;fk_u,1,1");
    b.run("INSERT dbo.p VALUES (5,1,5,5); INSERT dbo.f VALUES (2,99,1)");
    b.erro("ALTER TABLE dbo.f CHECK CONSTRAINT fk_u", 4916);
    b.run("DELETE dbo.p WHERE id = 5; DELETE dbo.f WHERE id = 2; ALTER INDEX uq_p ON dbo.p REBUILD");
    assert_eq!(b.fks(), "fk_p,0,0;fk_u,1,1");
    b.run("ALTER TABLE dbo.f WITH CHECK CHECK CONSTRAINT fk_u");
    assert_eq!(b.fks(), "fk_p,0,0;fk_u,0,0");
    b.erro("INSERT dbo.f VALUES (2,99,1)", 547);
    b.run("CREATE TABLE h (id int NOT NULL CONSTRAINT pk_h PRIMARY KEY NONCLUSTERED, a int NULL); CREATE INDEX ix_h ON h(a);
        ALTER INDEX ALL ON h DISABLE; INSERT h VALUES (1,1),(1,2)");
    assert_eq!(b.indices("h"), "ix_h,1;pk_h,1");
    assert_eq!(b.ver("SELECT * FROM h ORDER BY a"), "1,1;1,2");
    b.erro("ALTER TABLE h REBUILD", 1505);
    b.run("DELETE h; ALTER TABLE h REBUILD; INSERT h VALUES (1,1)");
    assert_eq!(b.indices("h"), "ix_h,0;pk_h,0");
    b.erro("INSERT h VALUES (1,2)", 2627);
    b.checkdb();
}

#[test]
fn clustered_bloqueia_acesso_e_rebuild_individual_nao_religa_outros() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run(MEDIDA);
    let r = b.run("ALTER INDEX pk_p ON dbo.p DISABLE");
    for nome in ["uq_p", "ix_a", "ux_b"] {
        assert!(r.info_messages.contains(&format!("Warning: Index '{nome}' on table 'p' was disabled as a result of disabling the clustered index on the table.")));
    }
    assert_eq!(b.fks(), "fk_p,1,1;fk_u,1,1");
    assert_eq!(b.indices("dbo.p"), "ix_a,1;pk_p,1;uq_p,1;ux_b,1");
    for (sql, numero) in [("SELECT * FROM dbo.p", 8655), ("SELECT a FROM dbo.p WHERE id = 1", 8655),
        ("INSERT dbo.p VALUES (9,9,9,9)", 8655), ("DELETE dbo.p", 8655), ("UPDATE dbo.p SET a = 9", 8655),
        ("ALTER INDEX ix_a ON dbo.p REBUILD", 1987), ("CREATE INDEX ix_n ON dbo.p(b)", 1987),
        ("ALTER TABLE dbo.p ADD z int NULL", 1974), ("ALTER TABLE dbo.p ALTER COLUMN a bigint NULL", 1974)] {
        b.erro(sql, numero);
    }
    b.erro("TRUNCATE TABLE dbo.p", 4712);
    b.run("ALTER INDEX pk_p ON dbo.p REBUILD");
    assert_eq!(b.indices("dbo.p"), "ix_a,1;pk_p,0;uq_p,1;ux_b,1");
    assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.p"), "2");
    b.run("ALTER INDEX ALL ON dbo.p REBUILD");
    assert_eq!(b.indices("dbo.p"), "ix_a,0;pk_p,0;uq_p,0;ux_b,0");
    assert_eq!(b.fks(), "fk_p,1,1;fk_u,1,1");
    b.checkdb();
}

#[test]
fn desabilitar_clustered_sem_restricao_e_recria_lo() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run("CREATE TABLE p (id int NOT NULL, u int NOT NULL); CREATE CLUSTERED INDEX cx ON p(id);
        CREATE UNIQUE INDEX ux ON p(u); INSERT p VALUES (1,1); ALTER INDEX cx ON p DISABLE");
    b.erro("SELECT * FROM p", 8655);
    b.run("CREATE CLUSTERED INDEX cx ON p(id) WITH (DROP_EXISTING = ON)");
    assert_eq!(b.indices("p"), "cx,0;ux,1");
    b.run("INSERT p VALUES (2,1)");
    b.erro("ALTER INDEX ALL ON p REBUILD", 1505);
    b.run("ALTER INDEX ALL ON p REORGANIZE");
    b.checkdb();
}

#[test]
fn rollback_e_queda_devolvem_o_estado_do_indice_e_da_fk() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run(MEDIDA);
    b.run("BEGIN TRAN; ALTER INDEX ALL ON dbo.p DISABLE");
    assert_eq!(b.fks(), "fk_p,1,1;fk_u,1,1");
    let copia = pasta.queda();
    let mut caiu = copia.abrir();
    assert_eq!(caiu.indices("dbo.p"), "ix_a,0;pk_p,0;uq_p,0;ux_b,0");
    assert_eq!(caiu.fks(), "fk_p,0,0;fk_u,0,0");
    caiu.checkdb();
    b.run("ROLLBACK");
    assert_eq!(b.indices("dbo.p"), "ix_a,0;pk_p,0;uq_p,0;ux_b,0");
    b.run("ALTER INDEX ux_b ON dbo.p DISABLE; BEGIN TRAN; ALTER INDEX ux_b ON dbo.p REBUILD; ROLLBACK");
    b.run("INSERT dbo.p VALUES (3,3,3,1)");
    let copia = pasta.queda();
    let mut caiu = copia.abrir();
    assert_eq!(caiu.indices("dbo.p"), "ix_a,0;pk_p,0;uq_p,0;ux_b,1");
    caiu.erro("ALTER INDEX ux_b ON dbo.p REBUILD", 1505);
    caiu.checkdb();
}

#[test]
fn disable_trava_as_filhas_ate_o_fim_da_transacao() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run(MEDIDA);
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "SET LOCK_TIMEOUT 0").unwrap();
    b.run("BEGIN TRAN; ALTER INDEX uq_p ON dbo.p DISABLE");
    for sql in ["INSERT dbo.f VALUES (2,99,1)", "CREATE TABLE filha (u int REFERENCES dbo.p(u))"] {
        let erro = b.engine.execute_in_session_strict(&mut outra, sql).expect_err(sql);
        assert_eq!(cassql_exec::classify_error(&erro).0, 1222, "{sql}: {erro}");
    }
    b.run("ROLLBACK");
    let erro = b.engine.execute_in_session_strict(&mut outra, "INSERT dbo.f VALUES (2,99,1)").unwrap_err();
    assert_eq!(cassql_exec::classify_error(&erro).0, 547);
}

#[test]
fn regravacao_renomeacao_reabertura_e_restore_preservam_indice_desabilitado() {
    let pasta = Pasta::nova();
    let mut b = pasta.abrir();
    b.run("CREATE DATABASE idxmedida; USE idxmedida");
    b.run(MEDIDA);
    b.run("ALTER INDEX ux_b ON dbo.p DISABLE; INSERT dbo.p VALUES (3,3,3,1); ALTER TABLE dbo.p ADD z int NULL;
        EXEC sp_rename 'dbo.p', 'pais'; USE master; ALTER DATABASE idxmedida MODIFY NAME = medida");
    let bak = pasta.0.join("medida.bak");
    b.run(&format!("BACKUP DATABASE medida TO DISK = '{}'", bak.display()));
    b.run("CHECKPOINT");
    drop(b);
    let restaurada = Pasta::nova();
    let mut copia = restaurada.abrir();
    copia.run(&format!("RESTORE DATABASE copia FROM DISK = '{}'", bak.display()));
    assert_eq!(std::fs::read(restaurada.0.join("catalog.json")).unwrap()[0], 0xFF);
    for (mut b, banco) in [(pasta.abrir(), "medida"), (copia, "copia")] {
        b.run(&format!("USE {banco}"));
        assert!(b.engine.has_new_features(Some(banco)));
        assert_eq!(b.indices("dbo.pais"), "ix_a,0;pk_p,0;uq_p,0;ux_b,1");
        assert_eq!(b.ver("SELECT COUNT(*) FROM dbo.pais WHERE b = 1"), "2");
        b.erro("ALTER INDEX ux_b ON dbo.pais REBUILD", 1505);
        b.checkdb();
    }
}
