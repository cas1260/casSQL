use cassql_exec::{Engine, SessionState};
use std::path::{Path, PathBuf};

const INICIO: &str = "CREATE SCHEMA outro; CREATE USER cas_u WITHOUT LOGIN; CREATE USER cas_v WITHOUT LOGIN; \
    CREATE ROLE cas_r; CREATE ROLE cas_v2; ALTER ROLE cas_r ADD MEMBER cas_v; GRANT CREATE TABLE TO cas_v; GRANT SELECT TO cas_u";
const DENTRO: &str = "CREATE USER cas_w WITHOUT LOGIN; CREATE ROLE cas_n; ALTER ROLE cas_r ADD MEMBER cas_u; \
    ALTER ROLE cas_r DROP MEMBER cas_v; GRANT CREATE VIEW TO cas_u; DENY INSERT TO cas_u; REVOKE SELECT FROM cas_u; \
    ALTER USER cas_u WITH DEFAULT_SCHEMA = outro; ALTER USER cas_v WITH NAME = cas_vv; DROP ROLE cas_v2";
const PRINCIPAIS: &str = "SELECT name, principal_id, default_schema_name, sid FROM sys.database_principals WHERE name LIKE 'cas%' ORDER BY name";
const MEMBROS: &str = "SELECT role_principal_id, member_principal_id FROM sys.database_role_members ORDER BY 1, 2";
const PERMISSOES: &str = "SELECT class, major_id, minor_id, grantee_principal_id, grantor_principal_id, permission_name, state \
    FROM sys.database_permissions ORDER BY 1, 2, 3, 4, 5, 6, 7";

struct Pasta(PathBuf);

impl Pasta {
    fn nova() -> Self {
        Self(std::env::temp_dir().join(format!("cassql_rollback_principais_{}", uuid::Uuid::new_v4())))
    }
}

impl Drop for Pasta {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn copiar(origem: &Path, destino: &Path) {
    std::fs::create_dir_all(destino).unwrap();
    for item in std::fs::read_dir(origem).unwrap().map(Result::unwrap) {
        let alvo = destino.join(item.file_name());
        if item.file_type().unwrap().is_dir() {
            copiar(&item.path(), &alvo);
        } else {
            std::fs::copy(item.path(), alvo).unwrap();
        }
    }
}

#[track_caller]
fn rodar(e: &Engine, s: &mut SessionState, sql: &str) -> Vec<Vec<String>> {
    e.execute_in_session_strict(s, sql).unwrap_or_else(|erro| panic!("{sql}: {erro}")).rows
}

fn estado(e: &Engine, s: &mut SessionState) -> [Vec<Vec<String>>; 3] {
    [PRINCIPAIS, MEMBROS, PERMISSOES].map(|sql| rodar(e, s, sql))
}

#[track_caller]
fn conferir_queda(pasta: &Pasta, esperado: &[Vec<Vec<String>>; 3]) {
    let copia = Pasta::nova();
    copiar(&pasta.0, &copia.0);
    let wal = copia.0.join("caswal.log");
    let original = std::fs::read(&wal).unwrap();
    for repeticao in 0..2 {
        let reaberto = Engine::open(copia.0.clone()).unwrap();
        assert_eq!(&estado(&reaberto, &mut reaberto.new_session()), esperado);
        // Na segunda abertura, simula queda depois de gravar o desfazer, antes do corte do WAL.
        drop(reaberto);
        if repeticao == 0 { std::fs::write(&wal, &original).unwrap(); }
    }
}

#[test]
fn fases_medidas_com_savepoint_xact_abort_e_queda() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, INICIO);
    let inicio = estado(&e, &mut s);

    rodar(&e, &mut s, "BEGIN TRAN");
    rodar(&e, &mut s, DENTRO);
    let dentro = estado(&e, &mut s);
    assert_ne!(dentro, inicio);
    assert_eq!(dentro, estado(&e, &mut e.new_session()));
    conferir_queda(&pasta, &inicio);
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(estado(&e, &mut s), inicio);

    rodar(&e, &mut s, "BEGIN TRAN; ALTER ROLE cas_r ADD MEMBER cas_u; SAVE TRAN s");
    let salvo = estado(&e, &mut s);
    assert_eq!(salvo[1].len(), inicio[1].len() + 1);
    rodar(&e, &mut s, "GRANT CREATE VIEW TO cas_u; CREATE USER cas_w WITHOUT LOGIN; ROLLBACK TRAN s");
    assert_eq!(estado(&e, &mut s), salvo);
    conferir_queda(&pasta, &inicio);
    rodar(&e, &mut s, "COMMIT");
    conferir_queda(&pasta, &salvo);

    rodar(&e, &mut s, "SET XACT_ABORT ON; BEGIN TRAN; GRANT DELETE TO cas_u; DROP USER cas_v");
    let erro = e.execute_in_session_strict(&mut s, "SELECT 1/0").unwrap_err();
    assert_eq!(cassql_exec::classify_error(&erro).0, 8134);
    assert_eq!(s.trancount, 0);
    assert_eq!(estado(&e, &mut s), salvo);

    rodar(&e, &mut s, "BEGIN TRAN; DROP USER cas_v; CREATE USER cas_v WITHOUT LOGIN");
    assert_ne!(estado(&e, &mut s), salvo);
    conferir_queda(&pasta, &salvo);
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(estado(&e, &mut s), salvo);
}

