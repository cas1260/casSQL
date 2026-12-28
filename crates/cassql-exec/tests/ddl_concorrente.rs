//! DDL, BACKUP e RESTORE com transação aberta em outra sessão, e o que um banco herda pelo nome.

use cassql_core::CasError;
use cassql_exec::{Engine, SessionState};
use std::path::PathBuf;

struct Base {
    e: Engine,
    dir: PathBuf,
}

impl Drop for Base {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn base() -> Base {
    let dir = std::env::temp_dir().join(format!("cassql_ddl_concorrente_{}", uuid::Uuid::new_v4()));
    let b = Base { e: Engine::open(dir.clone()).unwrap(), dir };
    ok(&b, &mut b.e.new_session(), "CREATE TABLE t(id int); INSERT t VALUES (1), (2)");
    b
}

fn ok(b: &Base, s: &mut SessionState, sql: &str) -> Vec<Vec<String>> {
    b.e.execute_in_session_strict(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows
}

fn erro(b: &Base, s: &mut SessionState, sql: &str) -> i32 {
    match b.e.execute_in_session_strict(s, sql) {
        Err(CasError::Sql { number, .. }) => number,
        outro => panic!("{sql}: {:?}", outro.map(|r| r.rows)),
    }
}

fn sem_espera(b: &Base) -> SessionState {
    let mut sessao = b.e.new_session();
    ok(b, &mut sessao, "SET LOCK_TIMEOUT 0");
    sessao
}

fn ids(b: &Base) -> String {
    let rows = ok(b, &mut b.e.new_session(), "SELECT id FROM master.dbo.t ORDER BY id");
    rows.iter().map(|r| r[0].as_str()).collect::<Vec<_>>().join(";")
}

#[test]
fn nome_de_tabela_apagada_fica_reservado_ate_o_fim_da_transacao() {
    let b = base();
    let mut a = b.e.new_session();
    ok(&b, &mut a, "CREATE TABLE outra(id int)");
    ok(&b, &mut a, "BEGIN TRAN; DROP TABLE t");
    std::thread::scope(|scope| {
        for sql in ["CREATE TABLE t(id int)", "SELECT 100 AS id INTO t", "CREATE VIEW t AS SELECT 1 AS id", "EXEC sp_rename 'outra', 't'"] {
            let b = &b;
            scope.spawn(move || assert_eq!(erro(b, &mut sem_espera(b), sql), 1222, "{sql}"));
        }
    });
    // A própria transação pode reaproveitar o nome.
    ok(&b, &mut a, "CREATE TABLE t(id int); INSERT t VALUES (9)");
    ok(&b, &mut a, "ROLLBACK");
    assert_eq!(ids(&b), "1;2");
    ok(&b, &mut a, "EXEC sp_rename 'outra', 'livre'; DROP TABLE t; CREATE TABLE t(id int)");
}

#[test]
fn drop_table_espera_a_transacao_que_mexeu_nas_linhas() {
    let b = base();
    let (mut a, mut c) = (b.e.new_session(), sem_espera(&b));
    ok(&b, &mut a, "BEGIN TRAN; DELETE t WHERE id = 1; INSERT t VALUES (3)");
    ok(&b, &mut c, "BEGIN TRAN");
    std::thread::scope(|scope| {
        scope.spawn(|| assert_eq!(erro(&b, &mut c, "DROP TABLE t"), 1222));
        scope.spawn(|| assert_eq!(erro(&b, &mut sem_espera(&b), "DROP TABLE t"), 1222));
    });
    ok(&b, &mut a, "ROLLBACK");
    ok(&b, &mut c, "IF @@TRANCOUNT > 0 ROLLBACK");
    assert_eq!(ids(&b), "1;2");
}

#[test]
fn tabela_e_indice_nao_somem_com_o_rollback_de_outra_sessao() {
    let b = base();
    let mut a = b.e.new_session();
    ok(&b, &mut a, "BEGIN TRAN; CREATE TABLE n(id int)");
    assert_eq!(erro(&b, &mut sem_espera(&b), "INSERT n VALUES (1)"), 1222);
    ok(&b, &mut a, "ROLLBACK; BEGIN TRAN; ALTER TABLE t ADD x int NOT NULL DEFAULT 1");
    let mut c = sem_espera(&b);
    assert_eq!(erro(&b, &mut c, "CREATE UNIQUE INDEX ix ON t(id)"), 1222);
    ok(&b, &mut a, "ROLLBACK");
    ok(&b, &mut c, "CREATE UNIQUE INDEX ix ON t(id)");
    assert_eq!(erro(&b, &mut c, "INSERT t VALUES (1)"), 2601);
}

#[test]
fn backup_leva_so_o_confirmado() {
    let b = base();
    let (mut a, mut c) = (b.e.new_session(), b.e.new_session());
    let bak = b.dir.join("d.bak").display().to_string();
    ok(&b, &mut a, "CREATE DATABASE d");
    ok(&b, &mut a, "USE d; CREATE TABLE t(id int); INSERT t VALUES (1), (2), (5)");
    ok(&b, &mut a, "BEGIN TRAN; DELETE t WHERE id = 1; INSERT t VALUES (3); UPDATE t SET id = 6 WHERE id = 5");
    ok(&b, &mut c, &format!("BACKUP DATABASE d TO DISK = '{bak}' WITH INIT"));
    ok(&b, &mut a, "ROLLBACK; BEGIN TRAN; DROP TABLE t");
    assert_eq!(erro(&b, &mut c, &format!("BACKUP DATABASE d TO DISK = '{bak}.2'")), 3023);
    ok(&b, &mut a, "ROLLBACK; USE master");
    ok(&b, &mut c, &format!("RESTORE DATABASE copia FROM DISK = '{bak}'"));
    let rows = ok(&b, &mut c, "SELECT id FROM copia.dbo.t ORDER BY id");
    assert_eq!(rows, [["1"], ["2"], ["5"]]);
}

/// Versões anteriores deixavam os usuários no nome antigo ao renomear um banco.
#[test]
fn restore_em_nome_novo_nao_herda_usuarios() {
    let b = base();
    let mut a = b.e.new_session();
    let bak = b.dir.join("o.bak").display().to_string();
    for sql in ["CREATE LOGIN lg WITH PASSWORD='Abc12345!x'", "CREATE DATABASE origem", "USE origem", "CREATE TABLE s(id int)", "USE master",
        &format!("BACKUP DATABASE origem TO DISK = '{bak}'"), "CREATE DATABASE antigo", "USE antigo", "CREATE USER us FOR LOGIN lg", "USE master"] {
        ok(&b, &mut a, sql);
    }
    b.e.catalog.lock().unwrap().rename_database("antigo", "novo").unwrap();
    ok(&b, &mut a, &format!("RESTORE DATABASE antigo FROM DISK = '{bak}'"));
    let mut lg = b.e.new_session();
    lg.login_name = "lg".into();
    assert!(b.e.execute_in_session_strict(&mut lg, "USE antigo").is_err());
}

#[test]
fn voltar_o_nome_recupera_usuarios_e_chaves_de_banco_renomeado_na_versao_anterior() {
    let b = base();
    let mut a = b.e.new_session();
    for sql in ["CREATE LOGIN lg WITH PASSWORD='Abc12345!x'", "CREATE DATABASE k1", "USE k1", "CREATE USER us FOR LOGIN lg",
        "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "CREATE CERTIFICATE ce WITH SUBJECT='x'", "USE master"] {
        ok(&b, &mut a, sql);
    }
    b.e.catalog.lock().unwrap().rename_database("k1", "k2").unwrap();
    ok(&b, &mut a, "ALTER DATABASE k2 MODIFY NAME = k1");
    ok(&b, &mut a, "USE k1");
    assert_eq!(ok(&b, &mut a, "SELECT name FROM sys.certificates"), [["ce"]]);
    assert_eq!(ok(&b, &mut a, "SELECT name FROM sys.database_principals WHERE name = 'us'"), [["us"]]);
}

/// Só o banco renomeado pela versão anterior adota o que ficou no nome: outro banco sem chaves não herda as dele.
#[test]
fn banco_sem_chaves_nao_herda_as_que_sobraram_no_nome_novo() {
    let b = base();
    let mut a = b.e.new_session();
    for sql in ["CREATE DATABASE k1", "USE k1", "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "CREATE CERTIFICATE ce WITH SUBJECT='x'", "USE master"] {
        ok(&b, &mut a, sql);
    }
    b.e.catalog.lock().unwrap().rename_database("k1", "k2").unwrap();
    ok(&b, &mut a, "CREATE DATABASE limpo; ALTER DATABASE limpo MODIFY NAME = k1");
    ok(&b, &mut a, "USE k1");
    assert!(ok(&b, &mut a, "SELECT name FROM sys.certificates").is_empty());
}

/// A 0.2.0 não conhece o campo que o rename grava em `keystore.json` e o descarta: para voltar a ela, vale a cópia de antes.
#[test]
fn renomear_banco_com_chaves_guarda_o_arquivo_anterior() {
    let b = base();
    let mut a = b.e.new_session();
    for sql in ["CREATE DATABASE k1", "USE k1", "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "USE master"] {
        ok(&b, &mut a, sql);
    }
    let antes = std::fs::read_to_string(b.dir.join("keystore.json")).unwrap();
    let copia = || std::fs::read_to_string(b.dir.join("keystore.antes-de-renomear.json"));
    assert!(copia().is_err());
    ok(&b, &mut a, "ALTER DATABASE k1 MODIFY NAME = k2");
    assert_eq!(copia().unwrap(), antes);
    ok(&b, &mut a, "ALTER DATABASE k2 MODIFY NAME = k3");
    assert_eq!(copia().unwrap(), antes, "o segundo rename não troca a cópia");
}

#[test]
fn drop_table_que_falha_no_meio_volta_no_rollback() {
    for sql in ["DROP TABLE t, naoexiste", "DROP TABLE naoexiste, t"] {
        let b = base();
        let mut a = b.e.new_session();
        ok(&b, &mut a, "BEGIN TRAN");
        assert_eq!(erro(&b, &mut a, sql), 3701);
        ok(&b, &mut a, "IF @@TRANCOUNT > 0 ROLLBACK");
        assert_eq!(ids(&b), "1;2", "{sql}");
    }
}

#[test]
fn banco_com_ddl_aberto_nao_e_renomeado_nem_apagado() {
    let b = base();
    let (mut a, mut c) = (b.e.new_session(), b.e.new_session());
    ok(&b, &mut c, "CREATE DATABASE d");
    ok(&b, &mut c, "CREATE TABLE d.dbo.t(id int); INSERT d.dbo.t VALUES (1), (2)");
    for ddl in ["CREATE INDEX i ON d.dbo.t(id)", "DROP TABLE d.dbo.t", "ALTER TABLE d.dbo.t ADD x int NOT NULL DEFAULT 1"] {
        ok(&b, &mut a, &format!("BEGIN TRAN; {ddl}"));
        assert_eq!(erro(&b, &mut c, "ALTER DATABASE d MODIFY NAME = e"), 5030, "{ddl}");
        assert_eq!(erro(&b, &mut c, "DROP DATABASE d"), 3702, "{ddl}");
        ok(&b, &mut a, "ROLLBACK");
        assert_eq!(ok(&b, &mut c, "SELECT id FROM d.dbo.t ORDER BY id"), [["1"], ["2"]], "{ddl}");
    }
    ok(&b, &mut c, "ALTER DATABASE d MODIFY NAME = e");
    ok(&b, &mut c, "DROP DATABASE e");
}

#[test]
fn gatilho_e_schema_nao_mudam_com_o_rollback_de_outra_sessao() {
    let b = base();
    let mut a = b.e.new_session();
    ok(&b, &mut a, "CREATE TRIGGER tg ON t AFTER INSERT AS SELECT 1");
    ok(&b, &mut a, "BEGIN TRAN; CREATE INDEX i ON t(id); CREATE SCHEMA sa");
    let comandos = ["CREATE TRIGGER novo ON t AFTER INSERT AS SELECT 1", "DISABLE TRIGGER tg ON t", "DROP TRIGGER tg", "CREATE SCHEMA sb"];
    std::thread::scope(|scope| {
        for sql in comandos {
            let b = &b;
            scope.spawn(move || assert_eq!(erro(b, &mut sem_espera(b), sql), 1222, "{sql}"));
        }
    });
    ok(&b, &mut a, "ROLLBACK");
    // O próprio DISABLE também é desfeito.
    ok(&b, &mut a, "BEGIN TRAN; DISABLE TRIGGER tg ON t; ROLLBACK");
    assert_eq!(ok(&b, &mut a, "SELECT is_disabled FROM sys.triggers WHERE name = 'tg'"), [["0"]]);
    for sql in comandos {
        ok(&b, &mut b.e.new_session(), sql);
    }
}

/// A cópia tem as chaves do banco que vai ser renomeado, e com o nome de volta a 0.2.0 abre o próprio `keystore.json`.
#[test]
fn copia_das_chaves_e_do_banco_renomeado() {
    let b = base();
    let mut a = b.e.new_session();
    let copia = b.dir.join("keystore.antes-de-renomear.json");
    let chave = "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'";
    for sql in ["CREATE DATABASE velho", "USE velho", chave, "USE master", "DROP DATABASE velho"] {
        ok(&b, &mut a, sql);
    }
    assert!(!copia.exists(), "apagar um banco não é renomear");
    for sql in ["CREATE DATABASE b1", "USE b1", chave, "USE master", "CREATE DATABASE c1", "USE c1", chave, "USE master",
        "ALTER DATABASE b1 MODIFY NAME = b2", "ALTER DATABASE c1 MODIFY NAME = c2"] {
        ok(&b, &mut a, sql);
    }
    let ler = |path: &std::path::Path| serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap()["databases"].clone();
    let guardadas = ler(&copia);
    assert!(guardadas["b1"]["dmk"].is_object() && guardadas["c1"]["dmk"].is_object());
    ok(&b, &mut a, "ALTER DATABASE b2 MODIFY NAME = b1");
    let atual = ler(&b.dir.join("keystore.json"));
    assert!(atual["b1"].get("created_as").is_none(), "{}", atual["b1"]);
    assert_eq!(atual["b1"]["dmk"], guardadas["b1"]["dmk"]);
}

/// Outra pasta com os mesmos arquivos, menos `smk.json`. As chaves ficam em memória por pasta: é como o servidor reiniciado.
fn reaberta_sem_smk(antes: &Base) -> Base {
    let dir = std::env::temp_dir().join(format!("cassql_ddl_concorrente_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for nome in std::fs::read_dir(&antes.dir).unwrap().map(|e| e.unwrap()).filter(|e| e.path().is_file()).map(|e| e.file_name()) {
        if nome != "smk.json" { std::fs::copy(antes.dir.join(&nome), dir.join(&nome)).unwrap(); }
    }
    Base { e: Engine::open(dir.clone()).unwrap(), dir }
}

fn chaves(b: &Base) -> [Option<Vec<u8>>; 3] {
    ["smk.kek", "smk.json", "keystore.json"].map(|nome| std::fs::read(b.dir.join(nome)).ok())
}

/// Sem `smk.json`, só falha o que usa chaves. O servidor abre, e criar, renomear, apagar, copiar e restaurar bancos sem chaves continua
/// funcionando. Nenhum arquivo de chave muda.
#[test]
fn chave_do_servico_perdida_nao_para_banco_sem_criptografia() {
    let antes = base();
    for sql in ["CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "CREATE CERTIFICATE ce WITH SUBJECT='x'"] {
        ok(&antes, &mut antes.e.new_session(), sql);
    }
    let b = reaberta_sem_smk(&antes);
    let guardadas = chaves(&b);
    let mut a = b.e.new_session();
    let bak = b.dir.join("o.bak").display().to_string();
    for sql in ["CREATE DATABASE livre", "CREATE TABLE livre.dbo.t(id int); INSERT livre.dbo.t VALUES (7)", "ALTER DATABASE livre MODIFY NAME = solto",
        &format!("BACKUP DATABASE solto TO DISK = '{bak}'"), &format!("RESTORE DATABASE volta FROM DISK = '{bak}'"), "DROP DATABASE solto", "SELECT name FROM sys.certificates"] {
        ok(&b, &mut a, sql);
    }
    assert_eq!(ok(&b, &mut a, "SELECT id FROM volta.dbo.t"), [["7"]]);
    assert_eq!(ids(&b), "1;2");
    for sql in ["CREATE CERTIFICATE novo WITH SUBJECT='y'", "OPEN MASTER KEY DECRYPTION BY PASSWORD='Chave!Forte2026x'",
        &format!("BACKUP DATABASE volta TO DISK = '{bak}' WITH INIT, ENCRYPTION (ALGORITHM = AES_256, SERVER CERTIFICATE = ce)")] {
        let erro = b.e.execute_in_session_strict(&mut a, sql).map(|_| ()).expect_err(sql).to_string();
        assert!(erro.contains("smk.json"), "{sql}: {erro}");
    }
    assert!(chaves(&b) == guardadas, "arquivo de chave alterado");
}

/// Chaves que sobraram no nome novo são de outro banco. Se elas não abrem, criar, renomear e restaurar nesse nome falham e não deixam
/// banco nenhum. Com `smk.json` de volta tudo funciona sem reiniciar, e o banco novo não herda nada.
#[test]
fn nome_com_chaves_alheias_exige_a_chave_do_servico() {
    let antes = base();
    let mut a = antes.e.new_session();
    for sql in ["CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'", "CREATE CERTIFICATE ce WITH SUBJECT='x'"] {
        ok(&antes, &mut a, sql);
    }
    for nome in ["v1", "v2", "v3"] {
        for sql in [&format!("CREATE DATABASE {nome}"), &format!("USE {nome}"), "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'",
            "CREATE CERTIFICATE alheio WITH SUBJECT='x'", "USE master"] {
            ok(&antes, &mut a, sql);
        }
        // Como na 0.2.0: o banco some e as chaves ficam no nome.
        antes.e.catalog.lock().unwrap().drop_database(nome).unwrap();
    }
    let b = reaberta_sem_smk(&antes);
    let mut a = b.e.new_session();
    let bak = b.dir.join("o.bak").display().to_string();
    ok(&b, &mut a, "CREATE DATABASE livre");
    ok(&b, &mut a, "CREATE TABLE livre.dbo.t(id int); INSERT livre.dbo.t VALUES (7)");
    ok(&b, &mut a, &format!("BACKUP DATABASE livre TO DISK = '{bak}'"));
    let comandos = |nomes: [&str; 3]| [format!("CREATE DATABASE {}", nomes[0]), format!("ALTER DATABASE livre MODIFY NAME = {}", nomes[1]),
        format!("RESTORE DATABASE {} FROM DISK = '{bak}'", nomes[2])];
    let bancos = |a: &mut SessionState| ok(&b, a, "SELECT name FROM sys.databases ORDER BY name");
    let existentes = bancos(&mut a);
    let recusa = |a: &mut SessionState, nomes: [&str; 3], arquivo: &str| {
        let guardadas = chaves(&b);
        for sql in comandos(nomes) {
            let erro = b.e.execute_in_session_strict(a, &sql).map(|_| ()).expect_err(&sql).to_string();
            assert!(erro.contains(arquivo), "{sql}: {erro}");
            assert_eq!(bancos(a), existentes, "{sql}");
            assert!(chaves(&b) == guardadas, "{sql}: arquivo de chave alterado");
        }
        assert_eq!(ok(&b, a, "SELECT id FROM livre.dbo.t"), [["7"]]);
    };
    recusa(&mut a, ["v1", "v2", "v3"], "smk.json");
    // Ilegível não quer dizer sem chaves, nem para nomes que nunca tiveram.
    let keystore = b.dir.join("keystore.json");
    let inteiro = std::fs::read(&keystore).unwrap();
    for ruim in ["", "{", r#"{"version":1}"#] {
        std::fs::write(&keystore, ruim).unwrap();
        recusa(&mut a, ["n1", "n2", "n3"], "keystore.json");
    }
    std::fs::write(&keystore, inteiro).unwrap();

    // Nomes sem chaves não dependem de `smk.json`.
    for sql in comandos(["n1", "n2", "n3"]) { ok(&b, &mut a, &sql); }
    ok(&b, &mut a, "ALTER DATABASE n2 MODIFY NAME = livre");
    assert!(ok(&b, &mut a, "SELECT name FROM sys.certificates").is_empty());

    // Mesmo servidor, sem reiniciar.
    std::fs::copy(antes.dir.join("smk.json"), b.dir.join("smk.json")).unwrap();
    assert_eq!(ok(&b, &mut a, "SELECT name FROM sys.certificates"), [["ce"]]);
    ok(&b, &mut a, &format!("BACKUP DATABASE n1 TO DISK = '{bak}2' WITH INIT, ENCRYPTION (ALGORITHM = AES_256, SERVER CERTIFICATE = ce)"));
    for sql in comandos(["v1", "v2", "v3"]) { ok(&b, &mut a, &sql); }
    for nome in ["v1", "v2", "v3"] {
        ok(&b, &mut a, &format!("USE {nome}"));
        assert!(ok(&b, &mut a, "SELECT name FROM sys.certificates").is_empty(), "{nome}");
    }
}

/// Quem perdeu `smk.json` de vez ainda pode apagar o banco, e a resposta diz que as chaves dele ficaram.
#[test]
fn drop_database_avisa_que_as_chaves_ficaram() {
    let antes = base();
    let mut a = antes.e.new_session();
    for sql in ["CREATE DATABASE comchave", "USE comchave", "CREATE CERTIFICATE ce WITH SUBJECT='x'", "USE master", "CREATE DATABASE semchave"] {
        ok(&antes, &mut a, sql);
    }
    let b = reaberta_sem_smk(&antes);
    let mut a = b.e.new_session();
    let guardadas = chaves(&b);
    let mut apagar = |nome: &str| b.e.execute_in_session_strict(&mut a, &format!("DROP DATABASE {nome}")).unwrap().info_messages.join("\n");
    let aviso = apagar("comchave");
    assert!(aviso.contains("'comchave'") && aviso.contains("keystore.json"), "{aviso}");
    assert_eq!(apagar("semchave"), "");
    assert!(chaves(&b) == guardadas, "arquivo de chave alterado");
    let mut a = b.e.new_session();
    assert!(ok(&b, &mut a, "SELECT name FROM sys.databases WHERE name IN ('comchave', 'semchave')").is_empty());

    // O nome só volta a servir quando as chaves abrem, e o banco novo não as herda.
    assert_eq!(erro(&b, &mut a, "CREATE DATABASE comchave"), 33094);
    std::fs::copy(antes.dir.join("smk.json"), b.dir.join("smk.json")).unwrap();
    ok(&b, &mut a, "CREATE DATABASE comchave");
    ok(&b, &mut a, "USE comchave");
    assert!(ok(&b, &mut a, "SELECT name FROM sys.certificates").is_empty());
}

/// A 0.2.0 renomeava só o catálogo: a segurança e as chaves ficavam no nome antigo.
#[test]
fn volta_do_nome_recupera_usuarios_e_chaves_do_proprio_banco() {
    let b = base();
    let mut a = b.e.new_session();
    let renomear_na_020 = |de: &str, para: &str| { b.e.catalog.lock().unwrap().rename_database(de, para).unwrap(); };
    let chave = "CREATE MASTER KEY ENCRYPTION BY PASSWORD='Chave!Forte2026x'";
    for sql in ["CREATE LOGIN l1 WITH PASSWORD='Abc12345!x'", "CREATE LOGIN l2 WITH PASSWORD='Abc12345!x'",
        "CREATE DATABASE k1", "USE k1", "CREATE USER us FOR LOGIN l1", chave, "CREATE CERTIFICATE ce WITH SUBJECT='x'", "USE master"] {
        ok(&b, &mut a, sql);
    }
    renomear_na_020("k1", "k2");
    std::thread::sleep(std::time::Duration::from_millis(50));
    for sql in ["USE k2", "CREATE USER u2 FOR LOGIN l2", chave, "CREATE CERTIFICATE c2 WITH SUBJECT='y'", "USE master"] {
        ok(&b, &mut a, sql);
    }
    let usuarios = "SELECT name FROM sys.database_principals WHERE name IN ('us', 'u2') ORDER BY name";
    for (atual, nome) in [("k2", "k1"), ("k1", "k3"), ("k3", "k1")] {
        ok(&b, &mut a, &format!("ALTER DATABASE {atual} MODIFY NAME = {nome}"));
        ok(&b, &mut a, &format!("USE {nome}"));
        assert_eq!(ok(&b, &mut a, usuarios), [["us"]], "{nome}");
        assert_eq!(ok(&b, &mut a, "SELECT name FROM sys.certificates"), [["ce"]], "{nome}");
        ok(&b, &mut a, "USE master");
    }

    // O que outro banco deixou no nome novo não passa para este.
    ok(&b, &mut a, "CREATE DATABASE p1");
    std::thread::sleep(std::time::Duration::from_millis(50));
    for sql in ["CREATE DATABASE p2", "USE p2", "CREATE USER us FOR LOGIN l1", "USE p1", "CREATE USER u2 FOR LOGIN l2", "USE master"] {
        ok(&b, &mut a, sql);
    }
    renomear_na_020("p2", "p3");
    ok(&b, &mut a, "ALTER DATABASE p1 MODIFY NAME = p2");
    ok(&b, &mut a, "USE p2");
    assert_eq!(ok(&b, &mut a, usuarios), [["u2"]]);
}

/// O comando que falha porque o nome é de uma tabela não mexe nela: o ROLLBACK dele não a devolve ao estado de antes.
#[test]
fn criacao_recusada_nao_desfaz_o_que_outra_sessao_fez_na_tabela() {
    for sql in ["SELECT 1 AS x INTO t", "CREATE VIEW t AS SELECT 1 AS x", "CREATE PROCEDURE t AS SELECT 1", "DROP VIEW t"] {
        let b = base();
        let (mut a, mut c) = (b.e.new_session(), b.e.new_session());
        ok(&b, &mut a, "BEGIN TRAN");
        assert!(b.e.execute_in_session_strict(&mut a, sql).is_err(), "{sql}");
        ok(&b, &mut c, "ALTER TABLE t ADD novo int NOT NULL DEFAULT 7");
        ok(&b, &mut c, "CREATE TRIGGER tg ON t AFTER INSERT AS SELECT 1");
        ok(&b, &mut a, "IF @@TRANCOUNT > 0 ROLLBACK");
        assert_eq!(ok(&b, &mut a, "SELECT id, novo FROM t ORDER BY id"), [["1", "7"], ["2", "7"]], "{sql}");
        assert_eq!(ok(&b, &mut a, "SELECT COUNT(*) FROM sys.triggers WHERE name = 'tg'"), [["1"]], "{sql}");
    }
}

/// Sem ler as linhas não há como devolvê-las: dentro de transação o DROP é recusado, e a tabela segue acusando o erro.
#[test]
fn drop_de_tabela_ilegivel_em_transacao_e_recusado() {
    let b = base();
    let mut a = b.e.new_session();
    let marca = "marcadora".repeat(100);
    ok(&b, &mut a, &format!("CREATE TABLE ruim(p varchar(8000)); INSERT ruim VALUES ('{marca}')"));
    let dir = b.dir.with_extension("ilegivel");
    b.e.close_session(&mut a);
    b.e.catalog.lock().unwrap().storage().checkpoint().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    for f in std::fs::read_dir(&b.dir).unwrap().flatten().filter(|f| f.path().is_file()) {
        std::fs::copy(f.path(), dir.join(f.file_name())).unwrap();
    }
    std::fs::write(dir.join("caswal.log"), b"").unwrap();
    let mut dados = std::fs::read(dir.join("casdata.db")).unwrap();
    let em = dados.windows(9).position(|j| j == b"marcadora").expect("linha no arquivo de dados");
    dados[em] ^= 0xFF;
    std::fs::write(dir.join("casdata.db"), dados).unwrap();
    let e = cassql_exec::Engine::open(dir.clone()).unwrap();
    let mut s = e.new_session();
    let mut falha = |sql: &str| e.execute_in_session_strict(&mut s, sql).is_err();
    assert!(falha("SELECT * FROM ruim"));
    assert!(falha("BEGIN TRAN; DROP TABLE ruim"));
    assert!(!falha("IF @@TRANCOUNT > 0 ROLLBACK"));
    assert!(falha("SELECT * FROM ruim"), "a tabela voltou vazia");
    assert!(!falha("DROP TABLE ruim"));
    drop(e);
    let _ = std::fs::remove_dir_all(dir);
}

/// Queda entre criar o armazenamento e gravar o catálogo: o número da tabela se repete.
#[test]
fn numero_ja_usado_no_armazenamento_e_pulado() {
    let b = base();
    {
        let mut cat = b.e.catalog.lock().unwrap();
        let key = cat.storage_key_for("master", "dbo", "t").unwrap();
        let id: i32 = key.rsplit_once('#').unwrap().1.parse().unwrap();
        for next in id + 1..id + 4 {
            cat.storage().create_table(cassql_storage::TableDef { name: format!("dbo.n#{next}"), columns: Vec::new(), pages: Vec::new() }).unwrap();
        }
    }
    ok(&b, &mut b.e.new_session(), "CREATE TABLE n(id int); INSERT n VALUES (1)");
}
