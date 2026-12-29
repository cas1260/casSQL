//! DDL e queda do servidor: a pasta é copiada com o motor aberto (o que estava só na memória se perde) e reaberta.

use cassql_exec::{Engine, SessionState};
use std::path::{Path, PathBuf};

struct Banco {
    dir: PathBuf,
    engine: Engine,
    sessao: SessionState,
}

fn pasta(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("cassql_ddl_queda_{tag}_{}", uuid::Uuid::new_v4()))
}

fn copiar(de: &Path, para: &Path) {
    std::fs::create_dir_all(para).unwrap();
    for item in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        let destino = para.join(item.file_name());
        if item.file_type().unwrap().is_dir() { copiar(&item.path(), &destino); } else { std::fs::copy(item.path(), destino).unwrap(); }
    }
}

impl Banco {
    fn abrir(dir: PathBuf) -> Self {
        let engine = Engine::open(dir.clone()).unwrap();
        let sessao = engine.new_session();
        Self { dir, engine, sessao }
    }

    fn novo(tag: &str, sql: &str) -> Self {
        let mut banco = Self::abrir(pasta(tag));
        banco.run(sql);
        banco
    }

    fn run(&mut self, sql: &str) {
        self.engine.execute_in_session_strict(&mut self.sessao, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn erro(&mut self, sql: &str) -> i32 {
        match self.engine.execute_in_session_strict(&mut self.sessao, sql) {
            Ok(_) => 0,
            Err(e) => cassql_exec::classify_error(&e).0,
        }
    }

    /// Linhas em texto, `coluna,coluna;...`, ou o erro.
    fn ver(&mut self, sql: &str) -> String {
        match self.engine.execute_in_session_strict(&mut self.engine.new_session(), sql) {
            Ok(r) => r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"),
            Err(e) => format!("erro {}", cassql_exec::classify_error(&e).0),
        }
    }

    /// O que uma queda agora deixaria, já recuperado.
    fn queda(&self) -> Self {
        let dir = pasta("copia");
        copiar(&self.dir, &dir);
        Self::abrir(dir)
    }

    /// Confere no motor vivo, depois da queda e depois de outra queda logo após a recuperação.
    #[track_caller]
    fn confere(&mut self, esperado: &[(&str, &str)]) {
        self.confere_vivo("vivo", esperado);
        self.confere_queda(esperado);
    }

    #[track_caller]
    fn confere_queda(&self, esperado: &[(&str, &str)]) {
        let mut caiu = self.queda();
        caiu.confere_vivo("queda", esperado);
        caiu.queda().confere_vivo("segunda queda", esperado);
    }

    #[track_caller]
    fn confere_vivo(&mut self, quando: &str, esperado: &[(&str, &str)]) {
        for (sql, linhas) in esperado {
            assert_eq!(self.ver(sql), *linhas, "{quando}: {sql}");
        }
        let orfas = self.ver("DBCC CHECKDB");
        assert!(!orfas.contains("Orphan") && !orfas.contains("missing in storage"), "{quando}: {orfas}");
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const T: &str = "CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL); INSERT t VALUES (1, 10), (2, 20)";
const TROCA: &str = "CREATE TABLE tmp(id int NOT NULL CONSTRAINT pk_tmp PRIMARY KEY, v int NULL, x varchar(5) NULL); \
    INSERT tmp SELECT id, v, 'n' FROM t; DROP TABLE t; EXEC sp_rename 'tmp', 't'";
const ANTIGA: &[(&str, &str)] = &[("SELECT * FROM t ORDER BY id", "1,10;2,20"), ("SELECT * FROM tmp", "erro 208"), ("SELECT v FROM t WHERE id = 2", "20")];
const NOVA: &[(&str, &str)] = &[("SELECT * FROM t ORDER BY id", "1,10,n;2,20,n"), ("SELECT * FROM tmp", "erro 208"), ("SELECT v FROM t WHERE id = 2", "20")];

/// Cenário 1.
#[test]
fn troca_de_tabela_confirmada_resiste_a_queda() {
    let mut b = Banco::novo("commit", T);
    b.run("BEGIN TRAN");
    b.run(TROCA);
    b.run("COMMIT");
    b.confere(NOVA);
    b.run("UPDATE t SET v = 11 WHERE id = 1; DELETE t WHERE id = 2; INSERT t VALUES (3, 30, 'z')");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,11,n;3,30,z")]);
}

/// Cenário 2: queda depois de cada comando da troca.
#[test]
fn troca_de_tabela_interrompida_volta_ao_estado_anterior() {
    let mut b = Banco::novo("meio", T);
    b.run("BEGIN TRAN; UPDATE t SET v = 99 WHERE id = 1");
    for comando in TROCA.split("; ") {
        b.run(comando);
        b.confere_queda(ANTIGA);
    }
    b.run("UPDATE t SET v = 5; INSERT t VALUES (7, 70, 'z')");
    b.confere_queda(ANTIGA);
}

/// Cenário 3.
#[test]
fn troca_de_tabela_desfeita_por_rollback_e_savepoint() {
    let mut b = Banco::novo("rollback", T);
    b.run("BEGIN TRAN");
    b.run(TROCA);
    b.run("ROLLBACK");
    b.confere(ANTIGA);

    b.run("BEGIN TRAN; INSERT t VALUES (3, 30); SAVE TRAN s");
    b.run(TROCA);
    b.run("INSERT t VALUES (4, 40, 'q'); ROLLBACK TRAN s");
    b.confere_queda(ANTIGA);
    b.run("COMMIT");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10;2,20;3,30"), ("SELECT * FROM tmp", "erro 208")]);
    // O que veio antes do savepoint também é desfeito, embora o ROLLBACK parcial tenha devolvido as linhas em outro lugar.
    b.run("BEGIN TRAN; UPDATE t SET v = 0 WHERE id = 1; DELETE t WHERE id = 3; SAVE TRAN s");
    b.run(TROCA);
    b.run("ROLLBACK TRAN s; UPDATE t SET v = 0 WHERE id = 2");
    b.confere_queda(&[("SELECT * FROM t ORDER BY id", "1,10;2,20;3,30")]);
    b.run("ROLLBACK");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10;2,20;3,30")]);
    // A chave primária continua valendo na tabela devolvida.
    assert_eq!(b.ver("INSERT t VALUES (1, 0)"), "erro 2627");
}

/// Cenário 4, com o nome só mudado também dentro de transação.
#[test]
fn rename_sozinho_mantem_escritas_confirmadas_depois() {
    let mut b = Banco::novo("sozinho", T);
    b.run("CREATE UNIQUE INDEX ix_v ON t(v); EXEC sp_rename 't', 'nova'");
    b.run("INSERT nova VALUES (3, 30); UPDATE nova SET v = 11 WHERE id = 1; DELETE nova WHERE id = 2");
    let depois: &[(&str, &str)] = &[("SELECT * FROM nova ORDER BY id", "1,11;3,30"), ("SELECT * FROM t", "erro 208"), ("SELECT id FROM nova WHERE v = 11", "1")];
    b.confere(depois);

    b.run("BEGIN TRAN; UPDATE nova SET v = 0 WHERE id = 1; EXEC sp_rename 'nova', 'outra'; UPDATE outra SET v = 1 WHERE id = 1");
    b.confere_queda(depois);
    b.run("ROLLBACK");
    b.confere(depois);
    // O erro mostra o nome atual da tabela, não o que ela tinha ao ser criada.
    let erro = b.engine.execute_in_session_strict(&mut b.sessao, "INSERT nova VALUES (9, 30)").unwrap_err().to_string();
    assert!(erro.contains("'dbo.nova'") && erro.contains("ix_v"), "{erro}");
}

/// Cenário 5.
#[test]
fn tabela_nova_com_o_nome_antigo_nao_se_mistura() {
    let mut b = Banco::novo("nome_antigo", T);
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "BEGIN TRAN").unwrap();
    b.run("INSERT t VALUES (3, 30); EXEC sp_rename 't', 'velha'; CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL)");
    b.run("INSERT t VALUES (1, 100), (8, 80); INSERT velha VALUES (4, 40); UPDATE velha SET v = 21 WHERE id = 2; UPDATE t SET v = 81 WHERE id = 8");
    let duas: &[(&str, &str)] = &[("SELECT * FROM t ORDER BY id", "1,100;8,81"), ("SELECT * FROM velha ORDER BY id", "1,10;2,21;3,30;4,40")];
    b.confere(duas);
    b.run("BEGIN TRAN; DROP TABLE t; EXEC sp_rename 'velha', 't'");
    b.confere_queda(duas);
    b.run("COMMIT");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10;2,21;3,30;4,40"), ("SELECT * FROM velha", "erro 208")]);
}

/// Cenários 6 e 8: com e sem outra transação aberta, que impede o checkpoint do WAL.
#[test]
fn tabela_recriada_com_o_mesmo_nome_nao_recebe_linhas_da_anterior() {
    for (aberta, transacao) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut b = Banco::novo("recriada", T);
        let mut outra = b.engine.new_session();
        if aberta {
            b.engine.execute_in_session_strict(&mut outra, "BEGIN TRAN").unwrap();
        }
        b.run("INSERT t VALUES (3, 30); UPDATE t SET v = 31 WHERE id = 3; DELETE t WHERE id = 2");
        if transacao { b.run("BEGIN TRAN"); }
        b.run("DROP TABLE t; CREATE TABLE t(id int NOT NULL PRIMARY KEY, v int NULL)");
        b.run("INSERT t VALUES (1, 1), (2, 2), (3, 3); UPDATE t SET v = 22 WHERE id = 2; DELETE t WHERE id = 1");
        if transacao {
            b.confere_queda(&[("SELECT * FROM t ORDER BY id", "1,10;3,31")]);
            b.run("COMMIT");
        }
        b.confere(&[("SELECT * FROM t ORDER BY id", "2,22;3,3"), ("SELECT v FROM t WHERE id = 2", "22")]);
        b.run("DROP TABLE t");
        b.confere(&[("SELECT * FROM t", "erro 208")]);
    }
}

/// Cenário 7: a FK de outra tabela acompanha a transferência e a desfeita.
#[test]
fn transferencia_de_schema_resiste_a_queda() {
    let mut b = Banco::novo("schema", T);
    b.run("CREATE SCHEMA s; CREATE TABLE f(id int NOT NULL PRIMARY KEY, pid int NOT NULL REFERENCES t(id)); INSERT f VALUES (1, 1)");
    let antes: &[(&str, &str)] = &[("SELECT * FROM t ORDER BY id", "1,10;2,20"), ("SELECT * FROM s.t", "erro 208"),
        ("SELECT s.name FROM sys.foreign_keys k JOIN sys.tables t ON t.object_id = k.referenced_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id", "dbo")];
    b.run("BEGIN TRAN; ALTER SCHEMA s TRANSFER dbo.t");
    b.confere_queda(antes);
    b.run("ROLLBACK");
    b.confere(antes);

    b.run("BEGIN TRAN; ALTER SCHEMA s TRANSFER dbo.t; CREATE TABLE t(id int NOT NULL); INSERT t VALUES (7); COMMIT");
    b.run("INSERT s.t VALUES (3, 30); INSERT f VALUES (2, 3)");
    b.confere(&[("SELECT * FROM s.t ORDER BY id", "1,10;2,20;3,30"), ("SELECT * FROM t", "7"), ("SELECT COUNT(*) FROM f", "2")]);
    // Fora de transação, de volta para dbo com outro nome livre.
    b.run("DROP TABLE t; ALTER SCHEMA dbo TRANSFER s.t; UPDATE t SET v = 0 WHERE id = 3");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10;2,20;3,0"), ("SELECT * FROM s.t", "erro 208")]);
}

/// Cenário 8: o COMMIT não faz checkpoint do WAL, e a queda refaz tudo o que ele guarda.
#[test]
fn outra_transacao_aberta_no_commit_da_troca() {
    let mut b = Banco::novo("aberta", T);
    b.run("CREATE TABLE alheia(id int NOT NULL)");
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "BEGIN TRAN; INSERT alheia VALUES (1)").unwrap();
    for passo in 0..2 {
        b.run("BEGIN TRAN");
        // As restrições das duas tabelas coexistem antes do DROP.
        b.run(&TROCA.replace("pk_tmp", &format!("pk_tmp_{passo}")));
        b.run("COMMIT");
        b.confere(NOVA);
    }
    b.run("INSERT t VALUES (3, 30, 'a'); UPDATE t SET v = 31 WHERE id = 3; UPDATE t SET v = 0 WHERE id = 1; DELETE t WHERE id = 2");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,0,n;3,31,a"), ("SELECT COUNT(*) FROM alheia", "0")]);
}

/// Um rename que falha não deixa no WAL nada que mude a tabela na recuperação, e os nomes seguem reservados até o fim da
/// transação: nesse intervalo nenhuma outra sessão confirma uma troca que ela pudesse desfazer.
#[test]
fn rename_recusado_nao_desfaz_ddl_de_outra_sessao() {
    let mut b = Banco::novo("recusado", T);
    b.run("CREATE TABLE u(id int NOT NULL); BEGIN TRAN");
    assert!(b.engine.execute_in_session_strict(&mut b.sessao, "EXEC sp_rename 't', 'u'").is_err());
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "SET LOCK_TIMEOUT 0").unwrap();
    let erro = b.engine.execute_in_session_strict(&mut outra, "EXEC sp_rename 't', 'w'").unwrap_err().to_string();
    assert!(erro.contains("1222"), "{erro}");
    b.confere_queda(&[("SELECT * FROM t ORDER BY id", "1,10;2,20"), ("SELECT COUNT(*) FROM u", "0")]);
    b.run("ROLLBACK");
    b.engine.execute_in_session_strict(&mut outra, "EXEC sp_rename 't', 'w'").unwrap();
    b.confere_queda(&[("SELECT * FROM w ORDER BY id", "1,10;2,20"), ("SELECT * FROM t", "erro 208")]);
}

/// Dentro de transação o rename guarda a imagem da tabela: espera quem está mexendo nela, e quem vier depois o espera.
#[test]
fn rename_em_transacao_espera_a_tabela() {
    let mut b = Banco::novo("espera", T);
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "SET LOCK_TIMEOUT 0; BEGIN TRAN; UPDATE t SET v = 11 WHERE id = 1").unwrap();
    b.run("SET LOCK_TIMEOUT 0; BEGIN TRAN");
    let erro = b.engine.execute_in_session_strict(&mut b.sessao, "EXEC sp_rename 't', 'z'").unwrap_err().to_string();
    assert!(erro.contains("1222") && erro.contains("OBJECT:dbo.t."), "{erro}");
    b.engine.execute_in_session_strict(&mut outra, "COMMIT").unwrap();
    b.run("EXEC sp_rename 't', 'z'");
    let erro = b.engine.execute_in_session_strict(&mut outra, "UPDATE z SET v = 0").unwrap_err().to_string();
    assert!(erro.contains("1222"), "{erro}");
    b.run("ROLLBACK");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,11;2,20"), ("SELECT * FROM z", "erro 208")]);
}

/// Desfazer o rename não devolve o contador IDENTITY: o próximo valor não repete um já entregue.
#[test]
fn identity_nao_volta_ao_desfazer_rename() {
    let mut b = Banco::novo("identity", "CREATE TABLE i(id int IDENTITY(1,1) PRIMARY KEY, v int); INSERT i VALUES (1), (2)");
    b.run("BEGIN TRAN; EXEC sp_rename 'i', 'j'; INSERT j VALUES (3); ROLLBACK; INSERT i VALUES (4)");
    b.confere(&[("SELECT * FROM i ORDER BY id", "1,1;2,2;4,4")]);
}

/// O ROLLBACK para um savepoint anterior não perde de vista as linhas que o primeiro ROLLBACK parcial mudou de lugar.
#[test]
fn savepoints_aninhados_e_queda() {
    let mut b = Banco::novo("aninhados", T);
    b.run("BEGIN TRAN; UPDATE t SET v = 0 WHERE id = 1; SAVE TRAN s1; UPDATE t SET v = 5 WHERE id = 2; SAVE TRAN s2");
    b.run(TROCA);
    b.run("ROLLBACK TRAN s2; ROLLBACK TRAN s1");
    b.confere_queda(ANTIGA);
    b.run("ROLLBACK");
    b.confere(ANTIGA);
}

