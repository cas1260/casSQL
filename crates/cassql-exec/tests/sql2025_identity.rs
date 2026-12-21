//! Identidade SQL Server 2025 RTM (17.0.1000.7, compat 170, versão interna 998) vista por T-SQL real.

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
    let dir = std::env::temp_dir().join(format!("cassql_sql2025_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

fn col(r: &cassql_exec::ExecResult, name: &str) -> usize {
    r.columns.iter().position(|c| c.eq_ignore_ascii_case(name)).unwrap()
}

#[test]
fn versao_e_propriedades_do_servidor() {
    let dir = temp_dir("ident");
    let mut eng = Engine::open(dir.clone()).unwrap();
    let r = eng
        .execute(
            "SELECT @@VERSION, SERVERPROPERTY('ProductVersion'), SERVERPROPERTY('ProductMajorVersion'),
                    SERVERPROPERTY('ProductMinorVersion'), SERVERPROPERTY('ProductBuild'),
                    SERVERPROPERTY('ResourceVersion'), SERVERPROPERTY('ProductLevel'),
                    @@MICROSOFTVERSION, DATABASEPROPERTYEX('master', 'Version'), DATABASEPROPERTY('master', 'version'),
                    SERVERPROPERTY('Edition'), SERVERPROPERTY('EditionID'), SERVERPROPERTY('EngineEdition')",
        )
        .unwrap();
    let row = &r.rows[0];
    assert!(row[0].starts_with("Microsoft SQL Server 2025 (RTM) - 17.0.1000.7"), "{}", row[0]);
    // no 2025 o EditionID -2117995310 é "Developer Enterprise" (Learn: SERVERPROPERTY); "Developer Edition" vale até o 2022
    assert_eq!(
        &row[1..],
        &[
            "17.0.1000.7",
            "17",
            "0",
            "1000",
            "17.00.1000",
            "RTM",
            "285213672",
            "998",
            "998",
            "Enterprise Developer Edition (64-bit)",
            "-2117995310",
            "3"
        ]
    );
    // SQL Server 2025 (Learn: SERVERPROPERTY): 0 = autenticação SQL ligada; antes NULL (R15-E)
    let r = eng.execute("SELECT SERVERPROPERTY('IsExternalAuthenticationOnly')").unwrap();
    assert_eq!(r.rows[0][0], "0");
    drop(eng);
}

#[test]
fn niveis_de_compatibilidade_e_sp_helpdb() {
    let dir = temp_dir("compat");
    {
        let mut eng = Engine::open(dir.clone()).unwrap();
        eng.execute("CREATE DATABASE NovoDB").unwrap();
        eng.execute("CREATE DATABASE LegadoDB").unwrap();
        eng.execute("ALTER DATABASE LegadoDB SET COMPATIBILITY_LEVEL = 150").unwrap();
        let r = eng
            .execute("SELECT name, compatibility_level FROM sys.databases ORDER BY database_id")
            .unwrap();
        assert_eq!(
            r.rows,
            vec![
                vec!["master", "170"],
                vec!["tempdb", "170"],
                vec!["model", "170"],
                vec!["msdb", "170"],
                vec!["NovoDB", "170"],
                vec!["LegadoDB", "150"],
            ]
        );
        let v = eng.execute("SELECT version FROM sys.sysdatabases WHERE name = 'NovoDB'").unwrap();
        assert_eq!(v.rows, vec![vec!["998"]]);

        let h = eng.execute("EXEC sp_helpdb 'LegadoDB'").unwrap();
        assert_eq!(h.rows[0][col(&h, "compatibility_level")], "150");
        assert!(h.rows[0][col(&h, "status")].contains("Version=998"));
    }
    // Reabrir mantém o nível escolhido.
    let mut eng = Engine::open(dir.clone()).unwrap();
    let r = eng
        .execute("SELECT compatibility_level FROM sys.databases WHERE name IN ('LegadoDB', 'NovoDB') ORDER BY name")
        .unwrap();
    assert_eq!(r.rows, vec![vec!["150"], vec!["170"]]);

    // Revisão de código: `SET <opção>, COMPATIBILITY_LEVEL = <inválido>` dava 15048 DEPOIS de gravar a outra opção (o
    // cliente recebia erro com o banco já em SIMPLE ou OFFLINE). O nível é validado antes de qualquer efeito.
    let rm = |eng: &mut Engine| {
        eng.execute("SELECT recovery_model_desc, state_desc, compatibility_level FROM sys.databases WHERE name = 'LegadoDB'")
            .unwrap()
            .rows
    };
    let antes = rm(&mut eng);
    for ruim in [
        "ALTER DATABASE LegadoDB SET RECOVERY SIMPLE, COMPATIBILITY_LEVEL = 175",
        "ALTER DATABASE LegadoDB SET COMPATIBILITY_LEVEL = 175, OFFLINE",
    ] {
        let e = eng.execute(ruim).unwrap_err();
        assert!(matches!(e, cassql_core::CasError::Sql { number: 15048, .. }), "{ruim}: {e:?}");
        assert_eq!(rm(&mut eng), antes, "{ruim}: o banco mudou apesar do erro");
    }
    drop(eng);
}

#[test]
fn backup_2025_e_backup_da_v011_continuam_restauraveis() {
    let dir = temp_dir("bak");
    let bak = dir.join("app.bak");
    let bak_str = bak.to_string_lossy().replace('\'', "''");
    let mut eng = Engine::open(dir.clone()).unwrap();
    eng.execute("CREATE DATABASE AppDB").unwrap();
    eng.execute("USE AppDB").unwrap();
    eng.execute("CREATE TABLE dbo.t (id INT PRIMARY KEY, nome NVARCHAR(20))").unwrap();
    eng.execute("INSERT INTO dbo.t VALUES (1, N'um'), (2, N'dois')").unwrap();
    eng.execute("USE master").unwrap();
    eng.execute(&format!("BACKUP DATABASE AppDB TO DISK = '{}' WITH INIT, CHECKSUM", bak_str)).unwrap();

    let header = |eng: &mut Engine| {
        let h = eng.execute(&format!("RESTORE HEADERONLY FROM DISK = '{}'", bak_str)).unwrap();
        (
            h.rows[0][col(&h, "DatabaseVersion")].clone(),
            h.rows[0][col(&h, "SoftwareVersionMajor")].clone(),
            h.rows[0][col(&h, "CompatibilityLevel")].clone(),
        )
    };
    let restaura = |eng: &mut Engine| {
        eng.execute("DROP DATABASE AppDB").unwrap();
        eng.execute(&format!("RESTORE DATABASE AppDB FROM DISK = '{}' WITH REPLACE", bak_str)).unwrap();
        let r = eng.execute("SELECT id, nome FROM AppDB.dbo.t ORDER BY id").unwrap();
        assert_eq!(r.rows, vec![vec!["1", "um"], vec!["2", "dois"]]);
    };
    assert_eq!(header(&mut eng), ("998".into(), "17".into(), "170".into()));
    restaura(&mut eng);

    // A v0.1.1 gravava SSET major 16 (SQL Server 2022): o byte 93 do DBLK SSET fica fora do checksum do cabeçalho.
    // O CRC do arquivo inteiro (EOTM + 60) é zerado: zero = não carimbado, e a verificação é pulada.
    let mut raw = std::fs::read(&bak).unwrap();
    let sset = raw.windows(4).position(|w| w == b"SSET").unwrap();
    raw[sset + 93] = 16;
    let eotm = raw.windows(4).rposition(|w| w == b"EOTM").unwrap();
    raw[eotm + 60..eotm + 64].fill(0);
    std::fs::write(&bak, &raw).unwrap();
    assert_eq!(header(&mut eng), ("957".into(), "16".into(), "170".into()));
    restaura(&mut eng);

    drop(eng);
}