#[test]
fn permissoes_por_classe_remapeamento_e_procedures_antigas() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, INICIO);
    rodar(&e, &mut s, "CREATE LOGIN cas_l WITH PASSWORD='Abc12345!x'; CREATE LOGIN cas_l2 WITH PASSWORD='Abc12345!x'; \
        CREATE USER cas_m FOR LOGIN cas_l; GRANT SELECT ON SCHEMA::outro TO cas_m; DENY ALTER ON USER::cas_m TO cas_u; \
        GRANT ALTER ON ROLE::cas_v2 TO cas_u");
    let inicio = estado(&e, &mut s);
    rodar(&e, &mut s, "BEGIN TRAN; EXEC sp_change_users_login 'Update_One', 'cas_m', 'cas_l2'; EXEC sp_addrole 'cas_n'; \
        EXEC sp_addrolemember 'cas_n', 'cas_u'; EXEC sp_droprolemember 'cas_r', 'cas_v'; \
        REVOKE SELECT ON SCHEMA::outro FROM cas_m; GRANT IMPERSONATE ON USER::cas_m TO cas_u; \
        REVOKE ALTER ON ROLE::cas_v2 FROM cas_u; ALTER ROLE cas_v2 WITH NAME = cas_v3; EXEC sp_droprole 'cas_v3'");
    assert_ne!(estado(&e, &mut s), inicio);
    conferir_queda(&pasta, &inicio);
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(estado(&e, &mut s), inicio);
    assert_eq!(rodar(&e, &mut s, "EXECUTE AS LOGIN = 'cas_l'; SELECT USER_NAME(); REVERT"), [["cas_m"]]);
}