/// O ponto faz parte do nome novo da procedure: desfazer precisa tirar esse nome, e não só devolver o antigo.
#[test]
fn renomear_procedure_com_ponto_no_nome_desfeito() {
    let mut b = Banco::novo("proc_ponto", "CREATE PROCEDURE p AS SELECT 1");
    let antes: &[(&str, &str)] = &[("SELECT name FROM sys.procedures", "p")];
    b.run("BEGIN TRAN; EXEC sp_rename 'p', 'dbo.q'");
    b.confere_queda(antes);
    b.run("ROLLBACK");
    b.confere(antes);
}

/// Queda durante o ROLLBACK, ou durante a própria recuperação: a tabela já voltou ao catálogo, mas as linhas ainda não.
#[test]
fn queda_no_meio_de_desfazer_o_drop() {
    let mut b = Banco::novo("desfazendo", T);
    b.run("BEGIN TRAN; UPDATE t SET v = 0 WHERE id = 1; DROP TABLE t");
    let dir = pasta("copia");
    copiar(&b.dir, &dir);
    let wal = std::fs::read(dir.join("caswal.log")).unwrap();
    drop(Engine::open(dir.clone()).unwrap());
    {
        let mut cat = cassql_catalog::CatalogManager::open(dir.clone()).unwrap();
        let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
        cat.storage().truncate_table(&chave).unwrap();
    }
    std::fs::write(dir.join("caswal.log"), wal).unwrap();
    Banco::abrir(dir).confere(ANTIGA);
}

const D: &str = "CREATE TABLE d(a int NOT NULL PRIMARY KEY, b int NULL, c int NULL); INSERT d VALUES (1, 2, 3), (4, 5, 6); CREATE INDEX ix_c ON d(c)";
const D_ANTES: &[(&str, &str)] = &[("SELECT * FROM d ORDER BY a", "1,2,3;4,5,6"), ("SELECT a FROM d WHERE c = 6", "4")];

/// Defeitos 1, 2 e 3: os valores e os índices acompanham a coluna que mudou de posição.
#[test]
fn drop_column_regrava_linhas_e_indices() {
    let mut b = Banco::novo("drop_column", D);
    b.run("ALTER TABLE d DROP COLUMN b");
    b.confere(&[("SELECT c FROM d ORDER BY a", "3;6"), ("SELECT a FROM d WHERE c = 6", "4")]);
    b.run("ALTER TABLE d ADD e int NOT NULL DEFAULT 7");
    b.confere(&[("SELECT * FROM d ORDER BY a", "1,3,7;4,6,7")]);
    b.run("INSERT d(a, c) VALUES (8, 9); UPDATE d SET c = 60 WHERE a = 4; DELETE d WHERE a = 1");
    b.confere(&[("SELECT * FROM d ORDER BY a", "4,60,7;8,9,7"), ("SELECT a FROM d WHERE c = 60", "4"), ("SELECT COUNT(*) FROM d WHERE c = 6", "0")]);
    assert_eq!(b.erro("INSERT d(a) VALUES (8)"), 2627);
}

/// Defeitos 4, 5 e 6.
#[test]
fn add_column_preenche_linhas_existentes() {
    let mut b = Banco::novo("add_column", T);
    b.run("ALTER TABLE t ADD x int NOT NULL DEFAULT 9");
    b.run("ALTER TABLE t ADD y varchar(3) NOT NULL CONSTRAINT DF_y DEFAULT 'ab'");
    b.run("ALTER TABLE t ADD z int NULL DEFAULT 5, w int, soma AS (id + x)");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10,9,ab,NULL,NULL,10;2,20,9,ab,NULL,NULL,11"),
        ("SELECT name FROM sys.default_constraints WHERE name = 'DF_y'", "DF_y")]);
    assert_eq!(b.erro("ALTER TABLE t ADD ruim int NOT NULL"), 4901);
    b.run("ALTER TABLE t ADD i int IDENTITY(10, 5)");
    assert_eq!(b.erro("ALTER TABLE t ADD j int IDENTITY(1, 1)"), 2744);
    b.run("INSERT t(id, v) VALUES (3, 30)");
    b.confere(&[("SELECT id, i, z FROM t ORDER BY id", "1,10,NULL;2,15,NULL;3,20,5")]);
    // Em tabela vazia, NOT NULL sem DEFAULT é aceito.
    b.run("CREATE TABLE vazia(id int); ALTER TABLE vazia ADD n int NOT NULL; INSERT vazia VALUES (1, 2)");
    b.confere(&[("SELECT * FROM vazia", "1,2")]);
}

/// A restrição que vem com a coluna vale para as linhas que já existiam.
#[test]
fn add_column_com_restricao_confere_as_linhas() {
    let mut b = Banco::novo("add_restricao", T);
    assert_eq!(b.erro("ALTER TABLE t ADD k int NOT NULL DEFAULT 1 UNIQUE"), 1505);
    assert_eq!(b.erro("ALTER TABLE t ADD k int NOT NULL DEFAULT 1 CHECK (k > 5)"), 547);
    b.confere(ANTIGA);
    b.run("ALTER TABLE t ADD k int NOT NULL DEFAULT 6 CHECK (k > 5)");
    assert_eq!(b.erro("INSERT t VALUES (3, 30, 1)"), 547);
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10,6;2,20,6")]);
}

/// Defeito 7.
#[test]
fn alter_column_converte_ou_recusa() {
    let mut b = Banco::novo("alter_column", "CREATE TABLE c(id int NOT NULL PRIMARY KEY, v int NULL, s varchar(10) NULL); \
        INSERT c VALUES (1, NULL, '12'), (2, 200, '34'); CREATE INDEX ix_s ON c(s)");
    let antes: &[(&str, &str)] = &[("SELECT * FROM c ORDER BY id", "1,NULL,12;2,200,34"), ("SELECT id FROM c WHERE s = '34'", "2")];
    assert_eq!(b.erro("ALTER TABLE c ALTER COLUMN v int NOT NULL"), 515);
    assert_eq!(b.erro("ALTER TABLE c ALTER COLUMN s varchar(1)"), 4922);
    b.run("DROP INDEX ix_s ON c");
    assert_eq!(b.erro("ALTER TABLE c ALTER COLUMN s varchar(1)"), 2628);
    assert_eq!(b.erro("ALTER TABLE c ALTER COLUMN v varchar(2)"), 2628);
    assert_eq!(b.erro("ALTER TABLE c ALTER COLUMN nada int"), 4924);
    assert_ne!(b.erro("UPDATE c SET s = 'x' WHERE id = 1; ALTER TABLE c ALTER COLUMN s int"), 0);
    b.run("UPDATE c SET s = '12' WHERE id = 1");
    b.confere(antes);
    b.run("ALTER TABLE c ALTER COLUMN s int; UPDATE c SET v = 0 WHERE v IS NULL; ALTER TABLE c ALTER COLUMN v bigint NOT NULL; CREATE INDEX ix_s ON c(s)");
    b.confere(&[("SELECT id, v + 1, s + 1 FROM c ORDER BY id", "1,1,13;2,201,35"), ("SELECT id FROM c WHERE s = 34", "2")]);
    assert_eq!(b.erro("INSERT c VALUES (3, NULL, 1)"), 515);
}

#[test]
fn drop_recusa_chave_referenciada_mesmo_com_fk_desabilitada() {
    let mut b = Banco::novo("drop_chave", "CREATE TABLE p (id int NOT NULL CONSTRAINT pk_p PRIMARY KEY, u int NOT NULL CONSTRAINT uq_p UNIQUE); \
        CREATE TABLE f (a int NULL CONSTRAINT fk_a REFERENCES p(id), b int NULL CONSTRAINT fk_b REFERENCES p(u))");
    assert_eq!(b.erro("ALTER TABLE p DROP CONSTRAINT pk_p"), 3725);
    assert_eq!(b.erro("ALTER TABLE p DROP CONSTRAINT uq_p"), 3725);
    b.run("ALTER TABLE f NOCHECK CONSTRAINT ALL");
    assert_eq!(b.erro("ALTER TABLE p DROP CONSTRAINT IF EXISTS pk_p"), 3725);
    assert_eq!(b.erro("DROP TABLE p"), 3726);
    b.run("DROP TABLE f; ALTER TABLE p DROP CONSTRAINT IF EXISTS ausente; \
        ALTER TABLE p ADD CONSTRAINT fk_p FOREIGN KEY (u) REFERENCES p(id)");
    assert_eq!(b.erro("ALTER TABLE p DROP CONSTRAINT pk_p"), 3725);
    b.run("ALTER TABLE p DROP CONSTRAINT fk_p, pk_p, uq_p");
}

/// ALTER em transação, com escrita antes e depois: ROLLBACK, savepoint e COMMIT.
#[test]
fn alter_em_transacao_e_desfeito_inteiro() {
    let mut b = Banco::novo("alter_tran", D);
    for fim in ["ROLLBACK", "ROLLBACK TRAN s; COMMIT"] {
        b.run("BEGIN TRAN; SAVE TRAN s; UPDATE d SET c = 30 WHERE a = 1");
        b.run("ALTER TABLE d DROP COLUMN b; UPDATE d SET c = 31 WHERE a = 1; ALTER TABLE d ADD e int NOT NULL DEFAULT 7, f int; DELETE d WHERE a = 4");
        b.confere_queda(D_ANTES);
        // Um ALTER recusado desfaz só ele mesmo.
        assert_eq!(b.erro("ALTER TABLE d ADD g int, h int NOT NULL"), 4901);
        b.confere_queda(D_ANTES);
        b.run(fim);
        b.confere(D_ANTES);
    }
    b.run("BEGIN TRAN; UPDATE d SET c = 30 WHERE a = 1; ALTER TABLE d DROP COLUMN b; ALTER TABLE d ADD e int NOT NULL DEFAULT 7; COMMIT");
    b.confere(&[("SELECT * FROM d ORDER BY a", "1,30,7;4,6,7"), ("SELECT a FROM d WHERE c = 6", "4")]);
}

/// Queda em cada etapa: registros no WAL e catálogo ainda antigo; tudo gravado sem COMMIT; COMMIT gravado com o
/// armazenamento antigo ainda por apagar.
#[test]
fn queda_em_cada_etapa_do_alter() {
    let mut b = Banco::novo("alter_etapas", D);
    b.run("CREATE TRIGGER g ON d AFTER INSERT AS UPDATE d SET b = 0 WHERE a IN (SELECT a FROM inserted)");
    let catalogo = std::fs::read(b.dir.join("catalog_meta.json")).unwrap();
    b.run("BEGIN TRAN; ALTER TABLE d ADD e int NOT NULL DEFAULT 7");
    let novo = [("SELECT * FROM d ORDER BY a", "1,2,3,7;4,5,6,7"), ("SELECT a FROM d WHERE c = 6", "4"), ("SELECT name FROM sys.triggers", "g")];
    let antigo = [D_ANTES[0], D_ANTES[1], novo[2]];
    b.confere_queda(&antigo);

    let dir = pasta("copia");
    copiar(&b.dir, &dir);
    std::fs::write(dir.join("catalog_meta.json"), catalogo).unwrap();
    Banco::abrir(dir).confere(&antigo);

    // O COMMIT grava as páginas antes do registro dele no WAL.
    b.engine.catalog.lock().unwrap().storage().commit_flush().unwrap();
    let dir = pasta("copia");
    copiar(&b.dir, &dir);
    {
        let mut wal = cassql_wal::WalManager::open(dir.join("caswal.log")).unwrap();
        let transacao = wal.read_all().unwrap().last().unwrap().txn_id;
        wal.commit(transacao).unwrap();
    }
    let mut confirmado = Banco::abrir(dir);
    confirmado.confere(&novo);
    confirmado.run("INSERT d(a, c) VALUES (9, 9)");
    confirmado.confere(&[("SELECT * FROM d WHERE a = 9", "9,0,9,7")]);
    b.run("COMMIT");
    b.confere(&novo);
}

/// O ALTER espera a transação aberta, e o comando que esperava pelo ALTER grava no formato novo.
#[test]
fn alter_espera_e_e_esperado() {
    use std::time::Duration;
    let mut b = Banco::novo("alter_espera", D);
    let mut outra = b.engine.new_session();
    let engine = &b.engine;
    let run = |s: &mut SessionState, sql: &str| engine.execute_in_session_strict(s, sql).map(|_| ()).map_err(|e| e.to_string());
    run(&mut outra, "BEGIN TRAN; UPDATE d SET c = 33 WHERE a = 1").unwrap();
    std::thread::scope(|scope| {
        let alter = scope.spawn(|| run(&mut engine.new_session(), "ALTER TABLE d DROP COLUMN b"));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!alter.is_finished());
        // O catálogo fica solto durante a espera.
        run(&mut engine.new_session(), "CREATE TABLE livre(id int)").unwrap();
        run(&mut outra, "COMMIT").unwrap();
        alter.join().unwrap().unwrap();
    });
    run(&mut outra, "BEGIN TRAN; ALTER TABLE d ADD e int NOT NULL DEFAULT 7").unwrap();
    std::thread::scope(|scope| {
        let comandos = ["INSERT d VALUES (8, 9, 1)", "UPDATE d SET c = 60 WHERE a = 4", "ALTER TABLE d ADD f int NOT NULL DEFAULT 1"];
        let esperas = comandos.map(|sql| scope.spawn(move || run(&mut engine.new_session(), sql)));
        std::thread::sleep(Duration::from_millis(300));
        assert!(esperas.iter().all(|e| !e.is_finished()));
        run(&mut outra, "COMMIT").unwrap();
        for e in esperas {
            // Se o ALTER ADD f passar antes do INSERT sem lista de colunas, este é recusado por contagem de valores.
            let r = e.join().unwrap();
            assert!(r.is_ok() || r.as_ref().is_err_and(|m| m.contains("213")), "{r:?}");
        }
    });
    b.confere(&[("SELECT a, c, e, f FROM d WHERE a < 8 ORDER BY a", "1,33,7,1;4,60,7,1")]);
}

/// Quem lê durante um ALTER aberto espera, e nunca vê o que não foi confirmado.
#[test]
fn leitura_espera_o_alter_de_outra_sessao() {
    let b = Banco::novo("alter_leitura", D);
    let engine = &b.engine;
    let mut outra = engine.new_session();
    for (fim, linhas) in [("ROLLBACK", "1,2,3;4,5,6"), ("COMMIT", "1,2,30,7;4,5,6,7")] {
        engine.execute_in_session_strict(&mut outra, "BEGIN TRAN; UPDATE d SET c = 30 WHERE a = 1; ALTER TABLE d ADD e int NOT NULL DEFAULT 7").unwrap();
        std::thread::scope(|scope| {
            let leituras = ["SELECT * FROM d ORDER BY a", "BEGIN TRAN; SELECT * FROM d ORDER BY a; COMMIT", "SELECT * FROM (SELECT * FROM d) x ORDER BY a"].map(|sql| {
                scope.spawn(move || {
                    let r = engine.execute_in_session_strict(&mut engine.new_session(), sql).map_err(|e| e.to_string())?;
                    Ok::<_, String>(r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";"))
                })
            });
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(leituras.iter().all(|l| !l.is_finished()), "{fim}");
            engine.execute_in_session_strict(&mut outra, fim).unwrap();
            for l in leituras {
                assert_eq!(l.join().unwrap().as_deref(), Ok(linhas), "{fim}");
            }
        });
    }
}

/// Coluna em uso é recusada quando o resultado seria dado errado ou índice quebrado.
#[test]
fn coluna_em_uso_e_recusada() {
    let mut b = Banco::novo("em_uso", "CREATE TABLE p(id int NOT NULL PRIMARY KEY, u int NOT NULL UNIQUE, k int CHECK (k > 0), n int, dobro AS (n * 2)); \
        CREATE TABLE f(id int NOT NULL, pid int REFERENCES p(id)); CREATE INDEX ix_f ON f(id); INSERT p VALUES (1, 2, 3, 4); INSERT f VALUES (5, 1)");
    for sql in ["ALTER TABLE p DROP COLUMN id", "ALTER TABLE p DROP COLUMN u", "ALTER TABLE p DROP COLUMN k", "ALTER TABLE p DROP COLUMN n",
        "ALTER TABLE f DROP COLUMN pid", "ALTER TABLE f DROP COLUMN id", "ALTER TABLE p ALTER COLUMN id bigint NOT NULL",
        "ALTER TABLE f ALTER COLUMN pid bigint", "ALTER TABLE p ALTER COLUMN k bigint"] {
        assert_eq!(b.erro(sql), 4922, "{sql}");
    }
    b.run("ALTER TABLE p DROP COLUMN dobro; ALTER TABLE p DROP COLUMN n; DROP INDEX ix_f ON f; ALTER TABLE f DROP COLUMN id");
    assert_eq!(b.erro("ALTER TABLE f DROP COLUMN pid"), 4922);
    b.confere(&[("SELECT * FROM p", "1,2,3"), ("SELECT * FROM f", "1")]);
}

