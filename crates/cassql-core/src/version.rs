//! Identidade de versão anunciada aos clientes: SQL Server 2025 RTM (17.0.1000.7). Único ponto de edição.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use crate::{CasError, CasResult};

pub const PRODUCT_MAJOR: u8 = 17;
pub const PRODUCT_MINOR: u8 = 0;
pub const PRODUCT_BUILD: u16 = 1000;
pub const PRODUCT_REVISION: u16 = 7;

/// `SERVERPROPERTY('ProductVersion')`, PreLogin e LOGINACK.
pub const PRODUCT_VERSION: &str = "17.0.1000.7";
/// `SERVERPROPERTY('ResourceVersion')`.
pub const RESOURCE_VERSION: &str = "17.00.1000";
/// `@@MICROSOFTVERSION`: `(major << 24) | (minor << 16) | build`.
pub const MICROSOFT_VERSION: i32 =
    ((PRODUCT_MAJOR as i32) << 24) | ((PRODUCT_MINOR as i32) << 16) | PRODUCT_BUILD as i32;

/// Versão interna do banco (`sys.sysdatabases.version`, `dbi_version` da boot page): 957 = 2022, 998 = 2025.
pub const DATABASE_INTERNAL_VERSION: u16 = 998;
/// Versão interna gravada pelo SQL Server 2022 (e pelo casSQL até a v0.1.1).
pub const LEGACY_DATABASE_INTERNAL_VERSION: u16 = 957;

/// `SERVERPROPERTY('Edition')` (EditionID -2117995310): no SQL Server 2025 o Developer passou a se chamar "Enterprise
/// Developer" (Learn: SERVERPROPERTY, tabela de EditionID; "Developer Edition" vale até o 2022).
pub const EDITION: &str = "Enterprise Developer Edition (64-bit)";

/// Nível de compatibilidade padrão dos bancos novos (SQL Server 2025).
pub const DEFAULT_COMPATIBILITY_LEVEL: u8 = 170;
/// Nível assumido para um banco gravado sem o campo (catálogos anteriores à versão 2025).
pub const LEGACY_COMPATIBILITY_LEVEL: u8 = 160;

pub const CATALOG_FORMAT: u8 = 1;
pub const RAFT_SQL_V3_CATALOG_FORMAT: u8 = 2;