#[test]
fn outra_sessao_preserva_concessoes_em_objeto_e_confirma_depois_da_espera() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut a = e.new_session();
    let mut b = e.new_session();
    rodar(&e, &mut a, INICIO);
    rodar(&e, &mut a, "CREATE TABLE t(id int); CREATE TABLE outro.t(id int); GRANT SELECT ON t TO cas_v");
    let inicio = estado(&e, &mut a);
    rodar(&e, &mut b, "SET LOCK_TIMEOUT 0");
    rodar(&e, &mut a, "BEGIN TRAN; REVOKE SELECT ON t FROM cas_v");
    rodar(&e, &mut b, "BEGIN TRAN");
    let erro = e.execute_in_session_strict(&mut b, "DROP USER cas_v").unwrap_err();
    assert_eq!(cassql_exec::classify_error(&erro).0, 1222);
    rodar(&e, &mut b, "ROLLBACK");
    rodar(&e, &mut a, "ROLLBACK");
    rodar(&e, &mut a, "BEGIN TRAN; DROP USER cas_v; CREATE USER cas_v WITHOUT LOGIN");
    for sql in ["ALTER ROLE cas_r ADD MEMBER cas_u", "GRANT CREATE VIEW TO cas_u", "GRANT SELECT ON t TO cas_u"] {
        let erro = e.execute_in_session_strict(&mut b, sql).unwrap_err();
        assert_eq!(cassql_exec::classify_error(&erro).0, 1222, "{sql}");
    }
    rodar(&e, &mut b, "BEGIN TRAN; GRANT SELECT ON outro.t TO cas_u; COMMIT");
    let durante = estado(&e, &mut a);
    let concessao = durante[2].iter().find(|p| p[0] == "1" && p[5] == "SELECT").unwrap();
    rodar(&e, &mut a, "ROLLBACK");
    let depois = estado(&e, &mut a);
    assert_eq!(depois[0], inicio[0]);
    assert_eq!(depois[1], inicio[1]);
    assert_eq!(depois[2].len(), inicio[2].len() + 1);
    assert!(depois[2].contains(concessao));
    for p in &inicio[2] {
        assert!(depois[2].contains(p), "{p:?}");
    }
    rodar(&e, &mut b, "BEGIN TRAN; ALTER ROLE cas_r ADD MEMBER cas_u; GRANT CREATE VIEW TO cas_u; COMMIT");
    conferir_queda(&pasta, &estado(&e, &mut b));
}

#[test]
fn login_recriado_por_outra_sessao_nao_herda_o_usuario_desfeito() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut a = e.new_session();
    let mut b = e.new_session();
    rodar(&e, &mut a, "CREATE SCHEMA outro; CREATE LOGIN cas_l WITH PASSWORD='Abc12345!x'; CREATE USER cas_u FOR LOGIN cas_l");
    rodar(&e, &mut a, "BEGIN TRAN; ALTER USER cas_u WITH DEFAULT_SCHEMA = outro");
    rodar(&e, &mut b, "DROP LOGIN cas_l; CREATE LOGIN cas_l WITH PASSWORD='Abc12345!x'");
    let alterado = estado(&e, &mut a);
    rodar(&e, &mut a, "ROLLBACK");
    let c = cassql_auth::Caller::login("cas_l");
    assert_ne!(e.auth.current_db_user(&c, "master").as_deref(), Some("cas_u"));
    let desfeito = estado(&e, &mut a);
    assert_ne!(desfeito, alterado);
    conferir_queda(&pasta, &desfeito);
}

#[test]
fn falha_ao_gravar_o_desfazer_bloqueia_leitura_e_preserva_o_wal() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    rodar(&e, &mut s, INICIO);
    let inicio = estado(&e, &mut s);
    rodar(&e, &mut s, "BEGIN TRAN; GRANT CREATE VIEW TO cas_u; CREATE USER cas_w WITHOUT LOGIN");
    let seguranca = e.auth.security_file_path();
    let salvo = seguranca.with_extension("salvo");
    std::fs::rename(seguranca, &salvo).unwrap();
    std::fs::create_dir(seguranca).unwrap();
    assert!(e.execute_in_session_strict(&mut s, "ROLLBACK").is_err());
    assert!(e.execute_in_session_strict(&mut e.new_session(), PRINCIPAIS).is_err());
    std::fs::remove_dir(seguranca).unwrap();
    std::fs::rename(salvo, seguranca).unwrap();
    conferir_queda(&pasta, &inicio);
}