/// Restrição e catálogo não regravam linhas: a chave de armazenamento continua a mesma.
#[test]
fn alter_so_de_catalogo_nao_regrava() {
    let mut b = Banco::novo("so_catalogo", T);
    let chave = |b: &Banco| b.engine.catalog.lock().unwrap().storage_key_for("master", "dbo", "t").unwrap();
    let antes = chave(&b);
    b.run("ALTER TABLE t ADD CONSTRAINT ck CHECK (v > 0); ALTER TABLE t NOCHECK CONSTRAINT ck; INSERT t VALUES (3, -1); ALTER TABLE t CHECK CONSTRAINT ck");
    b.run("ALTER TABLE t ADD CONSTRAINT df DEFAULT 5 FOR v; ALTER TABLE t ALTER COLUMN v int NOT NULL; INSERT t(id) VALUES (4)");
    assert_eq!((b.erro("INSERT t VALUES (5, -1)"), chave(&b)), (547, antes));
    b.run("BEGIN TRAN; ALTER TABLE t DROP CONSTRAINT ck");
    let depois: &[(&str, &str)] = &[("SELECT * FROM t ORDER BY id", "1,10;2,20;3,-1;4,5"), ("SELECT COUNT(*) FROM sys.check_constraints", "1")];
    b.confere_queda(depois);
    b.run("ROLLBACK");
    b.confere(depois);
}

/// Linhas deixadas por versão anterior: mais valores que colunas é recusado, sem adivinhar; menos valores vale NULL.
#[test]
fn linhas_de_versao_anterior() {
    let mut b = Banco::novo("anterior", T);
    let gravar = |b: &Banco, linha: &[u8]| {
        let mut cat = b.engine.catalog.lock().unwrap();
        let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
        cat.storage().insert_row(&chave, linha.to_vec()).unwrap();
    };
    gravar(&b, br#"[{"I32":3}]"#);
    b.run("ALTER TABLE t ADD x int NOT NULL DEFAULT 9");
    b.confere(&[("SELECT * FROM t ORDER BY id", "1,10,9;2,20,9;3,NULL,9")]);
    gravar(&b, br#"[{"I32":4},{"I32":1},{"I32":2},{"I32":3}]"#);
    let recusa = b.engine.execute_in_session_strict(&mut b.engine.new_session(), "ALTER TABLE t DROP COLUMN x").unwrap_err();
    assert_eq!(cassql_exec::classify_error(&recusa).0, 4922);
    let texto = recusa.to_string();
    assert!(["'dbo.t'", "4 valores para 3 colunas", "Se estiverem certos, copie-os", "não copie nem altere"].iter().all(|p| texto.contains(p)), "{texto}");
    b.run("ALTER TABLE t ADD CONSTRAINT ck CHECK (v > 0)");
}

/// ALTER junto de outros DDL na mesma transação: queda em cada passo, ROLLBACK e COMMIT.
#[test]
fn alter_combinado_com_outros_ddl() {
    let casos: [(&str, &[(&str, &str)]); 4] = [
        ("ALTER TABLE d DROP COLUMN b; INSERT d VALUES (8, 9); DROP TABLE d", &[("SELECT * FROM d", "erro 208")]),
        ("ALTER TABLE d DROP COLUMN b; DROP TABLE d; CREATE TABLE d(a int, z int); INSERT d VALUES (7, 7); ALTER TABLE d ADD y int NOT NULL DEFAULT 1",
            &[("SELECT * FROM d", "7,7,1")]),
        ("EXEC sp_rename 'd', 'n'; ALTER TABLE n DROP COLUMN b; EXEC sp_rename 'n', 'm'; UPDATE m SET c = 0 WHERE a = 1",
            &[("SELECT * FROM m ORDER BY a", "1,0;4,6"), ("SELECT * FROM d", "erro 208")]),
        ("CREATE TABLE nova(a int); INSERT nova VALUES (1); ALTER TABLE nova ADD x int NOT NULL DEFAULT 2; TRUNCATE TABLE d; ALTER TABLE d DROP COLUMN b",
            &[("SELECT * FROM nova", "1,2"), ("SELECT COUNT(*) FROM d", "0")]),
    ];
    for (comandos, depois) in casos {
        let mut b = Banco::novo("combinado", D);
        let antes = [D_ANTES[0], D_ANTES[1], ("SELECT * FROM n", "erro 208"), ("SELECT * FROM m", "erro 208"), ("SELECT * FROM nova", "erro 208")];
        for fim in ["ROLLBACK", "COMMIT"] {
            b.run("BEGIN TRAN");
            for comando in comandos.split("; ") {
                b.run(comando);
                b.confere_queda(&antes);
            }
            b.run(fim);
            b.confere(if fim == "COMMIT" { depois } else { &antes });
        }
    }
}

/// Pasta danificada: a tabela está no catálogo e o armazenamento dela não existe. É erro, e não definição que mudou: repetir
/// o comando não terminaria.
#[test]
fn tabela_sem_armazenamento_da_erro_sem_repetir() {
    for sql in ["INSERT t VALUES (1)", "ALTER TABLE t ADD x int", "BEGIN TRAN; EXEC sp_rename 't', 't2'", "SELECT * FROM t"] {
        let dir = std::env::temp_dir().join(format!("cassql_sem_armazenamento_{}", uuid::Uuid::new_v4()));
        let mut e = Engine::open(dir.clone()).unwrap();
        e.execute("CREATE TABLE t(id int)").unwrap();
        {
            let mut cat = e.catalog.lock().unwrap();
            let key = cat.storage_key_for("master", "dbo", "t").unwrap();
            cat.storage().drop_table(&key).unwrap();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(e.execute(sql).map(|_| ()));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(20)).expect(sql);
        assert!(matches!(result, Err(cassql_core::CasError::Storage(_))), "{sql}: {result:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

const PERMS: &str = "SELECT OBJECT_NAME(major_id) + ':' + permission_name + ':' + RTRIM(state) + ':' + CAST(minor_id AS varchar(5)) \
    FROM sys.database_permissions WHERE class = 1 ORDER BY 1";

/// As permissões são do objeto, não do nome: acompanham o rename e não passam para outro objeto criado com o nome antigo.
#[test]
fn permissoes_seguem_o_objeto_e_nao_o_nome() {
    let mut b = Banco::novo("perms", "CREATE USER u WITHOUT LOGIN; CREATE TABLE t(id int, v int); GRANT SELECT ON t TO u; DENY UPDATE ON t TO u; GRANT REFERENCES (v) ON t TO u");
    b.run("CREATE SCHEMA s2");
    b.run("EXEC sp_rename 't', 'r'");
    b.confere(&[(PERMS, "r:REFERENCES:G:2;r:SELECT:G:0;r:UPDATE:D:0")]);
    b.run("CREATE TABLE t(id int, v int)");
    b.confere(&[(PERMS, "r:REFERENCES:G:2;r:SELECT:G:0;r:UPDATE:D:0")]);
    b.run("EXEC sp_rename 'r.v', 'v2', 'COLUMN'");
    b.confere(&[(PERMS, "r:REFERENCES:G:2;r:SELECT:G:0;r:UPDATE:D:0")]);
    b.run("ALTER TABLE r DROP COLUMN v2; ALTER TABLE r ADD v2 int");
    b.confere(&[(PERMS, "r:SELECT:G:0;r:UPDATE:D:0")]);
    b.run("DROP TABLE r");
    b.confere(&[(PERMS, "")]);
    for novo in ["CREATE TABLE r(id int)", "SELECT 1 AS id INTO r", "CREATE VIEW r AS SELECT 1 AS id", "CREATE TABLE antes(id int); EXEC sp_rename 'antes', 'r'"] {
        b.run(novo);
        b.confere(&[(PERMS, "")]);
        b.run(if novo.contains("VIEW") { "GRANT SELECT ON r TO u; DROP VIEW r" } else { "GRANT SELECT ON r TO u; DROP TABLE r" });
    }
    b.run("CREATE TABLE m(id int); GRANT SELECT ON m TO u; ALTER SCHEMA s2 TRANSFER dbo.m");
    b.confere(&[(PERMS, "")]);
    b.run("ALTER SCHEMA dbo TRANSFER s2.m");
    b.confere(&[(PERMS, "")]);
    b.run("CREATE PROCEDURE p AS SELECT 1");
    b.run("GRANT EXECUTE ON p TO u");
    b.run("ALTER PROCEDURE p AS SELECT 2");
    b.run("CREATE OR ALTER PROCEDURE p AS SELECT 3");
    b.run("EXEC sp_rename 'p', 'q'");
    b.confere(&[(PERMS, "q:EXECUTE:G:0")]);
    // rename recusado não mexe nas permissões do objeto que já tem o nome
    b.run("CREATE TABLE x(id int); CREATE TABLE y(id int); DENY SELECT ON y TO u");
    assert_ne!(b.erro("EXEC sp_rename 'x', 'y'"), 0);
    b.confere(&[(PERMS, "q:EXECUTE:G:0;y:SELECT:D:0")]);
    // schema recriado também não herda
    b.run("GRANT SELECT ON SCHEMA::s2 TO u; DROP SCHEMA s2");
    b.run("CREATE SCHEMA s2");
    b.confere(&[("SELECT COUNT(*) FROM sys.database_permissions WHERE class = 3", "0")]);
}

#[test]
fn transfer_apaga_as_permissoes_do_nome_antigo_e_rollback_as_restaura() {
    let mut b = Banco::novo("transfer_perm", "CREATE SCHEMA s; CREATE TABLE t(a int,z int); CREATE USER u WITHOUT LOGIN; \
        GRANT SELECT ON t TO u; REVOKE SELECT(a) ON t FROM u");
    let before = [(PERMS, "t:SELECT:G:0;t:SELECT:R:1")];
    b.run("BEGIN TRAN; ALTER SCHEMA s TRANSFER dbo.t");
    b.confere_vivo("transferido", &[(PERMS, "")]);
    b.confere_queda(&before);
    b.run("ROLLBACK");
    b.confere(&before);
    b.run("ALTER SCHEMA s TRANSFER dbo.t");
    let image = b.engine.auth.permission_image("master", cassql_auth::PermClass::Object, "dbo.t").unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(&image).unwrap()["entries"].as_array().unwrap().is_empty());
    b.run("ALTER SCHEMA dbo TRANSFER s.t");
    b.confere(&[(PERMS, "")]);
}

#[test]
fn revoke_por_coluna_sobrevive_ao_rollback_e_acompanha_o_nome() {
    let mut b = Banco::novo("revoke_coluna_rollback", "CREATE TABLE t(a int,z int); CREATE USER u WITHOUT LOGIN; \
        GRANT SELECT ON t TO u; REVOKE SELECT(a) ON t FROM u");
    let antes = [(PERMS, "t:SELECT:G:0;t:SELECT:R:1")];
    b.run("ALTER USER u WITH NAME = leitor; EXEC sp_rename 't.a', 'renomeada', 'COLUMN'");
    b.confere(&antes);
    b.run("EXECUTE AS USER='leitor'");
    assert_eq!(b.erro("SELECT renomeada FROM t"), 230);
    b.run("REVERT");
    for sql in ["GRANT SELECT ON t TO leitor", "ALTER TABLE t DROP COLUMN renomeada"] {
        b.run("BEGIN TRAN");
        b.run(sql);
        b.confere_vivo("sem exceção", &[(PERMS, "t:SELECT:G:0")]);
        b.confere_queda(&antes);
        b.run("ROLLBACK");
        b.confere(&antes);
    }
    b.run("ALTER TABLE t DROP COLUMN renomeada; ALTER TABLE t ADD renomeada int");
    b.confere(&[(PERMS, "t:SELECT:G:0")]);
}

/// Sobra de uma coluna que não existe mais, deixada por versão anterior ou por queda no meio do rename.
#[test]
fn coluna_nova_nao_herda_permissao_que_sobrou() {
    use cassql_auth::{Caller, PermClass, PermSpec, PermVerb, Permission};
    let mut b = Banco::novo("perms_coluna", "CREATE USER u WITHOUT LOGIN; CREATE TABLE t(id int); GRANT INSERT ON t TO u");
    let spec = PermSpec { class: PermClass::Object, object: Some("dbo.t".into()), columns: vec!["nova".into()], permission: Permission::Select };
    b.engine.auth.apply_permission(&Caller::login("sa"), "master", "u", &spec, PermVerb::Grant { with_grant_option: false }, None).unwrap();
    b.confere(&[(PERMS, "t:INSERT:G:0")]);
    b.run("ALTER TABLE t ADD nova int");
    b.confere(&[(PERMS, "t:INSERT:G:0")]);
}

/// ROLLBACK, savepoint e queda devolvem as permissões que a transação mudou.
#[test]
fn permissoes_voltam_com_o_rollback_e_com_a_queda() {
    let mut b = Banco::novo("perms_undo", "CREATE USER u WITHOUT LOGIN; CREATE TABLE t(id int, v int); GRANT SELECT ON t TO u; DENY UPDATE (v) ON t TO u");
    b.run("CREATE SCHEMA s2");
    let antes: &[(&str, &str)] = &[(PERMS, "t:SELECT:G:0;t:UPDATE:D:2")];
    for passos in [
        &["EXEC sp_rename 't', 'r'"][..], &["DROP TABLE t", "CREATE TABLE t(id int)", "GRANT INSERT ON t TO u"], &["ALTER SCHEMA s2 TRANSFER dbo.t"],
        &["ALTER TABLE t DROP COLUMN v"], &["EXEC sp_rename 't.v', 'w', 'COLUMN'"], &["GRANT DELETE ON t TO u", "REVOKE SELECT ON t TO u"],
    ] {
        b.run("BEGIN TRAN");
        for sql in passos {
            b.run(sql);
            b.confere_queda(antes);
        }
        b.run("ROLLBACK");
        b.confere(antes);
        b.run("BEGIN TRAN; SAVE TRAN s");
        passos.iter().for_each(|sql| b.run(sql));
        b.run("ROLLBACK TRAN s; COMMIT");
        b.confere(antes);
    }
    b.run("BEGIN TRAN; EXEC sp_rename 't', 'r'; COMMIT");
    b.confere(&[(PERMS, "r:SELECT:G:0;r:UPDATE:D:2")]);
}

#[test]
fn usuario_recriado_nao_herda_permissao_desfeita() {
    for (criar, recriar) in [
        ("CREATE USER u WITHOUT LOGIN", "DROP USER u; CREATE USER u WITHOUT LOGIN"),
        ("CREATE ROLE u", "DROP ROLE u; CREATE ROLE u"),
    ] {
        let mut b = Banco::novo("recriar_principal", &format!("{criar}; CREATE USER estavel WITHOUT LOGIN; \
            CREATE TABLE t(id int); GRANT SELECT ON t TO u; GRANT UPDATE ON t TO estavel"));
        b.run("BEGIN TRAN; REVOKE SELECT ON t FROM u; REVOKE UPDATE ON t FROM estavel");
        let mut outra = b.engine.new_session();
        b.engine.execute_in_session_strict(&mut outra, recriar).unwrap();
        b.engine.close_session(&mut outra);
        let esperado = [(PERMS, "t:UPDATE:G:0")];
        b.confere_queda(&esperado);
        b.run("ROLLBACK");
        b.confere(&esperado);
        b.confere_queda(&esperado);

        // Imagens antigas sem IDs conservam o comportamento anterior.
        b.run("GRANT SELECT ON t TO u");
        let mut imagem: serde_json::Value = serde_json::from_str(&b.engine.auth.permission_image(
            "master", cassql_auth::PermClass::Object, "dbo.t").unwrap()).unwrap();
        imagem.as_object_mut().unwrap().remove("ids");
        b.run("REVOKE SELECT ON t FROM u");
        b.engine.auth.restore_permissions(&imagem.to_string()).unwrap();
        b.confere(&[(PERMS, "t:SELECT:G:0;t:UPDATE:G:0")]);
    }
}

const PERMS_GRANTOR: &str = "SELECT OBJECT_NAME(p.major_id) + ':' + p.permission_name + ':' + RTRIM(p.state) + ':' + g.name \
    FROM sys.database_permissions p JOIN sys.database_principals g ON g.principal_id = p.grantor_principal_id \
    WHERE p.class = 1 AND p.state <> 'W' ORDER BY 1";

const CONCEDENTE: &str = "CREATE USER grantor WITHOUT LOGIN; CREATE USER estavel WITHOUT LOGIN; CREATE TABLE t(id int); \
    GRANT SELECT, UPDATE ON t TO grantor WITH GRANT OPTION; GRANT SELECT, UPDATE ON t TO estavel AS grantor";

fn grantors(b: &Banco) -> Vec<String> {
    let image: serde_json::Value = serde_json::from_str(&b.engine.auth.permission_image(
        "master", cassql_auth::PermClass::Object, "dbo.t").unwrap()).unwrap();
    image["entries"].as_array().unwrap().iter().filter(|p| p["state"] != "GrantWithGrantOption")
        .map(|p| p["grantor"].as_str().unwrap().to_string()).collect()
}

#[test]
fn concedente_nao_pode_ser_removido() {
    let mut b = Banco::novo("apagado", CONCEDENTE);
    assert_eq!(grantors(&b), ["grantor", "grantor"]);
    assert_eq!(b.erro("DROP USER grantor"), 15284);
    assert_eq!(b.erro("DROP USER IF EXISTS grantor"), 15284);
    b.run("BEGIN TRAN; GRANT INSERT ON t TO estavel");
    b.confere_queda(&[(PERMS_GRANTOR, "t:SELECT:G:grantor;t:UPDATE:G:grantor")]);
    assert_eq!(grantors(&b.queda()), ["grantor", "grantor"]);
    b.run("ROLLBACK");
    b.confere(&[(PERMS_GRANTOR, "t:SELECT:G:grantor;t:UPDATE:G:grantor")]);
    assert_eq!(grantors(&b), ["grantor", "grantor"]);
}

#[test]
fn permissoes_voltam_quando_concedente_e_renomeado() {
    let mut b = Banco::novo("renomeado", CONCEDENTE);
    assert_eq!(grantors(&b), ["grantor", "grantor"]);
    b.run("ALTER USER grantor WITH NAME = renomeado");
    b.run("BEGIN TRAN; GRANT INSERT ON t TO estavel");
    b.confere_queda(&[(PERMS_GRANTOR, "t:SELECT:G:renomeado;t:UPDATE:G:renomeado")]);
    assert_eq!(grantors(&b.queda()), ["renomeado", "renomeado"]);
    b.run("ROLLBACK");
    b.confere(&[(PERMS_GRANTOR, "t:SELECT:G:renomeado;t:UPDATE:G:renomeado")]);
    assert_eq!(grantors(&b), ["renomeado", "renomeado"]);
}

#[test]
fn renomear_concedente_durante_transacao_preserva_identidade_no_rollback() {
    let mut b = Banco::novo("grantor_recriado", CONCEDENTE);
    b.run("BEGIN TRAN; GRANT INSERT ON t TO estavel");
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "ALTER USER grantor WITH NAME = renomeado; CREATE USER grantor WITHOUT LOGIN").unwrap();
    b.engine.close_session(&mut outra);
    b.confere_queda(&[(PERMS_GRANTOR, "t:SELECT:G:renomeado;t:UPDATE:G:renomeado")]);
    assert_eq!(grantors(&b.queda()), ["renomeado", "renomeado"]);
    b.run("ROLLBACK");
    b.confere(&[(PERMS_GRANTOR, "t:SELECT:G:renomeado;t:UPDATE:G:renomeado")]);
    assert_eq!(grantors(&b), ["renomeado", "renomeado"]);
}

#[test]
fn concedente_pode_ser_removido_apos_revogar_grants() {
    let mut b = Banco::novo("grantor_criado", CONCEDENTE);
    b.run("REVOKE SELECT, UPDATE ON t FROM estavel AS grantor; DROP USER grantor");
    b.run("BEGIN TRAN; GRANT INSERT ON t TO estavel");
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "CREATE USER grantor WITHOUT LOGIN").unwrap();
    b.engine.close_session(&mut outra);
    b.confere_queda(&[(PERMS_GRANTOR, "")]);
    assert!(grantors(&b.queda()).is_empty());
    b.run("ROLLBACK");
    b.confere(&[(PERMS_GRANTOR, "")]);
    assert!(grantors(&b).is_empty());
}

#[test]
fn control_server_sem_usuario_no_banco_registra_dbo() {
    let mut b = Banco::novo("grantor_nao_mapeado", "CREATE LOGIN ctl WITH PASSWORD = 'Abc12345!x'; GRANT CONTROL SERVER TO ctl; \
        CREATE USER estavel WITHOUT LOGIN; CREATE TABLE t(id int); EXECUTE AS LOGIN = 'ctl'; GRANT SELECT ON t TO estavel; REVERT");
    assert_eq!(grantors(&b), [""]);
    b.run("BEGIN TRAN; GRANT INSERT ON t TO estavel; ROLLBACK");
    b.confere(&[(PERMS_GRANTOR, "t:SELECT:G:dbo")]);
    assert_eq!(grantors(&b), [""]);
}

#[test]
fn grant_de_varias_permissoes_e_atomico() {
    let mut b = Banco::novo("grant_atomico", "CREATE TABLE t(id int); CREATE USER u WITHOUT LOGIN");
    b.run("BEGIN TRAN");
    assert_eq!(b.erro("GRANT SELECT, UPDATE ON t TO u, inexistente"), 15151);
    b.confere(&[(PERMS, "")]);
    b.confere_queda(&[(PERMS, "")]);
    b.run("GRANT SELECT, UPDATE ON t TO u; COMMIT");
    b.confere_queda(&[(PERMS, "t:SELECT:G:0;t:UPDATE:G:0")]);
}

/// A recuperação não reaplica a imagem de uma transação já desfeita por cima do que outra sessão concedeu depois.
#[test]
fn grant_posterior_ao_rollback_resiste_a_queda() {
    for (tag, comeco, fim) in [("inteiro", "BEGIN TRAN", "ROLLBACK"), ("savepoint", "BEGIN TRAN; SAVE TRAN s", "ROLLBACK TRAN s; COMMIT")] {
        for mudanca in ["GRANT DELETE ON t TO u; REVOKE SELECT ON t TO u", "EXEC sp_rename 't', 'r'", "ALTER TABLE t DROP COLUMN v", "DROP TABLE t; CREATE TABLE t(id int)"] {
            let mut b = Banco::novo(tag, "CREATE USER u WITHOUT LOGIN; CREATE TABLE t(id int, v int); GRANT SELECT ON t TO u; GRANT UPDATE (v) ON t TO u");
            b.run(comeco);
            b.run(mudanca);
            b.run(fim);
            let mut outra = b.engine.new_session();
            b.engine.execute_in_session_strict(&mut outra, "GRANT INSERT ON t TO u; DENY REFERENCES ON t TO u; REVOKE SELECT ON t TO u").unwrap();
            // sem parada limpa: a cópia da pasta leva o WAL com os registros da transação desfeita
            b.confere(&[(PERMS, "t:INSERT:G:0;t:REFERENCES:D:0;t:UPDATE:G:2")]);
        }
    }
}

/// GRANT no objeto espera quem mudou o nome dele; no schema e no banco, não espera ninguém.
#[test]
fn grant_no_objeto_espera_a_transacao_que_o_mudou() {
    let mut b = Banco::novo("perms_trava", "CREATE USER u WITHOUT LOGIN; CREATE TABLE t(id int); CREATE TABLE o(id int)");
    b.run("BEGIN TRAN; GRANT SELECT ON t TO u");
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "SET LOCK_TIMEOUT 0").unwrap();
    let mut numero = |sql: &str| b.engine.execute_in_session_strict(&mut outra, sql).map_or_else(|e| cassql_exec::classify_error(&e).0, |_| 0);
    assert_eq!(numero("DENY SELECT ON t TO u"), 1222);
    assert_eq!(numero("GRANT SELECT ON o TO u; GRANT INSERT ON SCHEMA::dbo TO u; GRANT CREATE TABLE TO u"), 0);
    b.run("ROLLBACK");
    b.confere(&[(PERMS, "o:SELECT:G:0")]);
}

/// Cada comando sozinho no banco `d`; a sessão volta ao master, porque o RESTORE recusa banco em uso.
fn em_d(b: &mut Banco, comandos: &[&str]) {
    b.run("USE d");
    comandos.iter().for_each(|sql| b.run(sql));
    b.run("USE master");
}

fn perms_de_d(b: &mut Banco) -> String {
    b.run("USE d");
    let mut ler = |sql: &str| {
        let r = b.engine.execute_in_session_strict(&mut b.sessao, sql).unwrap();
        r.rows.iter().map(|l| l.join(",")).collect::<Vec<_>>().join(";")
    };
    let r = format!("{} | {}", ler(PERMS), ler("SELECT SCHEMA_NAME(major_id) + ':' + permission_name + ':' + RTRIM(state) FROM sys.database_permissions WHERE class = 3 ORDER BY 1"));
    b.run("USE master");
    r
}

/// Devolve as mensagens do RESTORE que citam GRANT.
fn restaurar(b: &mut Banco, bak: &str) -> String {
    let r = b.engine.execute_in_session_strict(&mut b.sessao, &format!("RESTORE DATABASE d FROM DISK = '{bak}' WITH REPLACE")).unwrap();
    r.info_messages.into_iter().filter(|m| m.contains("GRANT")).collect::<Vec<_>>().join("\n")
}

fn banco_d(tag: &str) -> (Banco, String) {
    let mut b = Banco::novo(tag, "CREATE DATABASE d");
    let bak = b.dir.join("d.bak").display().to_string();
    em_d(&mut b, &["CREATE USER u WITHOUT LOGIN", "CREATE SCHEMA s2", "CREATE TABLE t(id int, v int)", "INSERT t VALUES (1, 2)", "CREATE TABLE r(id int)",
        "CREATE VIEW vw AS SELECT 1 AS x", "CREATE PROCEDURE p AS SELECT 1"]);
    (b, bak)
}

const GRANTS: &[&str] = &["GRANT SELECT ON t TO u", "GRANT UPDATE (v) ON t TO u WITH GRANT OPTION", "GRANT SELECT ON vw TO u", "GRANT EXECUTE ON p TO u",
    "GRANT INSERT ON SCHEMA::s2 TO u", "DENY DELETE ON t TO u", "DENY DELETE ON SCHEMA::s2 TO u"];

/// O banco volta do próprio backup: os objetos são os mesmos, e as permissões ficam, também com o nome que o objeto tinha.
#[test]
fn restore_do_proprio_banco_mantem_as_permissoes() {
    let (mut b, bak) = banco_d("perms_restore_mesmo");
    em_d(&mut b, GRANTS);
    b.run(&format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));
    em_d(&mut b, &["TRUNCATE TABLE t", "ALTER TABLE t ADD novo int", "ALTER TABLE t ALTER COLUMN id bigint", "ALTER VIEW vw AS SELECT 2 AS x",
        "ALTER PROCEDURE p AS SELECT 2", "EXEC sp_rename 'r', 'r2'", "GRANT SELECT ON r2 TO u"]);
    let esperado = "p:EXECUTE:G:0;r:SELECT:G:0;t:DELETE:D:0;t:SELECT:G:0;t:UPDATE:W:2;vw:SELECT:G:0 | s2:DELETE:D;s2:INSERT:G";
    assert_eq!(restaurar(&mut b, &bak), "");
    assert_eq!(perms_de_d(&mut b), esperado);
    // os dois nomes trocados entre si
    em_d(&mut b, &["EXEC sp_rename 't', 'x'", "EXEC sp_rename 'r', 't'", "EXEC sp_rename 'x', 'r'"]);
    assert_eq!(restaurar(&mut b, &bak), "");
    assert_eq!(perms_de_d(&mut b), esperado);
}