/// Abre `catalog.json` com o leitor posicionado no JSON, após o cabeçalho opcional.
pub fn open_catalog_json(data_dir: &Path) -> CasResult<Option<(u8, BufReader<std::fs::File>)>> {
    let mut reader = match std::fs::File::open(data_dir.join("catalog.json")) {
        Ok(file) => BufReader::new(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if reader.fill_buf()?.first() != Some(&0xFF) {
        return Ok(Some((0, reader)));
    }
    let mut header = [0; 2];
    if let Err(error) = reader.read_exact(&mut header) {
        if error.kind() != std::io::ErrorKind::UnexpectedEof {
            return Err(error.into());
        }
    }
    if !(1..=RAFT_SQL_V3_CATALOG_FORMAT).contains(&header[1]) {
        return Err(CasError::Storage(
            "A pasta de dados foi gravada por uma versão mais nova do casSQL: abra-a com essa versão. Nada foi alterado; não restaure nem apague arquivos.".into(),
        ));
    }
    Ok(Some((header[1], reader)))
}

/// Conferido antes de qualquer gravação na pasta.
pub fn refuse_newer_format(data_dir: &Path) -> CasResult<()> {
    open_catalog_json(data_dir)?;
    Ok(())
}

/// Versão que o servidor informa a uma sessão. Só identidade: não muda o que é gravado, permitido ou executado.
#[derive(Debug, PartialEq, Eq)]
pub struct ServerVersion {
    pub year: u16,
    pub major: u8,
    pub minor: u8,
    pub build: u16,
    pub product: &'static str,
    pub resource: &'static str,
    pub edition: &'static str,
    /// Maior nível de compatibilidade que essa versão conhece.
    pub max_compatibility_level: u8,
}

pub static SQL_SERVER_2025: ServerVersion = ServerVersion {
    year: 2025,
    major: PRODUCT_MAJOR,
    minor: PRODUCT_MINOR,
    build: PRODUCT_BUILD,
    product: PRODUCT_VERSION,
    resource: RESOURCE_VERSION,
    edition: EDITION,
    max_compatibility_level: DEFAULT_COMPATIBILITY_LEVEL,
};

pub static SQL_SERVER_2022: ServerVersion = ServerVersion {
    year: 2022,
    major: 16,
    minor: 0,
    build: 1000,
    product: "16.0.1000.6",
    resource: "16.00.1000",
    edition: "Developer Edition (64-bit)",
    max_compatibility_level: 160,
};

impl ServerVersion {
    /// Maior versão que o cliente suporta. O designer do SSMS 19 e do 20 recusa o major 17 do LOGINACK. O LOGIN7 dos dois é
    /// igual ao do 21 e do 22: só a versão do Microsoft.Data.SqlClient, no PRELOGIN, os separa. O sufixo do programa é traduzido.
    /// Medidos: 3.13 (SSMS 19.2) e 5.15 (SSMS 20.2). O SSMS 21 usa o 5.1.6 e o 22 usa o 6.1, pelas notas de versão.
    pub fn for_client(program: &str, driver: Option<(u8, u8)>) -> &'static Self {
        match driver {
            Some((3, 10..=19) | (5, 10..=15)) if program.starts_with("Microsoft SQL Server Management Studio") => &SQL_SERVER_2022,
            _ => &SQL_SERVER_2025,
        }
    }

    /// `@@MICROSOFTVERSION`.
    pub fn microsoft_version(&self) -> i32 {
        ((self.major as i32) << 24) | ((self.minor as i32) << 16) | self.build as i32
    }

    /// Texto de `@@VERSION`.
    pub fn banner(&self, engine_version: &str) -> String {
        format!(
            "Microsoft SQL Server {} (RTM) - {} (X64) \n\tcasSQL compatible engine ({})",
            self.year, self.product, engine_version
        )
    }
}

/// Texto de `@@VERSION` da versão padrão.
pub fn banner(engine_version: &str) -> String {
    SQL_SERVER_2025.banner(engine_version)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identidade_de_versao_e_consistente() {
        assert_eq!(
            PRODUCT_VERSION,
            format!("{}.{}.{}.{}", PRODUCT_MAJOR, PRODUCT_MINOR, PRODUCT_BUILD, PRODUCT_REVISION)
        );
        assert_eq!(RESOURCE_VERSION, format!("{}.{:02}.{}", PRODUCT_MAJOR, PRODUCT_MINOR, PRODUCT_BUILD));
        assert_eq!(MICROSOFT_VERSION, 285_213_672);
        assert_eq!(DATABASE_INTERNAL_VERSION, 998);
        assert_eq!(DEFAULT_COMPATIBILITY_LEVEL, 170);
        assert!(banner("0.1.1").starts_with("Microsoft SQL Server 2025 (RTM) - 17.0.1000.7 (X64)"));
    }

    #[test]
    fn versao_por_cliente() {
        let ssms = "Microsoft SQL Server Management Studio";
        for program in [ssms.to_string(), format!("{ssms} - Query"), format!("{ssms} - Consulta"), format!("{ssms} - Transact-SQL IntelliSense")] {
            for (driver, major) in [((3, 13), 16), ((5, 15), 16), ((5, 16), 17), ((6, 11), 17), ((4, 8), 17)] {
                assert_eq!(ServerVersion::for_client(&program, Some(driver)).major, major, "{program} {driver:?}");
            }
            assert_eq!(ServerVersion::for_client(&program, None), &SQL_SERVER_2025);
        }
        for program in ["", "sqlcmd", ".Net SqlClient Data Provider", "App - Microsoft SQL Server Management Studio"] {
            assert_eq!(ServerVersion::for_client(program, Some((5, 15))), &SQL_SERVER_2025, "{program}");
        }
        for v in [&SQL_SERVER_2022, &SQL_SERVER_2025] {
            assert!(v.product.starts_with(&format!("{}.{}.{}.", v.major, v.minor, v.build)));
            assert_eq!(v.resource, format!("{}.{:02}.{}", v.major, v.minor, v.build));
            assert_eq!(v.max_compatibility_level, v.major * 10);
            assert!(v.banner("x").contains(v.product));
        }
        assert_eq!(SQL_SERVER_2022.microsoft_version(), 0x1000_03E8);
        assert_eq!(SQL_SERVER_2025.microsoft_version(), MICROSOFT_VERSION);
    }
}