const SERVIDOR: [&str; 4] = [
    "SELECT name, principal_id, is_disabled, default_database_name, sid FROM sys.server_principals WHERE name LIKE 'cas%' ORDER BY name",
    "SELECT role_principal_id, member_principal_id FROM sys.server_role_members ORDER BY 1, 2",
    "SELECT grantee_principal_id, grantor_principal_id, permission_name, state FROM sys.server_permissions ORDER BY 1, 2, 3, 4",
    "SELECT name, owner_sid FROM sys.databases WHERE name = 'cas_dono'",
];

fn servidor(e: &Engine, s: &mut SessionState) -> [Vec<Vec<String>>; 4] {
    SERVIDOR.map(|sql| rodar(e, s, sql))
}

#[track_caller]
fn conferir_queda_servidor(pasta: &Pasta, esperado: &[Vec<Vec<String>>; 4]) {
    let copia = Pasta::nova();
    copiar(&pasta.0, &copia.0);
    let wal = copia.0.join("caswal.log");
    let original = std::fs::read(&wal).unwrap();
    for repeticao in 0..2 {
        let reaberto = Engine::open(copia.0.clone()).unwrap();
        assert_eq!(&servidor(&reaberto, &mut reaberto.new_session()), esperado);
        reaberto.auth.authenticate("cas_a", "Abc12345!x").unwrap();
        reaberto.auth.authenticate("cas_b", "Abc12345!x").unwrap();
        drop(reaberto);
        if repeticao == 0 { std::fs::write(&wal, &original).unwrap(); }
    }
}

#[test]
fn servidor_fases_medidas() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut s = e.new_session();
    for sql in [
        "CREATE LOGIN cas_a WITH PASSWORD='Abc12345!x'", "CREATE LOGIN cas_b WITH PASSWORD='Abc12345!x'",
        "CREATE SERVER ROLE cas_sr", "CREATE SERVER ROLE cas_sr2", "ALTER SERVER ROLE cas_sr ADD MEMBER cas_a",
        "GRANT VIEW SERVER STATE TO cas_a", "CREATE DATABASE cas_dono",
        "USE cas_dono", "CREATE USER cas_ub FOR LOGIN cas_b", "USE master",
    ] {
        rodar(&e, &mut s, sql);
    }
    const USUARIO: &str = "SELECT name, sid FROM cas_dono.sys.database_principals WHERE name = 'cas_ub'";
    let usuario = rodar(&e, &mut s, USUARIO);
    let inicio = servidor(&e, &mut s);

    rodar(&e, &mut s, "BEGIN TRAN; CREATE LOGIN cas_c WITH PASSWORD='Abc12345!x'; ALTER LOGIN cas_a DISABLE; \
        ALTER LOGIN cas_a WITH DEFAULT_DATABASE=tempdb; ALTER LOGIN cas_b WITH NAME=cas_bb; CREATE SERVER ROLE cas_n; \
        ALTER SERVER ROLE cas_sr ADD MEMBER cas_bb; ALTER SERVER ROLE cas_sr DROP MEMBER cas_a; DROP SERVER ROLE cas_sr2; \
        GRANT ALTER TRACE TO cas_a; DENY VIEW ANY DATABASE TO cas_a; REVOKE VIEW SERVER STATE FROM cas_a");
    assert_ne!(servidor(&e, &mut s), inicio);
    // o logon não espera a trava
    e.auth.authenticate("cas_bb", "Abc12345!x").unwrap();
    let mut outra = e.new_session();
    rodar(&e, &mut outra, "SET LOCK_TIMEOUT 0");
    let erro = e.execute_in_session_strict(&mut outra, "CREATE SERVER ROLE cas_x").unwrap_err();
    assert_eq!(cassql_exec::classify_error(&erro).0, 1222);
    conferir_queda_servidor(&pasta, &inicio);
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(servidor(&e, &mut s), inicio);
    assert_eq!(rodar(&e, &mut s, USUARIO), usuario);

    for comandos in [
        "DROP LOGIN cas_b", "ALTER AUTHORIZATION ON DATABASE::cas_dono TO cas_a", "ALTER LOGIN cas_a WITH PASSWORD='Outra12345!x'",
        "EXEC sp_addsrvrolemember 'cas_b', 'cas_sr'", "EXEC sp_password NULL, 'Outra12345!x', 'cas_a'; EXEC sp_droplogin 'cas_b'",
        "DROP LOGIN cas_b; CREATE SERVER ROLE cas_n",
    ] {
        rodar(&e, &mut s, &format!("BEGIN TRAN; {comandos}"));
        conferir_queda_servidor(&pasta, &inicio);
        rodar(&e, &mut s, "ROLLBACK");
        assert_eq!(servidor(&e, &mut s), inicio, "{comandos}");
        assert_eq!(rodar(&e, &mut s, USUARIO), usuario, "{comandos}");
        e.auth.authenticate("cas_a", "Abc12345!x").unwrap();
    }

    rodar(&e, &mut s, "BEGIN TRAN; SAVE TRAN s; GRANT ALTER TRACE TO cas_a; CREATE LOGIN cas_c WITH PASSWORD='Abc12345!x'; \
        ROLLBACK TRAN s; COMMIT");
    assert_eq!(servidor(&e, &mut s), inicio);
    rodar(&e, &mut s, "SET XACT_ABORT ON; BEGIN TRAN; GRANT ALTER TRACE TO cas_a");
    e.execute_in_session_strict(&mut s, "SELECT 1/0").unwrap_err();
    assert_eq!(servidor(&e, &mut s), inicio);

    // a tentativa errada feita com a transação aberta não volta
    rodar(&e, &mut s, "ALTER LOGIN cas_a WITH CHECK_POLICY=ON");
    rodar(&e, &mut s, "BEGIN TRAN; ALTER LOGIN cas_a WITH DEFAULT_DATABASE=tempdb");
    e.auth.authenticate("cas_a", "errada").unwrap_err();
    rodar(&e, &mut s, "ROLLBACK");
    assert_eq!(e.auth.get_login("cas_a").unwrap().failed_attempts, 1);

    // só o hash do login mudado vai para o WAL, nunca a senha
    let imagem = e.auth.server_image(Some("cas_a"), None).unwrap();
    assert_eq!(imagem.matches("password_hash").count(), 1);
    assert!(!imagem.contains("Abc12345"));
}


