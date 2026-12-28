use cassql_exec::{classify_error, Engine, SessionState};
use std::path::PathBuf;

struct Banco {
    engine: Engine,
    dir: PathBuf,
}

impl Banco {
    fn novo() -> Self {
        let dir = std::env::temp_dir().join(format!("cassql_reserva_{}", uuid::Uuid::new_v4()));
        let engine = Engine::open(dir.clone()).unwrap();
        let banco = Self { engine, dir };
        banco.run(&mut banco.engine.new_session(), "CREATE TABLE t(id int PRIMARY KEY, saldo int); INSERT t VALUES(1,1600),(2,0),(3,0)");
        banco
    }

    fn run(&self, s: &mut SessionState, sql: &str) -> Vec<Vec<String>> {
        self.engine.execute_in_session_strict(s, sql).unwrap_or_else(|err| panic!("{sql}: {err}")).rows
    }

    fn erro(&self, s: &mut SessionState, sql: &str) -> i32 {
        self.engine.execute_in_session_strict(s, sql).map_or_else(|err| classify_error(&err).0, |_| 0)
    }
}

impl Drop for Banco {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn updlock_nao_perde_alteracao() {
    let b = Banco::novo();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let mut s = b.engine.new_session();
                for _ in 0..200 {
                    b.run(&mut s, "DECLARE @s int; BEGIN TRAN; SELECT @s=saldo FROM t WITH (UPDLOCK) WHERE id=1; \
                        UPDATE t SET saldo=@s-1 WHERE id=1; COMMIT");
                }
                b.engine.close_session(&mut s);
            });
        }
    });
    assert_eq!(b.run(&mut b.engine.new_session(), "SELECT saldo FROM t WHERE id=1"), [["0"]]);
}

#[test]
fn updlock_holdlock_insere_uma_vez() {
    for sql in [
        "BEGIN TRAN; IF NOT EXISTS (SELECT 1 FROM t WITH (UPDLOCK,HOLDLOCK) WHERE id=9) INSERT t VALUES (9,0); COMMIT",
        "INSERT t SELECT 9,0 WHERE NOT EXISTS (SELECT 1 FROM t WITH (UPDLOCK,HOLDLOCK) WHERE id=9)",
        "MERGE t WITH (HOLDLOCK) AS alvo USING (SELECT 9 AS id) s ON alvo.id=s.id WHEN NOT MATCHED THEN INSERT VALUES(s.id,0);",
    ] {
        let b = Banco::novo();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let mut s = b.engine.new_session();
                    b.run(&mut s, sql);
                    b.engine.close_session(&mut s);
                });
            }
        });
        assert_eq!(b.run(&mut b.engine.new_session(), "SELECT COUNT(*) FROM t WHERE id=9"), [["1"]]);
    }
}

#[test]
fn serializable_nao_ve_fantasma() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut c, "SET LOCK_TIMEOUT 0");
    b.run(&mut a, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRAN");
    assert!(b.run(&mut a, "SELECT id FROM t WHERE id=9").is_empty());
    assert_eq!(b.erro(&mut c, "INSERT t VALUES (9,0)"), 1222);
    b.run(&mut c, "INSERT t VALUES (10,0)");
    b.run(&mut a, "COMMIT; BEGIN TRAN; SELECT id FROM t WHERE id>8");
    assert_eq!(b.erro(&mut c, "INSERT t VALUES (11,0)"), 1222);
    b.run(&mut a, "COMMIT");
    b.run(&mut c, "INSERT t VALUES (9,0)");
}

#[test]
fn repeatable_read_segura_a_linha_lida() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut c, "SET LOCK_TIMEOUT 0");
    b.run(&mut a, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; BEGIN TRAN; SELECT saldo FROM t WHERE id=1");
    assert_eq!(b.erro(&mut c, "UPDATE t SET saldo=0 WHERE id=1"), 1222);
    b.run(&mut c, "UPDATE t SET saldo=1 WHERE id=2; INSERT t VALUES(9,0)");
    b.run(&mut a, "COMMIT");
    b.run(&mut c, "UPDATE t SET saldo=0 WHERE id=1");
}