/// Outro objeto com o mesmo nome, ou sem prova de que é o mesmo: o GRANT sai, citado na mensagem, e o DENY fica.
#[test]
fn restore_nao_entrega_permissao_a_outro_objeto() {
    let data = |b: &Banco, nova: Option<i64>| {
        let mut cat = b.engine.catalog.lock().unwrap();
        let mut t = cat.get_table_in_db("d", "dbo", "t").cloned().unwrap();
        let antes = t.created_at_ms;
        t.created_at_ms = nova.unwrap_or(antes);
        cat.replace_table(t).unwrap();
        antes
    };
    let retirados = ["GRANT SELECT ON [dbo].[t] TO [u]", "GRANT UPDATE ([v]) ON [dbo].[t] TO [u] WITH GRANT OPTION"];
    for caso in ["recriados", "mesmo milissegundo", "sem data", "relógio", "apagada"] {
        let (mut b, bak) = banco_d("perms_restore_outro");
        if caso == "sem data" {
            data(&b, Some(0));
        }
        b.run(&format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));
        let criada = data(&b, None);
        if caso == "recriados" {
            em_d(&mut b, &["DROP VIEW vw", "CREATE VIEW vw AS SELECT 1 AS x", "DROP PROCEDURE p", "CREATE PROCEDURE p AS SELECT 1", "DROP SCHEMA s2", "CREATE SCHEMA s2"]);
        }
        if matches!(caso, "recriados" | "mesmo milissegundo") {
            em_d(&mut b, &["DROP TABLE t", "CREATE TABLE t(id int, v int)"]);
        }
        match caso {
            "mesmo milissegundo" => { data(&b, Some(criada)); }
            "relógio" => { data(&b, Some(criada - 3_600_000)); }
            _ => {}
        }
        em_d(&mut b, GRANTS);
        if caso == "apagada" {
            em_d(&mut b, &["DROP TABLE t"]);
        }
        let avisos = restaurar(&mut b, &bak);
        for grant in retirados {
            assert!(avisos.contains(grant), "{caso}: {grant}: {avisos}");
        }
        let (outros, schema) = if caso == "recriados" { ("t:DELETE:D:0", "s2:DELETE:D") } else { ("p:EXECUTE:G:0;t:DELETE:D:0;vw:SELECT:G:0", "s2:DELETE:D;s2:INSERT:G") };
        assert_eq!(perms_de_d(&mut b), format!("{outros} | {schema}"), "{caso}");
        if caso == "recriados" {
            assert!(avisos.contains("GRANT INSERT ON SCHEMA::[s2] TO [u]") && avisos.contains("GRANT EXECUTE ON [dbo].[p] TO [u]"), "{avisos}");
        }
    }
}

/// O aviso traz só o comando que refaz a permissão, e ele funciona também com `]` nos nomes.
#[test]
fn aviso_do_restore_traz_o_comando_pronto() {
    let mut b = Banco::novo("perms_restore_aviso", "CREATE DATABASE d");
    let bak = b.dir.join("d.bak").display().to_string();
    let tabela = "CREATE TABLE [t]]x](id int, [c]]1] int)";
    em_d(&mut b, &["CREATE USER [u]]1] WITHOUT LOGIN", tabela]);
    b.run(&format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));
    em_d(&mut b, &["DROP TABLE [t]]x]", tabela, "INSERT [t]]x] VALUES (987654, 1)", "GRANT SELECT ([c]]1]) ON [t]]x] TO [u]]1]"]);
    let comando = "GRANT SELECT ([c]]1]) ON [dbo].[t]]x] TO [u]]1]";
    assert_eq!(restaurar(&mut b, &bak), format!("RESTORE replaced the object and removed this permission. Review it and run it again if needed: {comando}"));
    assert_eq!(perms_de_d(&mut b), " | ");
    em_d(&mut b, &[comando]);
    assert_eq!(perms_de_d(&mut b), "t]x:SELECT:G:2 | ");
}

/// Backup de outro servidor: tudo é outro objeto, mesmo com os números iguais.
#[test]
fn restore_de_outro_servidor_nao_entrega_permissao() {
    let (mut a, bak) = banco_d("perms_restore_origem");
    a.run(&format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));
    let (mut b, _) = banco_d("perms_restore_destino");
    em_d(&mut b, GRANTS);
    let id = |b: &Banco| b.engine.catalog.lock().unwrap().get_object_id("d", "dbo", "t");
    let antes = id(&b);
    let criada = a.engine.catalog.lock().unwrap().get_table_in_db("d", "dbo", "t").unwrap().created_at_ms;
    {
        let mut cat = b.engine.catalog.lock().unwrap();
        let mut t = cat.get_table_in_db("d", "dbo", "t").cloned().unwrap();
        t.created_at_ms = criada;
        cat.replace_table(t).unwrap();
    }
    restaurar(&mut b, &bak);
    assert_eq!(id(&b), antes);
    assert_eq!(perms_de_d(&mut b), "t:DELETE:D:0 | s2:DELETE:D");
}