#[test]
fn permissao_retirada_durante_a_espera_vale() {
    let pasta = Pasta::nova();
    let e = Engine::open(pasta.0.clone()).unwrap();
    let mut a = e.new_session();
    let mut b = e.new_session();
    rodar(&e, &mut a, "CREATE LOGIN cas_adm WITH PASSWORD='Abc12345!x'");
    rodar(&e, &mut a, "GRANT ALTER ANY LOGIN TO cas_adm");
    rodar(&e, &mut b, "EXECUTE AS LOGIN = 'cas_adm'");
    // o REVOKE é visível antes do COMMIT: A segura a trava com outro comando até B passar da primeira conferência
    rodar(&e, &mut a, "BEGIN TRAN; CREATE SERVER ROLE cas_trava");
    std::thread::scope(|escopo| {
        let espera = escopo.spawn(|| e.execute_in_session_strict(&mut b, "CREATE LOGIN cas_novo WITH PASSWORD='Abc12345!x'"));
        let prazo = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while rodar(&e, &mut e.new_session(), "SELECT COUNT(*) FROM sys.dm_tran_locks WHERE request_status = 'WAIT'") == [["0"]] {
            assert!(std::time::Instant::now() < prazo && !espera.is_finished(), "B não esperou a trava");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        rodar(&e, &mut a, "REVOKE ALTER ANY LOGIN FROM cas_adm; COMMIT");
        let erro = espera.join().unwrap().unwrap_err();
        assert_eq!(cassql_exec::classify_error(&erro).0, 15247);
    });
    assert!(e.auth.get_login("cas_novo").is_none());
}