#[test]
fn readpast_pula_a_linha_presa() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET saldo=10 WHERE id=1");
    assert_eq!(b.run(&mut c, "BEGIN TRAN; SELECT id FROM t WITH (UPDLOCK,READPAST) ORDER BY id"), [["2"], ["3"]]);
    b.run(&mut c, "COMMIT");
    b.run(&mut a, "ROLLBACK");
}

#[test]
fn r2_readpast_rejeita_isolamento_efetivo_incompativel() {
    let b = Banco::novo();
    for dica in ["HOLDLOCK", "SERIALIZABLE"] {
        let mut s = b.engine.new_session();
        let sql = format!("SELECT id FROM t WITH ({dica},READPAST)");
        assert_eq!(b.erro(&mut s, &sql), 650, "dica {dica}");
    }
    for isolamento in ["SERIALIZABLE", "READ UNCOMMITTED"] {
        let mut s = b.engine.new_session();
        let sql = format!("SET TRANSACTION ISOLATION LEVEL {isolamento}; SELECT id FROM t WITH (READPAST)");
        assert_eq!(b.erro(&mut s, &sql), 650, "{isolamento}, sem transação");
        let error = b.engine.execute_in_session_strict(&mut s, &sql).unwrap_err();
        assert_eq!(classify_error(&error).3, "You can only specify the READPAST lock in the READ COMMITTED or REPEATABLE READ isolation levels.");
        assert_eq!(b.erro(&mut s, &format!("SET TRANSACTION ISOLATION LEVEL {isolamento}; \
            SELECT id FROM t WITH (READPAST); INSERT t VALUES (99,0)")), 650);
        assert_eq!(b.run(&mut s, "SELECT COUNT(*) FROM t WHERE id=99"), [["0"]]);
        assert_eq!(b.run(&mut s, &format!("SET TRANSACTION ISOLATION LEVEL {isolamento}; BEGIN TRAN; \
            BEGIN TRY SELECT id FROM t WITH (READPAST); INSERT t VALUES (99,0); END TRY \
            BEGIN CATCH SELECT ERROR_NUMBER(),XACT_STATE(); ROLLBACK; END CATCH")), [["650", "-1"]]);
        let sql = format!("SET TRANSACTION ISOLATION LEVEL {isolamento}; BEGIN TRAN; BEGIN TRY \
            SELECT id FROM t WITH (READPAST); END TRY BEGIN CATCH SELECT ERROR_NUMBER(),XACT_STATE(); \
            END CATCH; ROLLBACK");
        assert_eq!(b.run(&mut s, &sql), [["650", "-1"]], "{isolamento}, com transação");
    }
}

#[test]
fn r2_readpast_hint_readcommitted_vence_serializable_da_sessao() {
    for dica in ["READCOMMITTED", "READCOMMITTEDLOCK", "REPEATABLEREAD"] {
        let b = Banco::novo();
        let mut writer = b.engine.new_session();
        let mut reader = b.engine.new_session();
        let mut inserter = b.engine.new_session();
        b.run(&mut writer, "BEGIN TRAN; UPDATE t SET saldo=10 WHERE id=1");
        b.run(&mut reader, "SET LOCK_TIMEOUT 0; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRAN");
        let sql = format!("SELECT id FROM t WITH ({dica},READPAST) WHERE id=1");
        assert!(b.run(&mut reader, &sql).is_empty(), "{dica} esperou a chave presa");
        assert!(b.run(&mut reader, &format!("SELECT id FROM t WITH ({dica},READPAST) WHERE id=4")).is_empty());
        b.run(&mut inserter, "SET LOCK_TIMEOUT 0; INSERT t VALUES (4,0)");
        b.run(&mut reader, "COMMIT");
        b.run(&mut writer, "ROLLBACK");
    }
}