#[test]
fn restore_nao_reutiliza_o_id_do_dono_do_schema() {
    let mut origem = Banco::novo("schema_restore_origem", "CREATE DATABASE d");
    em_d(&mut origem, &["CREATE USER titular WITHOUT LOGIN", "CREATE SCHEMA privado AUTHORIZATION titular", "CREATE TABLE privado.t(id int)"]);
    let bak = origem.dir.join("d.bak").display().to_string();
    origem.run(&format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));

    let mut destino = Banco::novo("schema_restore_destino", "CREATE DATABASE d");
    em_d(&mut destino, &["CREATE USER outro WITHOUT LOGIN", "CREATE USER leitor WITHOUT LOGIN"]);
    assert_eq!(origem.engine.auth.db_principal_id("d", "titular").unwrap(), destino.engine.auth.db_principal_id("d", "outro").unwrap());
    let result = destino.engine.execute_in_session_strict(&mut destino.sessao,
        &format!("RESTORE DATABASE d FROM DISK = '{bak}' WITH REPLACE")).unwrap();
    assert!(result.info_messages.iter().any(|m| m.contains("Schemas de usuário") && m.contains("dbo")));
    assert_eq!(destino.engine.catalog.lock().unwrap().get_schema("d", "privado").unwrap().principal_id, 1);
    destino.run("USE d");
    destino.run("EXECUTE AS USER = 'outro'");
    assert_eq!(destino.erro("GRANT SELECT ON privado.t TO leitor"), 15151);
    destino.run("REVERT");
    destino.run("GRANT SELECT ON privado.t TO leitor");
}

#[test]
fn restore_reassocia_grantor_administrativo_sem_rebatizar_concessao_delegada() {
    let mut b = Banco::novo("restore_grantor", "CREATE DATABASE d");
    let bak = b.dir.join("d.bak").display().to_string();
    em_d(&mut b, &["CREATE USER titular WITHOUT LOGIN; CREATE USER u WITHOUT LOGIN; CREATE USER delegado WITHOUT LOGIN; \
        CREATE SCHEMA privado AUTHORIZATION titular", "CREATE TABLE privado.t(a int,z int)",
        "GRANT SELECT ON privado.t TO delegado WITH GRANT OPTION; GRANT SELECT(a) ON privado.t TO u AS delegado; \
        GRANT SELECT ON privado.t TO u; REVOKE SELECT(z) ON privado.t FROM u"]);
    let grantor = |b: &mut Banco| {
        let sql = "SELECT g.name + ':' + p.state + ':' + CAST(p.minor_id AS varchar(5)) \
            FROM d.sys.database_permissions p JOIN d.sys.database_principals g ON g.principal_id=p.grantor_principal_id \
            WHERE p.class=1 ORDER BY 1";
        b.ver(sql)
    };
    assert_eq!(grantor(&mut b), "delegado:G:1;titular:G:0;titular:R:2;titular:W:0");
    b.run(&format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));
    assert_eq!(restaurar(&mut b, &bak), "");
    assert_eq!(grantor(&mut b), "dbo:G:0;dbo:R:2;dbo:W:0;delegado:G:1");
    em_d(&mut b, &["REVOKE SELECT ON privado.t FROM u"]);
    assert_eq!(grantor(&mut b), "dbo:W:0;delegado:G:1");
    em_d(&mut b, &["DENY SELECT ON privado.t TO u", "GRANT SELECT ON privado.t TO u"]);
    assert_eq!(grantor(&mut b), "dbo:G:0;dbo:W:0;delegado:G:1");
}

#[test]
fn rollback_de_schema_preserva_o_dono_e_impede_dropa_lo_durante_o_ddl() {
    for (create, drop) in [("CREATE USER dono WITHOUT LOGIN", "DROP USER dono"), ("CREATE ROLE dono", "EXEC sp_droprole 'dono'")] {
        let mut b = Banco::novo("schema_rollback_dono", create);
        b.run("BEGIN TRAN; CREATE SCHEMA teste AUTHORIZATION dono; ROLLBACK");
        assert!(!b.engine.catalog.lock().unwrap().schema_exists("master", "teste"));
        b.run("CREATE SCHEMA teste AUTHORIZATION dono");
        let dono = b.engine.auth.db_principal_id("master", "dono").unwrap();
        b.run("BEGIN TRAN; DROP SCHEMA teste");
        assert_eq!(b.erro(drop), 15138);
        b.run("ROLLBACK");
        assert_eq!(b.engine.catalog.lock().unwrap().get_schema("master", "teste").unwrap().principal_id, dono);
    }
}

/// Índices de `t` no armazenamento, com a quantidade de entradas.
fn indices(b: &Banco) -> String {
    let cat = b.engine.catalog.lock().unwrap();
    let chave = cat.storage_key_for("master", "dbo", "t").unwrap();
    let mut nomes: Vec<_> = cat.storage_ref().list_table_indexes(&chave).into_iter()
        .map(|i| format!("{}:{}", i.name.rsplit("::").next().unwrap(), cat.storage_ref().get_index(&i.name).unwrap().len())).collect();
    nomes.sort();
    nomes.join(";")
}

/// Vivo e depois da queda: os índices, o CHECKDB e se a repetida é recusada, num INSERT que se desfaz.
#[track_caller]
fn confere_chave(b: &mut Banco, quando: &str, esperados: &str, repetida: (&str, i32)) {
    let mut caiu = b.queda();
    for (b, onde) in [(b, "vivo"), (&mut caiu, "queda")] {
        assert_eq!(indices(b), esperados, "{quando}, {onde}");
        let checkdb = b.ver("DBCC CHECKDB");
        assert!(checkdb.ends_with(",OK"), "{quando}, {onde}: {checkdb}");
        b.run("BEGIN TRAN");
        assert_eq!(b.erro(repetida.0), repetida.1, "{quando}, {onde}");
        b.run("IF @@TRANCOUNT > 0 ROLLBACK");
    }
}

/// PRIMARY KEY e UNIQUE novas valem para as linhas que já existem, comparadas como no INSERT. A mensagem não leva os valores.
#[test]
fn add_constraint_confere_as_linhas_e_cria_o_indice() {
    for tipo in ["PRIMARY KEY", "UNIQUE"] {
        for (a, repetida) in [("'AB'", "'AB'"), ("'AB'", "'ab'"), ("'AB'", "'AB  '"), ("NULL", "NULL")] {
            let caso = format!("{tipo} {a} {repetida}");
            let mut b = Banco::novo("add_chave", &format!("CREATE TABLE t(id int NOT NULL, k varchar(9) NULL); INSERT t VALUES (1, {a}), (2, {repetida}), (3, 'cd')"));
            let recusa = b.engine.execute_in_session_strict(&mut b.engine.new_session(), &format!("ALTER TABLE t ADD CONSTRAINT q {tipo} (k)"))
                .expect_err(&caso);
            assert_eq!(cassql_exec::classify_error(&recusa).0, 1505, "{caso}");
            let texto = recusa.to_string();
            assert!(texto.contains("'dbo.t'") && texto.contains("'q'") && !texto.to_uppercase().contains("(AB") && !texto.contains("value"), "{texto}");
            confere_chave(&mut b, &caso, "", ("INSERT t VALUES (4, 'cd')", 0));
            assert_eq!(b.ver("SELECT COUNT(*) FROM sys.indexes WHERE name = 'q'"), "0", "{caso}");
            b.run("DELETE t WHERE id = 2; UPDATE t SET k = 'AB' WHERE id = 1");
            for fim in ["ROLLBACK", "COMMIT"] {
                b.run(&format!("BEGIN TRAN; ALTER TABLE t ADD CONSTRAINT q {tipo} (k)"));
                assert_eq!(indices(&b), "q:2", "{caso}");
                assert_eq!(indices(&b.queda()), "", "{caso}, queda antes do {fim}");
                b.run(fim);
                let (esperados, erro) = if fim == "COMMIT" { ("q:2", 2627) } else { ("", 0) };
                confere_chave(&mut b, &format!("{caso}, {fim}"), esperados, ("INSERT t VALUES (4, 'ab ')", erro));
            }
            assert_eq!(b.ver("SELECT id FROM t WHERE k = 'AB'"), "1", "{caso}");
        }
    }
    let mut b = Banco::novo("add_chave_nomes", T);
    b.run("CREATE INDEX ix ON t(v)");
    let chave = b.ver("SELECT name FROM sys.indexes WHERE object_id = OBJECT_ID('t') AND name <> 'ix'");
    assert_eq!(b.erro("ALTER TABLE t ADD CONSTRAINT IX UNIQUE (id)"), 1913);
    assert_eq!(b.erro("ALTER TABLE t ADD CONSTRAINT q UNIQUE (nada)"), 1911);
    confere_chave(&mut b, "nome em uso e coluna que não existe", &format!("{chave}:2;ix:2"), ("INSERT t VALUES (1, 1)", 2627));
}

#[test]
fn add_check_e_fk_conferem_as_linhas() {
    for (nome, definicao, correcao, view) in [
        ("ck", "CHECK (v > 0)", "UPDATE t SET v = 1 WHERE v = -1", "sys.check_constraints"),
        ("fk", "FOREIGN KEY (v) REFERENCES pai(id)", "INSERT pai VALUES (-1)", "sys.foreign_keys"),
    ] {
        let mut b = Banco::novo(nome, "CREATE TABLE pai(id int PRIMARY KEY); INSERT pai VALUES (1); \
            CREATE TABLE t(id int PRIMARY KEY, v int NULL); INSERT t VALUES (1, -1), (2, NULL), (3, 1)");
        let estado = format!("SELECT CAST(is_disabled AS int), CAST(is_not_trusted AS int) FROM {view} WHERE name = '{nome}'");
        let add = format!("ADD CONSTRAINT {nome} {definicao}");
        assert_eq!(b.erro(&format!("ALTER TABLE t {add}")), 547);
        b.confere(&[(&estado, "")]);
        b.run(&format!("BEGIN TRAN; ALTER TABLE t WITH NOCHECK {add}; ROLLBACK"));
        b.confere(&[(&estado, "")]);
        b.run(&format!("ALTER TABLE t WITH NOCHECK {add}"));
        b.confere(&[(&estado, "0,1")]);
        assert_eq!(b.erro("INSERT t VALUES (4, -1)"), 547);
        b.run(&format!("ALTER TABLE t NOCHECK CONSTRAINT {nome}"));
        b.confere(&[(&estado, "1,1")]);
        b.run(&format!("ALTER TABLE t CHECK CONSTRAINT {nome}"));
        b.confere(&[(&estado, "0,1")]);
        assert_eq!(b.erro(&format!("ALTER TABLE t WITH CHECK CHECK CONSTRAINT {nome}")), 547);
        b.confere(&[(&estado, "0,1")]);
        b.run(correcao);
        b.run("ALTER TABLE t WITH CHECK CHECK CONSTRAINT ALL");
        b.confere(&[(&estado, "0,0")]);
    }
    let mut b = Banco::novo("add_check_temp", "SELECT 1");
    b.run("CREATE TABLE #t(v int NULL); INSERT #t VALUES (-1), (-1)");
    assert_eq!(b.erro("ALTER TABLE #t ADD CONSTRAINT ck CHECK (v > 0)"), 547);
    assert_eq!(b.erro("ALTER TABLE #t ADD CONSTRAINT uq UNIQUE (v)"), 2627);
    assert_eq!(b.erro("ALTER TABLE #t ADD CONSTRAINT pk PRIMARY KEY (v)"), 2627);
    b.run("INSERT #t VALUES (-1)");
    let mut b = Banco::novo("add_check_com_coluna", "CREATE TABLE t(v int); INSERT t VALUES (1)");
    assert_eq!(b.erro("ALTER TABLE t ADD x int NOT NULL DEFAULT (-1), CONSTRAINT ck CHECK (x > 0)"), 547);
    b.confere(&[("SELECT * FROM t", "1"), ("SELECT COUNT(*) FROM sys.check_constraints", "0")]);
}

#[test]
fn with_check_confere_restricao_ja_ligada() {
    let mut b = Banco::novo("check_ja_ligada", "CREATE TABLE t(v int); INSERT t VALUES (-1); \
        ALTER TABLE t WITH NOCHECK ADD CONSTRAINT ck CHECK (v > 0)");
    let id = "SELECT object_id FROM sys.check_constraints WHERE name = 'ck'";
    let antes = b.ver(id);
    assert_ne!(antes, "");
    assert_eq!(b.erro("ALTER TABLE t WITH CHECK CHECK CONSTRAINT ALL"), 547);
    assert_eq!(b.ver(id), antes);
    b.run("UPDATE t SET v = 1; ALTER TABLE t WITH CHECK CHECK CONSTRAINT ck");
    let confiavel = b.ver(id);
    b.run("ALTER TABLE t WITH CHECK CHECK CONSTRAINT ck");
    assert_eq!(b.ver(id), confiavel);
    // Simula linhas que uma versão anterior deixou sob uma restrição marcada confiável.
    let mut cat = b.engine.catalog.lock().unwrap();
    let storage = cat.storage_key_for("master", "dbo", "t").unwrap();
    cat.storage().insert_row(&storage, br#"[{"I32":-1}]"#.to_vec()).unwrap();
    drop(cat);
    assert_eq!(b.erro("ALTER TABLE t WITH CHECK CHECK CONSTRAINT ck"), 547);
    assert_eq!(b.ver(id), confiavel);
}

#[test]
fn add_fk_espera_quem_mexe_no_pai() {
    use std::time::{Duration, Instant};
    let mut b = Banco::novo("add_fk_espera", "CREATE TABLE pai(id int PRIMARY KEY); INSERT pai VALUES (1); \
        CREATE TABLE t(v int); INSERT t VALUES (1)");
    b.run("BEGIN TRAN; DELETE pai WHERE id = 1");
    let engine = &b.engine;
    std::thread::scope(|scope| {
        let alter = scope.spawn(|| engine.execute_in_session_strict(&mut engine.new_session(),
            "ALTER TABLE t ADD CONSTRAINT fk FOREIGN KEY (v) REFERENCES pai(id)"));
        let limite = Instant::now() + Duration::from_secs(3);
        let mut consulta = engine.new_session();
        let esperou = loop {
            let r = engine.execute_in_session_strict(&mut consulta,
                "SELECT COUNT(*) FROM sys.dm_tran_locks WHERE request_status <> 'GRANT'").unwrap();
            if r.rows[0][0] != "0" { break true; }
            if alter.is_finished() || Instant::now() >= limite { break false; }
            std::thread::sleep(Duration::from_millis(5));
        };
        engine.execute_in_session_strict(&mut b.sessao, "COMMIT").unwrap();
        let resultado = alter.join().unwrap();
        assert!(esperou, "ALTER não esperou pelo DELETE no pai: {resultado:?}");
        assert_eq!(cassql_exec::classify_error(&resultado.unwrap_err()).0, 547);
    });
    b.confere(&[("SELECT COUNT(*) FROM sys.foreign_keys WHERE name = 'fk'", "0")]);
}

#[test]
fn checkconstraints_lista_as_violacoes() {
    let mut b = Banco::novo("dbcc_checkconstraints", "CREATE TABLE t(v int); INSERT t VALUES (-1), (NULL), (1); \
        ALTER TABLE t WITH NOCHECK ADD CONSTRAINT ck CHECK (v > 0)");
    let consulta = |b: &mut Banco, cmd: &str| {
        b.engine.execute_in_session_strict(&mut b.sessao, cmd).unwrap().result_sets.remove(0)
    };
    let mut resposta = b.engine.execute_in_session_strict(&mut b.sessao, "DBCC CHECKCONSTRAINTS (t) WITH NO_INFOMSGS").unwrap();
    assert!(resposta.info_messages.is_empty());
    let obter = resposta.result_sets.remove(0);
    assert_eq!(obter.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Table", "Constraint", "Where"]);
    assert_eq!(obter.rows.len(), 1);
    assert!(obter.rows[0][1].to_string_repr().contains("ck"));
    assert_eq!(obter.rows[0][2].to_string_repr(), "[v] = '-1'");
    b.run("ALTER TABLE t NOCHECK CONSTRAINT ck");
    assert!(consulta(&mut b, "DBCC CHECKCONSTRAINTS").rows.is_empty());
    assert_eq!(consulta(&mut b, "DBCC CHECKCONSTRAINTS WITH ALL_CONSTRAINTS").rows.len(), 1);
    assert_eq!(consulta(&mut b, "DBCC CHECKCONSTRAINTS ('dbo.ck')").rows.len(), 1);
    assert_eq!(b.erro("DBCC CHECKCONSTRAINTS (inexistente)"), 2501);
    b.run("UPDATE t SET v = 1 WHERE v < 0");
    assert!(consulta(&mut b, "DBCC CHECKCONSTRAINTS ('dbo.ck')").rows.is_empty());
    let valores = std::iter::repeat_n("(-1)", 201).collect::<Vec<_>>().join(",");
    b.run(&format!("INSERT t VALUES {valores}; ALTER TABLE t CHECK CONSTRAINT ck"));
    assert_eq!(consulta(&mut b, "DBCC CHECKCONSTRAINTS (t)").rows.len(), 200);
    assert_eq!(consulta(&mut b, "DBCC CHECKCONSTRAINTS (t) WITH ALL_ERRORMSGS").rows.len(), 201);
    let id = b.ver("SELECT object_id FROM sys.check_constraints WHERE name = 'ck'");
    assert_eq!(consulta(&mut b, &format!("DBCC CHECKCONSTRAINTS ({id})")).rows.len(), 200);
    b.run("CREATE TABLE pai(id int PRIMARY KEY); INSERT pai VALUES (1); \
        CREATE TABLE filha(id int); INSERT filha VALUES (1), (2), (NULL); \
        ALTER TABLE filha WITH NOCHECK ADD CONSTRAINT fk FOREIGN KEY(id) REFERENCES pai(id)");
    let fk = consulta(&mut b, "DBCC CHECKCONSTRAINTS (filha)");
    assert_eq!(fk.rows.len(), 1);
    assert_eq!(fk.rows[0][2].to_string_repr(), "[id] = '2'");
}

#[test]
fn nome_de_restricao_repetido_e_recusado() {
    for (definicao, tabela) in [
        ("PRIMARY KEY (v)", "v int NOT NULL"), ("UNIQUE (v)", "v int"),
        ("CHECK (v > 0)", "v int"), ("FOREIGN KEY (v) REFERENCES dbo.p(id)", "v int"),
        ("DEFAULT 1 FOR v", "v int"),
    ] {
        let mut b = Banco::novo("nome_restricao", &format!("CREATE SCHEMA outro; CREATE TABLE p(id int PRIMARY KEY); \
            CREATE TABLE a({tabela}); CREATE TABLE b({tabela}); CREATE TABLE outro.t({tabela}); \
            ALTER TABLE a ADD CONSTRAINT repetida {definicao}; CREATE VIEW v_livre AS SELECT 1 AS n"));
        assert_eq!(b.erro(&format!("ALTER TABLE b ADD CONSTRAINT REPETIDA {definicao}")), 2714, "{definicao}");
        assert_eq!(b.erro(&format!("ALTER TABLE b ADD CONSTRAINT v_livre {definicao}")), 2714, "{definicao}");
        assert_eq!(b.erro("CREATE TABLE repetida(v int)"), 2714);
        assert_eq!(b.erro("CREATE VIEW repetida AS SELECT 1 AS n"), 2714);
        b.run(&format!("ALTER TABLE outro.t ADD CONSTRAINT repetida {definicao}"));
        b.run("BEGIN TRAN");
        assert_eq!(b.erro(&format!("ALTER TABLE b ADD CONSTRAINT repetida {definicao}")), 2714);
        b.run("ROLLBACK");
    }
    let mut b = Banco::novo("create_constraint_nome", "CREATE TABLE t(a int CONSTRAINT x CHECK (a > 0)); CREATE TABLE a(v int)");
    assert_eq!(b.erro("CREATE TABLE b(a int CONSTRAINT x CHECK (a > 0))"), 2714);
    assert_eq!(b.erro("CREATE TABLE b(a int CONSTRAINT b CHECK (a > 0))"), 2714);
    assert_eq!(b.erro("CREATE TABLE b(a int CONSTRAINT y CHECK (a > 0), CONSTRAINT Y UNIQUE(a))"), 2714);
    b.confere(&[("SELECT COUNT(*) FROM sys.tables WHERE name = 'b'", "0"),
        ("SELECT COUNT(*) FROM sys.check_constraints WHERE name = 'x'", "1")]);
}

#[test]
fn restricao_sem_nome_sempre_consegue_um() {
    let mut b = Banco::novo("nome_gerado", "CREATE TABLE t(a int, b int); \
        ALTER TABLE t ADD UNIQUE(a); ALTER TABLE t ADD UNIQUE(b); \
        CREATE TABLE a(id int); CREATE TABLE a_b(id int); \
        ALTER TABLE a ADD b_c int DEFAULT 1; ALTER TABLE a_b ADD c int DEFAULT 1; \
        CREATE TABLE c(d_e int DEFAULT 1); CREATE TABLE c_d(e int DEFAULT 1)");
    let uq = "SELECT name FROM sys.key_constraints WHERE parent_object_id = OBJECT_ID('t') ORDER BY name";
    let df = "SELECT name FROM sys.default_constraints ORDER BY name";
    b.confere(&[(uq, "UQ_t_0;UQ_t_0_1"), (df, "DF_a_b_c;DF_a_b_c_1;DF_c_d_e;DF_c_d_e_1")]);
    b.run("ALTER TABLE a DROP CONSTRAINT DF_a_b_c; ALTER TABLE c_d DROP CONSTRAINT DF_c_d_e_1");
    b.confere(&[(df, "DF_a_b_c_1;DF_c_d_e")]);
}

#[test]
fn duas_sessoes_com_o_mesmo_nome_de_restricao() {
    use std::time::{Duration, Instant};
    for (acao, fim) in [
        ("ALTER TABLE a ADD CONSTRAINT ck CHECK (v > 0)", "COMMIT"),
        ("ALTER TABLE a DROP CONSTRAINT ck", "ROLLBACK"),
        ("DROP TABLE a", "ROLLBACK"),
    ] {
        let mut b = Banco::novo("nome_concorrente", "CREATE TABLE a(v int); CREATE TABLE b(v int)");
        if fim == "ROLLBACK" { b.run("ALTER TABLE a ADD CONSTRAINT ck CHECK (v > 0)"); }
        b.run(&format!("BEGIN TRAN; {acao}"));
        let engine = &b.engine;
        std::thread::scope(|scope| {
            let alter = scope.spawn(|| engine.execute_in_session_strict(&mut engine.new_session(),
                "ALTER TABLE b ADD CONSTRAINT ck CHECK (v > 0)"));
            let limite = Instant::now() + Duration::from_secs(3);
            let mut consulta = engine.new_session();
            let esperou = loop {
                let r = engine.execute_in_session_strict(&mut consulta,
                    "SELECT COUNT(*) FROM sys.dm_tran_locks WHERE request_status <> 'GRANT'").unwrap();
                if r.rows[0][0] != "0" { break true; }
                if alter.is_finished() || Instant::now() >= limite { break false; }
                std::thread::sleep(Duration::from_millis(5));
            };
            engine.execute_in_session_strict(&mut b.sessao, fim).unwrap();
            let resultado = alter.join().unwrap();
            assert!(esperou, "{fim}: {resultado:?}");
            assert_eq!(cassql_exec::classify_error(&resultado.unwrap_err()).0, 2714);
        });
        b.confere(&[("SELECT COUNT(*) FROM sys.check_constraints WHERE name = 'ck'", "1")]);
    }
}

#[test]
fn nomes_repetidos_de_antes_continuam_usaveis() {
    let mut b = Banco::novo("nomes_legados", "CREATE TABLE a(v int CONSTRAINT ck CHECK (v > 0)); \
        CREATE TABLE b(v int CONSTRAINT ck_antiga CHECK (v > 0))");
    let mut cat = b.engine.catalog.lock().unwrap();
    let mut table = cat.get_table_in_db("master", "dbo", "b").unwrap().clone();
    table.constraints[0].name = "ck".into();
    cat.replace_table(table).unwrap();
    drop(cat);
    b.run("ALTER TABLE b NOCHECK CONSTRAINT ck; ALTER TABLE b WITH CHECK CHECK CONSTRAINT ck");
    b.confere(&[("SELECT COUNT(*) FROM sys.check_constraints WHERE name = 'ck' AND is_disabled = 0", "2")]);
}

#[test]
fn drop_constraint_tira_o_indice() {
    for tipo in ["PRIMARY KEY", "UNIQUE"] {
        let mut b = Banco::novo("drop_chave", &format!("CREATE TABLE t(id int NOT NULL CONSTRAINT q {tipo}, v int NULL); INSERT t VALUES (1, 10), (2, 20)"));
        for fim in ["ROLLBACK", "COMMIT"] {
            b.run("BEGIN TRAN; ALTER TABLE t DROP CONSTRAINT q; INSERT t VALUES (1, 11)");
            assert_eq!(b.ver("SELECT 1"), "1");
            assert_eq!(indices(&b), "", "{tipo}");
            assert_eq!(indices(&b.queda()), "q:2", "{tipo}, queda antes do {fim}");
            b.run(fim);
            let (esperados, erro) = if fim == "COMMIT" { ("", 0) } else { ("q:2", 2627) };
            confere_chave(&mut b, &format!("{tipo}, {fim}"), esperados, ("INSERT t VALUES (2, 21)", erro));
        }
        assert_eq!(b.ver("SELECT v FROM t ORDER BY v"), "10;11;20", "{tipo}");
    }
}

/// O índice muda de nome também no armazenamento: DROP pelo nome novo tira o certo.
#[test]
fn rename_de_indice_e_de_restricao_leva_o_indice() {
    let casos = [("CREATE UNIQUE INDEX a ON t(id)", "'t.a', 'b', 'INDEX'", "DROP INDEX b ON t", 2601),
        ("ALTER TABLE t ADD CONSTRAINT a UNIQUE (id)", "'t.a', 'b', 'INDEX'", "ALTER TABLE t DROP CONSTRAINT b", 2627),
        ("ALTER TABLE t ADD CONSTRAINT a PRIMARY KEY (id)", "'a', 'b'", "ALTER TABLE t DROP CONSTRAINT b", 2627)];
    for (criar, nomes, tirar, erro) in casos {
        let mut b = Banco::novo("rename_indice", &format!("CREATE TABLE t(id int NOT NULL, v int NULL); INSERT t VALUES (1, 10), (2, 20); {criar}; \
            CREATE INDEX usado ON t(v)"));
        let repetida = "INSERT t VALUES (1, 11)";
        assert_eq!(b.erro(&format!("EXEC sp_rename {}", nomes.replace("'b'", "'USADO'"))), 15335, "{criar}");
        confere_chave(&mut b, &format!("{criar}, nome em uso"), "a:2;usado:2", (repetida, erro));
        b.run(&format!("EXEC sp_rename {nomes}"));
        confere_chave(&mut b, &format!("{criar}, novo nome"), "b:2;usado:2", (repetida, erro));
        assert_eq!(b.ver("SELECT v FROM t WHERE id = 2"), "20", "{criar}");
        b.run(&format!("BEGIN TRAN; {tirar}"));
        // DROP INDEX não vai ao WAL: uma queda antes do COMMIT ainda o confirma, como na 0.2.0.
        if tirar.starts_with("ALTER") {
            assert_eq!(indices(&b.queda()), "b:2;usado:2", "{criar}, queda");
        }
        b.run("ROLLBACK");
        confere_chave(&mut b, &format!("{criar}, ROLLBACK"), "b:2;usado:2", (repetida, erro));
        b.run(tirar);
        confere_chave(&mut b, &format!("{criar}, sem ele"), "usado:2", (repetida, 0));
    }
    let mut b = Banco::novo("rename_desfeito", "CREATE TABLE t(id int NOT NULL, v int NULL); INSERT t VALUES (1, 10), (2, 20); CREATE UNIQUE INDEX a ON t(id)");
    b.run("BEGIN TRAN; EXEC sp_rename 't.a', 'A', 'INDEX'; EXEC sp_rename 't.a', 'b', 'INDEX'");
    assert_eq!((indices(&b), indices(&b.queda())), ("b:2".into(), "a:2".into()));
    b.run("ROLLBACK");
    confere_chave(&mut b, "rename desfeito", "a:2", ("INSERT t VALUES (1, 11)", 2601));
}

/// O índice que não pôde ser atualizado desfaz o comando. Antes a linha saía e a entrada ficava, recusando a chave sem linha.
#[test]
fn exclusao_que_falha_no_indice_e_desfeita() {
    for sql in ["DELETE t WHERE id = 1", "TRUNCATE TABLE t"] {
        let mut b = Banco::novo("falha_indice", "CREATE TABLE t(id int NOT NULL, v int NULL); CREATE UNIQUE INDEX ux ON t(id); INSERT t VALUES (1, 10), (2, 20)");
        b.engine.catalog.lock().unwrap().storage().checkpoint().unwrap();
        let marcador = b.dir.join("indexes.dirty");
        std::fs::create_dir(&marcador).unwrap();
        let falhou = b.erro(sql) != 0;
        std::fs::remove_dir(marcador).unwrap();
        b.run("INSERT t VALUES (9, 90)");
        let repetida = b.erro("INSERT t VALUES (1, 11)");
        assert_eq!((falhou, repetida, b.ver("SELECT COUNT(*) FROM t WHERE id + 0 = 1")), (true, 2601, "1".to_string()), "{sql}");
        b.confere(&[("SELECT * FROM t ORDER BY id", "1,10;2,20;9,90"), ("SELECT v FROM t WHERE id = 1", "10")]);
        confere_chave(&mut b, sql, "ux:3", ("INSERT t VALUES (2, 0)", 2601));
    }
}

/// Pasta da 0.2.0 com repetidas: alterar outra coluna passa, e a chave continua recusada enquanto alguma linha a tiver.
#[test]
fn update_sem_mudar_a_chave_nao_a_confere_de_novo() {
    let b = Banco::novo("chave_igual", "CREATE TABLE t(id int NOT NULL, k varchar(9) NULL, n int NULL); \
        INSERT t VALUES (1, 'AB', 0), (2, 'ab', 0), (3, 'AB', 0), (4, 'cd', 0), (5, 'ef', 0)");
    let uq = cassql_catalog::ConstraintMeta::unique("q", "dbo", "t", vec!["k".into()], false);
    b.engine.catalog.lock().unwrap().add_constraint_in_db("master", "dbo", "t", uq).unwrap();
    let mut b = b.queda();
    for id in [1, 2, 3, 1, 4] {
        assert_eq!(b.erro(&format!("UPDATE t SET n = n + 1 WHERE id = {id}")), 0, "{id}");
    }
    assert_eq!(b.erro("UPDATE t SET n = 9, k = 'AB ' WHERE id = 4"), 2627);
    assert_eq!(b.erro("UPDATE t SET k = CASE k WHEN 'cd' THEN 'ef' ELSE 'cd' END WHERE id IN (4, 5)"), 2627);
    for id in [2, 3] {
        b.run(&format!("UPDATE t SET n = 7 WHERE id = {id}; DELETE t WHERE id = {id}"));
        assert_eq!(b.erro("INSERT t VALUES (6, 'aB', 0)"), 2627, "{id}");
    }
    b.run("DELETE t WHERE id = 1; INSERT t VALUES (6, 'aB', 0)");
    b.confere(&[("SELECT * FROM t ORDER BY id", "4,cd,1;5,ef,0;6,aB,0")]);
}

/// A linha que a ação da FK altera tem a chave conferida, mesmo que o valor novo seja NULL.
#[test]
fn acao_da_fk_confere_a_chave_unica_da_filha() {
    for (acao, filhas) in [("SET NULL", "(1, 1), (2, 2)"), ("SET DEFAULT", "(1, 1), (2, 3)")] {
        let mut b = Banco::novo("fk_unica", &format!("CREATE TABLE p(id int NOT NULL PRIMARY KEY); INSERT p VALUES (1), (2), (3); \
            CREATE TABLE t(id int NOT NULL, pid int NULL DEFAULT 3 UNIQUE REFERENCES p(id) ON DELETE {acao}); INSERT t VALUES {filhas}"));
        assert_eq!(b.erro("DELETE p WHERE id IN (1, 2)"), 2627, "{acao}");
        assert_eq!(b.ver("SELECT COUNT(*) FROM p"), "3", "{acao}");
    }
}

/// Catálogo, textos e índices do armazenamento.
fn retrato(b: &mut Banco) -> String {
    let consultas = ["SELECT s.name, o.name, o.type FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id WHERE o.type <> 'S' ORDER BY s.name, o.name, o.type",
        "SELECT name, is_unique FROM sys.indexes WHERE name IS NOT NULL ORDER BY object_id, name", "SELECT definition FROM sys.sql_modules ORDER BY definition",
        "SELECT name FROM sys.columns WHERE object_id = OBJECT_ID('t') ORDER BY column_id", "SELECT name, is_disabled FROM sys.triggers ORDER BY name",
        "SELECT name, is_disabled FROM sys.check_constraints ORDER BY name"];
    let textos = consultas.map(|q| b.ver(q)).join(" / ");
    assert!(!textos.contains("erro "), "{textos}");
    let cat = b.engine.catalog.lock().unwrap();
    let mut guardados: Vec<_> = cat.storage_ref().list_indexes().into_iter()
        .map(|i| format!("{}:{}", i.name, cat.storage_ref().get_index(&i.name).unwrap().len())).collect();
    guardados.sort_by_key(|nome| nome.to_lowercase());
    textos + " / " + &guardados.join(";")
}

const OBJETOS: &str = "CREATE TABLE p(id int NOT NULL PRIMARY KEY); INSERT p VALUES (1), (2); CREATE TABLE t2(id int NOT NULL CONSTRAINT pk2 PRIMARY KEY); \
    CREATE TABLE t(id int NOT NULL CONSTRAINT pk PRIMARY KEY, v int NULL CONSTRAINT uq UNIQUE, w int NULL CONSTRAINT df DEFAULT 5, \
        CONSTRAINT ck CHECK (id > 0), CONSTRAINT fk FOREIGN KEY (id) REFERENCES p(id)); \
    INSERT t VALUES (1, 10, 1), (2, 20, 2); CREATE INDEX ix ON t(w); CREATE UNIQUE INDEX ux ON t(w, id); CREATE INDEX so_dela ON t2(id)";
const MODULOS: [&str; 5] = ["CREATE VIEW vi AS SELECT id FROM t", "CREATE PROCEDURE pr AS SELECT 1 AS x", "CREATE FUNCTION fu() RETURNS int AS BEGIN RETURN 1 END",
    "CREATE TRIGGER tg ON t AFTER INSERT AS PRINT 'x'", "CREATE VIEW ocupada AS SELECT 2 AS x"];
/// Nome atual e tipo de cada objeto, como no `sp_rename`.
const RENOMES: [&str; 14] = ["'t', {}", "'vi', {}", "'pr', {}", "'fu', {}", "'tg', {}", "'pk', {}", "'uq', {}", "'ck', {}", "'df', {}", "'fk', {}",
    "'t.ix', {}, 'INDEX'", "'t.ux', {}, 'INDEX'", "'t.pk', {}, 'INDEX'", "'t.v', {}, 'COLUMN'"];

fn com_objetos(tag: &str) -> Banco {
    let mut b = Banco::novo(tag, OBJETOS);
    MODULOS.iter().for_each(|sql| b.run(sql));
    b
}

fn renomear(objeto: &str, novo: &str) -> String {
    format!("EXEC sp_rename {}", objeto.replace("{}", &format!("'{novo}'")))
}

/// Igual ao de antes agora, depois de uma queda e depois de reabrir.
#[track_caller]
fn confere_retrato(b: &mut Banco, antes: &str, quando: &str) {
    assert_eq!(retrato(b), antes, "{quando}");
    let mut caiu = b.queda();
    assert_eq!(retrato(&mut caiu), antes, "{quando}, queda");
    let checkdb = caiu.ver("DBCC CHECKDB");
    assert!(checkdb.ends_with(",OK"), "{quando}: {checkdb}");
    assert_eq!(retrato(&mut caiu.queda()), antes, "{quando}, segunda queda");
}

#[test]
fn rename_recusado_nao_muda_nada() {
    let mut b = com_objetos("rename_recusado");
    let antes = retrato(&mut b);
    for objeto in RENOMES.into_iter().chain(["'t.uq', {}, 'INDEX'"]) {
        let usados: &[&str] = match objeto {
            o if o.contains("COLUMN") => &["W"],
            o if o.starts_with("'t.pk'") || o.starts_with("'t.uq'") => &["IX", "UX", "T2", "PK2", "CK", "OCUPADA"],
            o if o.contains("INDEX") => &["PK"],
            o if o.starts_with("'pk'") || o.starts_with("'uq'") => &["IX", "UX", "T2", "PK2", "CK", "OCUPADA"],
            _ => &["T2", "PK2", "OCUPADA"],
        };
        for (novo, erro) in usados.iter().map(|n| (*n, 15335)).chain([("", 15004), ("  ", 15004)]) {
            let sql = renomear(objeto, novo);
            assert_eq!(b.erro(&sql), erro, "{sql}");
            assert_eq!(retrato(&mut b), antes, "{sql}");
            b.run("BEGIN TRAN");
            assert_eq!(b.erro(&sql), erro, "{sql}");
            b.run("IF @@TRANCOUNT > 0 ROLLBACK");
        }
        confere_retrato(&mut b, &antes, objeto);
    }
    // Nome antigo que não existe, com o novo livre, em uso e vazio. Medido no SQL Server 2025.
    for (args, erro) in [("'ix', 'novo', 'INDEX'", 15248), ("'nada.ix', 'novo', 'INDEX'", 15248), ("'t.nada', 'ux', 'INDEX'", 15248), ("'ix', '', 'INDEX'", 15004),
        ("'v', 'novo', 'COLUMN'", 15248), ("'t.nada', 'novo', 'COLUMN'", 15248), ("'t.nada', 'w', 'COLUMN'", 15248), ("'t.nada', '', 'COLUMN'", 15004),
        ("'nada', 'novo'", 15225), ("'nada', 't2'", 15225), ("'nada', ''", 15004),
        ("'t', NULL", 15223), ("'t.v', NULL, 'COLUMN'", 15223), ("'t.ix', NULL, 'INDEX'", 15223), ("@objname = 't', @newname = NULL", 15223)] {
        assert_eq!(b.erro(&format!("EXEC sp_rename {args}")), erro, "{args}");
        confere_retrato(&mut b, &antes, args);
    }
    // As demais restrições podem ter o nome de um índice da tabela, e a chave, o de um índice de outra. Medido no SQL Server 2025.
    for (nome, novo) in [("ck", "ix"), ("df", "ix"), ("fk", "ux"), ("pk", "so_dela"), ("uq", "so_dela")] {
        b.run(&format!("EXEC sp_rename '{nome}', '{novo}'"));
        assert_ne!(retrato(&mut b), antes, "{nome}");
        b.run(&format!("EXEC sp_rename '{novo}', '{nome}'"));
        assert_eq!(retrato(&mut b), antes, "{nome}");
    }
    // O texto 'NULL' é um nome como outro.
    for (objeto, volta) in [("'t', {}", "'NULL', 't'"), ("'t.v', {}, 'COLUMN'", "'t.NULL', 'v', 'COLUMN'"), ("'t.ix', {}, 'INDEX'", "'t.NULL', 'ix', 'INDEX'")] {
        b.run(&renomear(objeto, "NULL"));
        assert!(retrato(&mut b).contains("NULL"), "{objeto}");
        b.run(&format!("EXEC sp_rename {volta}"));
        assert_eq!(retrato(&mut b), antes, "{objeto}");
    }
    // Nome de índice só precisa ser único na tabela, e trocar só a caixa é aceito.
    b.run("EXEC sp_rename 't.ix', 'so_dela', 'INDEX'; EXEC sp_rename 't.so_dela', 'ix', 'INDEX'");
    for (objeto, novo) in RENOMES.iter().zip(["T", "VI", "PR", "FU", "TG", "PK", "UQ", "CK", "DF", "FK", "IX", "UX", "Pk", "V"]) {
        b.run(&renomear(objeto, novo));
    }
    // O `sp_rename` grava o nome entre colchetes na definição.
    let comparavel = |texto: &str| texto.to_lowercase().replace(['[', ']'], "");
    assert_eq!(comparavel(&retrato(&mut b)), comparavel(&antes));
}

/// ROLLBACK e queda em qualquer ponto de um rename aberto: o objeto está inteiro, com o nome antigo.
#[test]
fn rename_aberto_volta_ao_nome_antigo() {
    for objeto in RENOMES {
        let mut b = com_objetos("rename_aberto");
        let antes = retrato(&mut b);
        b.engine.catalog.lock().unwrap().storage().checkpoint().unwrap();
        let anterior = pasta("anterior");
        copiar(&b.dir, &anterior);
        b.run(&format!("BEGIN TRAN; {}", renomear(objeto, "novo")));
        assert_ne!(retrato(&mut b), antes, "{objeto}");
        for voltam in [&[][..], &["catalog_meta.json"], &["indexes.json"], &["catalog_meta.json", "indexes.json"]] {
            let caiu = pasta("meio");
            copiar(&b.dir, &caiu);
            for arquivo in voltam { std::fs::copy(anterior.join(arquivo), caiu.join(arquivo)).unwrap(); }
            assert_eq!(retrato(&mut Banco::abrir(caiu)), antes, "{objeto}, queda com {voltam:?} de antes");
        }
        b.run("ROLLBACK");
        confere_retrato(&mut b, &antes, objeto);
        b.run(&renomear(objeto, "novo"));
        let depois = retrato(&mut b);
        assert!(depois != antes && depois.contains("novo"), "{objeto}: {depois}");
        confere_retrato(&mut b, &depois, objeto);
        let _ = std::fs::remove_dir_all(anterior);
    }
}

/// O segundo passo do rename falha: ao gravar o catálogo e ao recriar o índice (1902).
#[test]
fn falha_no_meio_do_rename_devolve_o_objeto() {
    for aberta in [false, true] {
        let mut b = com_objetos("rename_falha");
        let antes = retrato(&mut b);
        for objeto in RENOMES {
            let trava = b.dir.join("catalog_meta.json.tmp");
            if aberta { b.run("BEGIN TRAN"); }
            std::fs::create_dir(&trava).unwrap();
            assert_ne!(b.erro(&renomear(objeto, "novo")), 0, "{objeto}");
            assert_eq!(retrato(&mut b), antes, "{objeto}, {aberta}");
            std::fs::remove_dir(&trava).unwrap();
            if aberta { b.run("IF @@TRANCOUNT > 0 COMMIT"); }
            confere_retrato(&mut b, &antes, objeto);
        }
        {
            let mut cat = b.engine.catalog.lock().unwrap();
            let mut t = cat.get_table_in_db("master", "dbo", "t").unwrap().clone();
            t.indexes.iter_mut().for_each(|i| i.is_clustered = true);
            cat.replace_table(t).unwrap();
        }
        let antes = retrato(&mut b);
        let objeto = "'t.ix', {}, 'INDEX'";
        if aberta { b.run("BEGIN TRAN"); }
        assert_eq!(b.erro(&renomear(objeto, "novo")), 1902, "{objeto}");
        if aberta { b.run("IF @@TRANCOUNT > 0 COMMIT"); }
        confere_retrato(&mut b, &antes, objeto);
    }
}

#[test]
fn transfer_para_schema_com_o_nome_em_uso() {
    let mut b = com_objetos("transfer_em_uso");
    b.run("CREATE SCHEMA s2");
    for sql in ["CREATE VIEW s2.t AS SELECT 5 AS x", "CREATE TABLE s2.vi(id int NOT NULL CONSTRAINT pr PRIMARY KEY)", "CREATE TABLE s2.p(id int)"] { b.run(sql); }
    let antes = retrato(&mut b);
    for nome in ["t", "vi", "pr", "p"] {
        for sql in [format!("ALTER SCHEMA s2 TRANSFER dbo.{nome}"), format!("BEGIN TRAN; ALTER SCHEMA s2 TRANSFER dbo.{nome}")] {
            assert_eq!(b.erro(&sql), 15530, "{sql}");
            b.run("IF @@TRANCOUNT > 0 ROLLBACK");
            confere_retrato(&mut b, &antes, &sql);
        }
    }
    b.run("ALTER SCHEMA s2 TRANSFER dbo.fu; ALTER SCHEMA s2 TRANSFER dbo.t2");
    assert_eq!(b.ver("SELECT COUNT(*) FROM s2.t2"), "0");
}

/// O rename que falha depois de levar as permissões: elas continuam no nome antigo, e o novo não guarda sobra.
#[test]
fn rename_que_falha_mantem_as_permissoes() {
    let mut b = com_objetos("rename_perms");
    b.run("CREATE USER u WITHOUT LOGIN; GRANT SELECT ON t TO u; DENY UPDATE (v) ON t TO u; GRANT SELECT ON vi TO u; DENY EXECUTE ON pr TO u; GRANT EXECUTE ON fu TO u");
    let antes = b.ver(PERMS);
    assert_eq!(antes.matches(';').count(), 4, "{antes}");
    for objeto in RENOMES {
        for fim in ["", "COMMIT", "ROLLBACK"] {
            let trava = b.dir.join("catalog_meta.json.tmp");
            if !fim.is_empty() { b.run("BEGIN TRAN"); }
            std::fs::create_dir(&trava).unwrap();
            assert_ne!(b.erro(&renomear(objeto, "nome_q7")), 0, "{objeto}");
            std::fs::remove_dir(&trava).unwrap();
            if !fim.is_empty() { b.run(&format!("IF @@TRANCOUNT > 0 {fim}")); }
            b.confere(&[(PERMS, &antes)]);
            let guardadas = std::fs::read_to_string(b.dir.join("security.json")).unwrap();
            assert!(!guardadas.contains("nome_q7"), "{objeto} {fim}");
        }
    }
    // O nome antigo não existe, e o novo é de quem tem permissões.
    for args in ["'t.nada', 'v', 'COLUMN'", "'nada', 'vi'", "'nada', 't'", "'nada.v', 'v', 'COLUMN'"] {
        assert_ne!(b.erro(&format!("EXEC sp_rename {args}")), 0, "{args}");
        b.confere(&[(PERMS, &antes)]);
    }
    b.run("EXEC sp_rename 't', 'nome_q7'; EXEC sp_rename 'nome_q7.v', 'v9', 'COLUMN'");
    b.confere(&[(PERMS, &antes.replace("t:SELECT", "nome_q7:SELECT").replace("t:UPDATE", "nome_q7:UPDATE").split(';').map(String::from).collect::<std::collections::BTreeSet<_>>()
        .into_iter().collect::<Vec<_>>().join(";"))]);
}

/// ALTER TABLE que só muda o catálogo e TRANSFER usam o caminho do rename: falha ao gravar, ROLLBACK e queda devolvem tudo, e o
/// COMMIT mantém tudo.
#[test]
fn alter_e_transfer_ficam_inteiros_ou_nao_mudam() {
    for sql in ["ALTER TABLE t DROP CONSTRAINT uq", "ALTER TABLE t ADD CONSTRAINT q2 UNIQUE (w)", "ALTER TABLE t ADD CONSTRAINT c2 CHECK (v > 0)",
        "ALTER TABLE t NOCHECK CONSTRAINT ck", "ALTER TABLE t DISABLE TRIGGER tg", "ALTER SCHEMA s2 TRANSFER dbo.t", "ALTER SCHEMA s2 TRANSFER dbo.p",
        "ALTER SCHEMA s2 TRANSFER dbo.vi", "ALTER SCHEMA s2 TRANSFER dbo.pr"] {
        let mut b = com_objetos("alter_transfer");
        b.run("CREATE SCHEMA s2");
        let antes = retrato(&mut b);
        for aberta in [false, true] {
            let trava = b.dir.join("catalog_meta.json.tmp");
            if aberta { b.run("BEGIN TRAN"); }
            std::fs::create_dir(&trava).unwrap();
            assert_ne!(b.erro(sql), 0, "{sql}");
            std::fs::remove_dir(&trava).unwrap();
            if aberta { b.run("IF @@TRANCOUNT > 0 COMMIT"); }
            confere_retrato(&mut b, &antes, &format!("{sql}, falha, {aberta}"));
        }
        b.run(&format!("BEGIN TRAN; {sql}"));
        assert_eq!(retrato(&mut b.queda()), antes, "{sql}, queda");
        b.run("ROLLBACK");
        confere_retrato(&mut b, &antes, sql);
        b.run(&format!("BEGIN TRAN; {sql}; COMMIT"));
        let depois = retrato(&mut b);
        assert_ne!(depois, antes, "{sql}");
        confere_retrato(&mut b, &depois, sql);
    }
}

/// DROP que falha ao gravar o catálogo: o objeto e a propriedade dele continuam.
#[test]
fn drop_que_falha_ao_gravar_devolve_objeto_e_propriedade() {
    let mut b = Banco::novo("drop_falha", "CREATE TABLE t(id int)");
    b.run("CREATE SCHEMA s");
    b.run("CREATE PROCEDURE p AS SELECT 1");
    b.run("CREATE FUNCTION f() RETURNS int AS BEGIN RETURN 1 END");
    b.run("CREATE TRIGGER tr ON t AFTER INSERT AS SELECT 1");
    b.run("CREATE SEQUENCE sq");
    b.run("CREATE SYNONYM sn FOR t");
    b.run("CREATE TYPE tp FROM int");
    for (tipo, nome) in [("PROCEDURE", "p"), ("FUNCTION", "f"), ("TRIGGER", "tr"), ("SEQUENCE", "sq"), ("SYNONYM", "sn")] {
        b.run(&format!("EXEC sp_addextendedproperty 'd', 'x', 'SCHEMA', 'dbo', '{tipo}', '{nome}'"));
    }
    b.run("EXEC sp_addextendedproperty 'd', 'x', 'SCHEMA', 's'");
    let estado = "SELECT (SELECT COUNT(*) FROM sys.objects WHERE name IN ('p','f','tr','sq','sn')), \
        (SELECT COUNT(*) FROM sys.schemas WHERE name = 's'), (SELECT COUNT(*) FROM sys.types WHERE name = 'tp'), \
        (SELECT COUNT(*) FROM sys.extended_properties)";
    for sql in ["DROP PROCEDURE p", "DROP FUNCTION f", "DROP TRIGGER tr", "DROP SEQUENCE sq", "DROP SYNONYM sn", "DROP SCHEMA s", "DROP TYPE tp"] {
        let trava = b.dir.join("catalog_meta.json.tmp");
        std::fs::create_dir(&trava).unwrap();
        assert_ne!(b.erro(sql), 0, "{sql}");
        std::fs::remove_dir(&trava).unwrap();
        assert_eq!(b.ver(estado), "5,1,1,6", "{sql}");
    }
}

/// DROP CONSTRAINT e DROP TABLE levam as propriedades da restrição, e o ROLLBACK as devolve.
#[test]
fn propriedade_de_restricao_sai_com_ela_e_volta_no_rollback() {
    let mut b = Banco::novo("prop_restricao", "CREATE TABLE ga(id int CONSTRAINT ck CHECK (id > 0))");
    b.run("EXEC sp_addextendedproperty 'd', 'a', 'SCHEMA', 'dbo', 'TABLE', 'ga', 'CONSTRAINT', 'ck'");
    b.run("EXEC sp_addextendedproperty 'e', 'b', 'SCHEMA', 'dbo', 'CONSTRAINT', 'ck'");
    let conta = "SELECT COUNT(*) FROM sys.extended_properties";
    for sql in ["ALTER TABLE ga DROP CONSTRAINT ck", "DROP TABLE ga"] {
        b.run("BEGIN TRAN");
        b.run(sql);
        assert_eq!(b.engine.execute_in_session_strict(&mut b.sessao, conta).unwrap().rows[0][0], "0", "{sql}");
        b.run("ROLLBACK");
        b.confere(&[(conta, "2")]);
    }
    b.run("ALTER TABLE ga DROP CONSTRAINT ck");
    b.confere(&[(conta, "0")]);
}

/// `sp_*extendedproperty` dentro de transação é desfeito pelo ROLLBACK e pela recuperação.
#[test]
fn propriedade_em_transacao_e_desfeita() {
    let mut b = Banco::novo("prop_tran", "CREATE TABLE t(id int, v int)");
    b.run("EXEC sp_addextendedproperty 'd', 'antes'");
    b.run("EXEC sp_addextendedproperty 'd', 'col', 'SCHEMA', 'dbo', 'TABLE', 't', 'COLUMN', 'v'");
    let todas = "SELECT class, minor_id, CAST(value AS varchar(10)) FROM sys.extended_properties ORDER BY class, minor_id";
    let antes = b.ver(todas);
    for ddl in ["SELECT 1", "ALTER TABLE t DROP COLUMN id", "DROP TABLE t"] {
        b.run("BEGIN TRAN");
        b.run("EXEC sp_updateextendedproperty 'd', 'depois'");
        b.run("EXEC sp_addextendedproperty 'novo', 'x'");
        b.run("EXEC sp_updateextendedproperty 'd', 'mudou', 'SCHEMA', 'dbo', 'TABLE', 't', 'COLUMN', 'v'");
        b.run("EXEC sp_addextendedproperty 'novo', 'x', 'SCHEMA', 'dbo', 'TABLE', 't'");
        b.run(ddl);
        b.confere_queda(&[(todas, &antes)]);
        b.run("ROLLBACK");
        b.confere(&[(todas, &antes)]);
    }
    b.run("BEGIN TRAN; EXEC sp_dropextendedproperty 'd'; ROLLBACK");
    b.confere(&[(todas, &antes)]);
}

/// Com o DDL do objeto aberto, `sp_*extendedproperty` de outra sessão espera a trava dele.
#[test]
fn propriedade_espera_o_ddl_do_objeto() {
    let mut b = Banco::novo("prop_trava", "CREATE TABLE t(id int, v int CONSTRAINT ck CHECK (v > 0))");
    b.run("CREATE SCHEMA s");
    b.run("CREATE PROCEDURE p AS SELECT 1");
    b.run("CREATE TRIGGER tr ON t AFTER INSERT AS SELECT 1");
    let alvos = ["'SCHEMA', 'dbo', 'TABLE', 't'", "'SCHEMA', 'dbo', 'TABLE', 't', 'COLUMN', 'id'",
        "'SCHEMA', 'dbo', 'TABLE', 't', 'CONSTRAINT', 'ck'", "'SCHEMA', 'dbo', 'CONSTRAINT', 'ck'", "'SCHEMA', 'dbo', 'TRIGGER', 'tr'"];
    let mut casos: Vec<(&str, String)> = alvos.iter().map(|a| ("ALTER TABLE t DROP COLUMN id", a.to_string())).collect();
    casos.push(("DROP PROCEDURE p", "'SCHEMA', 'dbo', 'PROCEDURE', 'p'".into()));
    casos.push(("DROP SCHEMA s", "'SCHEMA', 's'".into()));
    let mut outra = b.engine.new_session();
    b.engine.execute_in_session_strict(&mut outra, "SET LOCK_TIMEOUT 0").unwrap();
    for (ddl, alvo) in &casos {
        b.run("BEGIN TRAN");
        b.run(ddl);
        let sql = format!("EXEC sp_addextendedproperty 'd', 'x', {alvo}");
        let erro = b.engine.execute_in_session_strict(&mut outra, &sql).unwrap_err();
        assert_eq!(cassql_exec::classify_error(&erro).0, 1222, "{ddl}: {sql}: {erro}");
        b.run("ROLLBACK");
        b.engine.execute_in_session_strict(&mut outra, &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        b.engine.execute_in_session_strict(&mut outra, &format!("EXEC sp_dropextendedproperty 'd', {alvo}")).unwrap();
    }
}

/// `sp_rename` de restrição e do índice dela mantém id, propriedades, estado e ordem; o ROLLBACK devolve o nome.
#[test]
fn sp_rename_de_restricao_preserva_a_definicao() {
    let mut b = Banco::novo("rename_restricao", "CREATE TABLE t(id int NOT NULL, v int CONSTRAINT ck CHECK (v > 0))");
    b.run("ALTER TABLE t ADD CONSTRAINT pk PRIMARY KEY (id DESC)");
    b.run("ALTER TABLE t NOCHECK CONSTRAINT ck");
    b.run("EXEC sp_addextendedproperty 'd', 'ck', 'SCHEMA', 'dbo', 'CONSTRAINT', 'ck'");
    b.run("EXEC sp_addextendedproperty 'd', 'pk', 'SCHEMA', 'dbo', 'CONSTRAINT', 'pk'");
    let estado = [
        "SELECT object_id, is_disabled, is_not_trusted FROM sys.check_constraints",
        "SELECT object_id FROM sys.key_constraints",
        "SELECT CAST(is_descending_key AS int) FROM sys.index_columns WHERE object_id = OBJECT_ID('t') AND index_id = 1",
        "SELECT major_id, CAST(value AS varchar(5)) FROM sys.extended_properties ORDER BY 2",
    ];
    let antes = estado.map(|sql| b.ver(sql));
    let nomes = |b: &mut Banco| (b.ver("SELECT name FROM sys.check_constraints"), b.ver("SELECT name FROM sys.key_constraints"));
    assert_eq!(b.erro("EXEC sp_rename 'ck', 'pk'"), 15335);
    b.run("BEGIN TRAN; EXEC sp_rename 'ck', 'ck2'; EXEC sp_rename 't.pk', 'pk2', 'INDEX'; ROLLBACK");
    assert_eq!(nomes(&mut b), ("ck".into(), "pk".into()));
    assert_eq!(estado.map(|sql| b.ver(sql)), antes);
    b.run("EXEC sp_rename 'ck', 'ck2'; EXEC sp_rename 't.pk', 'pk2', 'INDEX'; EXEC sp_rename 'pk2', 'pk3'");
    assert_eq!(nomes(&mut b), ("ck2".into(), "pk3".into()));
    assert_eq!(estado.map(|sql| b.ver(sql)), antes);
}

#[test]
fn tipo_impede_drop_schema_e_so_e_transferido_com_type() {
    let mut b = Banco::novo("transfer_tipo", "CREATE SCHEMA a; CREATE SCHEMA b; CREATE TYPE a.livre FROM int");
    let antes = [("SELECT SCHEMA_NAME(schema_id) FROM sys.types WHERE name = 'livre'", "a")];
    assert_eq!(b.erro("DROP SCHEMA a"), 3729);
    assert_eq!(b.erro("ALTER SCHEMA b TRANSFER a.livre"), 15151);
    b.run("BEGIN TRAN; ALTER SCHEMA b TRANSFER TYPE::a.livre");
    b.confere_queda(&antes);
    b.run("ROLLBACK");
    b.confere(&antes);
    b.run("ALTER SCHEMA b TRANSFER TYPE::a.livre; DROP SCHEMA a");
    b.confere(&[("SELECT SCHEMA_NAME(schema_id) FROM sys.types WHERE name = 'livre'", "b")]);
}

#[test]
fn transfer_de_tipo_apaga_as_permissoes_e_rollback_as_restaura() {
    let mut b = Banco::novo("transfer_tipo_perm", "CREATE SCHEMA a; CREATE SCHEMA b; CREATE TYPE a.livre FROM int; \
        CREATE USER u WITHOUT LOGIN; GRANT EXECUTE ON TYPE::a.livre TO u");
    let q = "SELECT COUNT(*) FROM sys.database_permissions WHERE class = 6";
    b.confere(&[(q, "1")]);
    b.run("BEGIN TRAN; ALTER SCHEMA b TRANSFER TYPE::a.livre");
    b.confere_vivo("transferido", &[(q, "0")]);
    b.confere_queda(&[(q, "1")]);
    b.run("ROLLBACK");
    b.confere(&[(q, "1")]);
    b.run("ALTER SCHEMA b TRANSFER TYPE::a.livre");
    b.confere(&[(q, "0")]);
}

/// Permissões e mensagens do TRANSFER medidas no SQL Server (`{o}` é o objeto, `{s}` a classe).
#[test]
fn transfer_confere_destino_e_origem_como_no_sql_server() {
    const DESTINO: &str = "Cannot alter the schema 'tb', because it does not exist or you do not have permission.";
    let alter_d = "GRANT ALTER ON SCHEMA::tb TO u";
    let control_d = "GRANT CONTROL ON SCHEMA::tb TO u";
    let any = "GRANT ALTER ANY SCHEMA TO u";
    let ddl = "ALTER ROLE db_ddladmin ADD MEMBER u";
    let control_o = "GRANT CONTROL ON {s}ta.x TO u";
    // Ok(true) aceito; Ok(false) recusa na origem; Err recusa no destino
    let casos: &[(&[&str], Result<bool, ()>)] = &[
        (&[], Err(())),
        (&[alter_d], Ok(false)),
        (&[alter_d, "GRANT ALTER ON SCHEMA::ta TO u"], Ok(false)),
        (&[alter_d, control_o], Ok(true)),
        (&[alter_d, "GRANT CONTROL ON SCHEMA::ta TO u"], Ok(true)),
        (&[control_o], Err(())),
        (&[control_d, control_o], Ok(true)),
        (&[any, control_o], Ok(true)),
        (&[ddl], Ok(false)),
        (&[ddl, control_o], Ok(true)),
        (&[control_d, control_o, "DENY ALTER ON SCHEMA::tb TO u"], Err(())),
    ];
    for (tipo, criar, classe, nome) in [(false, "CREATE TABLE ta.x(id int)", "", "object"), (true, "CREATE TYPE ta.x FROM int", "TYPE::", "type")] {
        let mut extra = vec![(vec![alter_d, "GRANT ALTER ON ta.x TO u"], Ok(false))];
        if tipo {
            extra.clear();
        }
        let todos = casos.iter().map(|(g, r)| (g.to_vec(), *r)).chain(extra);
        for (i, (grants, esperado)) in todos.enumerate() {
            let mut b = Banco::novo("transfer_medida", "CREATE SCHEMA ta; CREATE SCHEMA tb; CREATE USER u WITHOUT LOGIN");
            b.run(criar);
            for g in &grants {
                b.run(&g.replace("{s}", classe));
            }
            b.run("EXECUTE AS USER = 'u'");
            let sql = format!("ALTER SCHEMA tb TRANSFER {classe}ta.x");
            let obtido = b.engine.execute_in_session_strict(&mut b.sessao, &sql).map(|_| ())
                .map_err(|e| (cassql_exec::classify_error(&e).0, e.to_string()));
            match esperado {
                Ok(true) => assert!(obtido.is_ok(), "{nome} {i}: {obtido:?}"),
                _ => {
                    let msg = match esperado {
                        Err(()) => DESTINO.to_string(),
                        _ => format!("Cannot transfer the {nome} 'x', because it does not exist or you do not have permission."),
                    };
                    let (numero, texto) = obtido.expect_err(&format!("{nome} {i}"));
                    assert_eq!(numero, 15151, "{nome} {i}: {texto}");
                    assert!(texto.contains(&msg), "{nome} {i}: {texto}");
                }
            }
        }
    }
    // objeto que não existe na origem
    for (classe, nome) in [("", "object"), ("TYPE::", "type")] {
        let mut b = Banco::novo("transfer_inexistente", "CREATE SCHEMA ta; CREATE SCHEMA tb; CREATE USER u WITHOUT LOGIN");
        b.run(alter_d);
        b.run("EXECUTE AS USER = 'u'");
        let sql = format!("ALTER SCHEMA tb TRANSFER {classe}ta.nao");
        let erro = b.engine.execute_in_session_strict(&mut b.sessao, &sql).map(|_| ()).expect_err(nome);
        let texto = erro.to_string();
        assert_eq!(cassql_exec::classify_error(&erro).0, 15151, "{nome}: {texto}");
        let msg = "Cannot find the object 'nao', because it does not exist or you do not have permission.".replace("object", nome);
        assert!(texto.contains(&msg), "{nome}: {texto}");
    }
}

#[test]
fn schemas_de_papel_fixo() {
    let mut b = Banco::novo("papel_fixo", "CREATE TABLE db_datareader.t9 (id int)");
    assert_eq!(b.erro("CREATE SCHEMA db_owner"), 2714);
    assert_eq!(b.ver("SELECT SCHEMA_ID('db_owner'), SCHEMA_NAME(16384)"), "16384,db_owner");
    b.run("DROP TABLE db_datareader.t9");
    let q = "SELECT schema_id, principal_id FROM sys.schemas WHERE name = 'db_datareader'";
    b.run("BEGIN TRAN; DROP SCHEMA db_datareader; ROLLBACK");
    b.confere(&[(q, "16390,16390")]);
    b.run("DROP SCHEMA db_datareader");
    b.run("BEGIN TRAN; CREATE SCHEMA db_datareader AUTHORIZATION db_datareader; ROLLBACK");
    b.confere(&[(q, "")]);
    b.run("CREATE SCHEMA db_datareader AUTHORIZATION db_datareader");
    b.confere(&[(q, "16390,16390")]);
    let bak = b.dir.join("d.bak").display().to_string();
    b.run("CREATE DATABASE d");
    b.run("USE d");
    b.run("DROP SCHEMA db_datawriter");
    b.run(&format!("USE master; BACKUP DATABASE d TO DISK = '{bak}'; RESTORE DATABASE e FROM DISK = '{bak}'"));
    b.confere(&[("SELECT name FROM e.sys.schemas WHERE name IN ('db_datareader', 'db_datawriter')", "db_datareader")]);
}