#[test]
fn r2_readpast_permitido_em_repeatable_read() {
    let b = Banco::novo();
    let mut writer = b.engine.new_session();
    let mut reader = b.engine.new_session();
    b.run(&mut writer, "BEGIN TRAN; UPDATE t SET saldo=10 WHERE id=1");
    b.run(&mut reader, "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; BEGIN TRAN");
    assert_eq!(b.run(&mut reader, "SELECT id FROM t WITH (READPAST) ORDER BY id"), [["2"], ["3"]]);
    b.run(&mut reader, "COMMIT");
    b.run(&mut writer, "ROLLBACK");
}

#[test]
fn fila_com_updlock_readpast_entrega_linhas_diferentes() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    let sql = "SELECT TOP (1) id FROM t WITH (UPDLOCK,READPAST) ORDER BY id DESC";
    b.run(&mut a, "BEGIN TRAN");
    b.run(&mut c, "BEGIN TRAN");
    assert_eq!(b.run(&mut a, sql), [["3"]]);
    assert_eq!(b.run(&mut c, sql), [["2"]]);
    b.run(&mut a, "COMMIT");
    b.run(&mut c, "COMMIT");
}

#[test]
fn leitura_comum_continua_sem_esperar() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut a, "BEGIN TRAN; UPDATE t SET saldo=10 WHERE id=1");
    assert_eq!(b.run(&mut c, "SET LOCK_TIMEOUT 0; BEGIN TRAN; SELECT saldo FROM t WHERE id=1"), [["1600"]]);
    b.run(&mut c, "COMMIT");
    b.run(&mut a, "ROLLBACK");
}

#[test]
fn xlock_e_tablockx_reservam_o_escopo_pedido() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut c, "SET LOCK_TIMEOUT 0");
    b.run(&mut a, "BEGIN TRAN; SELECT id FROM t WITH (XLOCK) WHERE id=1");
    assert_eq!(b.erro(&mut c, "UPDATE t SET saldo=0 WHERE id=1"), 1222);
    b.run(&mut c, "UPDATE t SET saldo=1 WHERE id=2");
    b.run(&mut a, "COMMIT; BEGIN TRAN; SELECT id FROM t WITH (TABLOCKX) WHERE id=1");
    assert_eq!(b.erro(&mut c, "UPDATE t SET saldo=0 WHERE id=2"), 1222);
    b.run(&mut a, "COMMIT");
}

#[test]
fn reserva_na_juncao_preserva_o_filtro_da_tabela() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut a, "CREATE TABLE auxiliar(id int PRIMARY KEY); INSERT auxiliar VALUES (1), (2)");
    let rows = b.run(&mut a, "BEGIN TRAN; SELECT x.id FROM t x WITH (UPDLOCK) INNER JOIN auxiliar a ON x.id=a.id WHERE x.id=1");
    assert_eq!(rows, [["1"]]);
    b.run(&mut c, "SET LOCK_TIMEOUT 0; UPDATE t SET saldo=1 WHERE id=2");
    assert_eq!(b.erro(&mut c, "UPDATE t SET saldo=0 WHERE id=1"), 1222);
    b.run(&mut a, "COMMIT");
}

#[test]
fn reserva_e_insercao_usam_a_mesma_chave() {
    let b = Banco::novo();
    let mut a = b.engine.new_session();
    let mut c = b.engine.new_session();
    b.run(&mut a, "CREATE TABLE nomes(id int PRIMARY KEY, nome nvarchar(20) COLLATE Latin1_General_CI_AI); \
        CREATE UNIQUE INDEX ux ON nomes(nome); BEGIN TRAN; SELECT id FROM nomes WITH (UPDLOCK,HOLDLOCK) WHERE nome=N'JOSE'");
    b.run(&mut c, "SET LOCK_TIMEOUT 0");
    assert_eq!(b.erro(&mut c, "INSERT nomes VALUES (1,N'josé')"), 1222);
    b.run(&mut c, "INSERT nomes VALUES (2,N'Maria')");
    b.run(&mut a, "COMMIT");
    b.run(&mut c, "INSERT nomes VALUES (1,N'josé')");
}
