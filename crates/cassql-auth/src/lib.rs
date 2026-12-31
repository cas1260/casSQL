use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, RwLock};

use cassql_core::{CasError, CasResult, ServerConfig, det};
use cassql_core::config::EntraIdentity;
use chrono::{DateTime, Duration, Utc};
use pbkdf2::pbkdf2_hmac;
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// Default PBKDF2-HMAC-SHA256 iteration count (OWASP-aligned).
pub const PBKDF2_ITERATIONS: u32 = 100_000;
/// Random salt length in bytes (128 bits).
pub const SALT_LEN: usize = 16;
/// Derived password hash length in bytes (256 bits).
pub const HASH_LEN: usize = 32;
/// Environment variable used to seed the initial `sa` login password on first bootstrap.
pub const ENV_SA_PASSWORD: &str = "CASSQL_SA_PASSWORD";
/// Fallback bootstrap password used only when neither explicit password nor `CASSQL_SA_PASSWORD` is provided.
const DEFAULT_BOOTSTRAP_SA_PASSWORD: &str = "CasSQL!Admin2025";
/// SQL Server authentication failure error number.
pub const SQL_ERR_LOGIN_FAILED: i32 = 18456;
/// SQL Server password policy violation error number.
pub const SQL_ERR_PASSWORD_POLICY: i32 = 15118;

mod audit;
mod legacy_023;

const SECURITY_FILE_NAME: &str = "security.json";
const AUDIT_LOG_FILE_NAME: &str = "security_audit.log";

/// Built-in SQL Server server-level roles.
pub const BUILTIN_SERVER_ROLES: &[(&str, i32)] = &[
    ("public", 2),
    ("sysadmin", 3),
    ("securityadmin", 4),
    ("serveradmin", 5),
    ("setupadmin", 6),
    ("processadmin", 7),
    ("diskadmin", 8),
    ("dbcreator", 9),
    ("bulkadmin", 10),
];

/// Built-in SQL Server database-level fixed roles.
pub const BUILTIN_DATABASE_ROLES: &[(&str, i32)] = &[
    ("public", 0),
    ("db_owner", 16384),
    ("db_accessadmin", 16385),
    ("db_securityadmin", 16386),
    ("db_ddladmin", 16387),
    ("db_backupoperator", 16389),
    ("db_datareader", 16390),
    ("db_datawriter", 16391),
    ("db_denydatareader", 16392),
    ("db_denydatawriter", 16393),
];

/// SEC: bancos de sistema onde o usuario `guest` esta habilitado (login sem usuario mapeado entra como guest).
pub const GUEST_DATABASES: &[&str] = &["master", "tempdb", "msdb", "model"];

/// Constant-time byte slice equality comparison to prevent timing side-channels.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Stored PBKDF2-HMAC-SHA256 password hash representation.
/// Never prints secret hash/salt bytes in `Debug`.
#[derive(Clone, Serialize, Deserialize)]
pub struct PasswordHash {
    pub iterations: u32,
    salt_hex: String,
    hash_hex: String,
}

impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PasswordHash")
            .field("iterations", &self.iterations)
            .field("salt", &"[REDACTED]")
            .field("hash", &"[REDACTED]")
            .finish()
    }
}

impl PasswordHash {
    /// Hash a password with a cryptographically random 16-byte salt and `PBKDF2_ITERATIONS` (100,000).
    pub fn from_password(password: &str) -> Self {
        Self::from_password_with_iterations(password, PBKDF2_ITERATIONS)
    }

    /// Hash a password with a specific iteration count (minimum 1).
    pub fn from_password_with_iterations(password: &str, iterations: u32) -> Self {
        let rounds = iterations.max(1);
        let mut salt = [0u8; SALT_LEN];
        det::fill_bytes(&mut salt);
        let mut derived = [0u8; HASH_LEN];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, rounds, &mut derived);
        let out = Self {
            iterations: rounds,
            salt_hex: hex::encode(salt),
            hash_hex: hex::encode(derived),
        };
        zeroize_bytes(&mut derived);
        out
    }

    /// Verify a candidate password against this stored hash using constant-time comparison.
    pub fn verify(&self, password: &str) -> bool {
        let Ok(salt) = hex::decode(&self.salt_hex) else {
            return false;
        };
        let Ok(expected) = hex::decode(&self.hash_hex) else {
            return false;
        };
        if salt.len() != SALT_LEN || expected.len() != HASH_LEN {
            return false;
        }
        let mut candidate = [0u8; HASH_LEN];
        pbkdf2_hmac::<Sha256>(
            password.as_bytes(),
            &salt,
            self.iterations.max(1),
            &mut candidate,
        );
        let matched = constant_time_eq(&candidate, &expected);
        zeroize_bytes(&mut candidate);
        matched
    }
}

/// Convenience function to hash a password using PBKDF2-HMAC-SHA256 (100,000 iterations, 16-byte salt).
pub fn hash_password(password: &str) -> PasswordHash {
    PasswordHash::from_password(password)
}

/// Convenience function to verify a password in constant time.
pub fn verify_password(password: &str, stored: &PasswordHash) -> bool {
    stored.verify(password)
}

struct PasswordRng;

impl RngCore for PasswordRng {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        det::fill_bytes(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

/// Generate a cryptographically random strong password for `sa`
/// that satisfies `PasswordPolicy` (uppercase, lowercase, digit, symbol, 24 chars).
pub fn generate_random_sa_password() -> String {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGIT: &[u8] = b"23456789";
    const SYMBOL: &[u8] = b"!@#$%^&*-_=+";
    const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_=+";
    const LEN: usize = 24;

    let mut rng = PasswordRng;
    let mut chars = Vec::with_capacity(LEN);
    chars.push(UPPER[rng.gen_range(0..UPPER.len())]);
    chars.push(LOWER[rng.gen_range(0..LOWER.len())]);
    chars.push(DIGIT[rng.gen_range(0..DIGIT.len())]);
    chars.push(SYMBOL[rng.gen_range(0..SYMBOL.len())]);
    while chars.len() < LEN {
        chars.push(ALL[rng.gen_range(0..ALL.len())]);
    }
    for i in (1..chars.len()).rev() {
        let j = rng.gen_range(0..=i);
        chars.swap(i, j);
    }
    String::from_utf8(chars).expect("ASCII password alphabet")
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn normalize_ident(name: &str) -> String {
    name.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn normalize_object_name(obj: &str) -> String {
    obj.split('.')
        .map(normalize_ident)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

fn object_matches(entry_obj: &Option<String>, target_obj: &Option<String>) -> bool {
    match (entry_obj, target_obj) {
        // Database-wide permission applies to database-level checks and any object in that DB.
        (None, _) => true,
        // Object-scoped permission does not grant/deny a database-wide check with no object.
        (Some(_), None) => false,
        (Some(e), Some(t)) => {
            if e == t {
                return true;
            }
            // Treat `dbo.foo` and `foo` as equivalent when schema is omitted.
            let e_unqual = e.strip_prefix("dbo.").unwrap_or(e.as_str());
            let t_unqual = t.strip_prefix("dbo.").unwrap_or(t.as_str());
            let e_is_dbo_or_unqual = !e.contains('.') || e.starts_with("dbo.");
            let t_is_dbo_or_unqual = !t.contains('.') || t.starts_with("dbo.");
            e_is_dbo_or_unqual && t_is_dbo_or_unqual && e_unqual == t_unqual
        }
    }
}

/// Password complexity and failed-login lockout policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PasswordPolicy {
    pub enforce_policy: bool,
    pub min_length: usize,
    pub require_uppercase: bool,
    pub require_lowercase: bool,
    pub require_digit: bool,
    pub require_symbol: bool,
    pub max_failed_attempts: u32,
    pub lockout_duration_secs: i64,
}

impl Default for PasswordPolicy {
    fn default() -> Self {
        Self {
            enforce_policy: false,
            min_length: 8,
            require_uppercase: true,
            require_lowercase: true,
            require_digit: true,
            require_symbol: false,
            max_failed_attempts: 5,
            lockout_duration_secs: 300,
        }
    }
}

impl PasswordPolicy {
    /// Validate a candidate password against this policy's length and character-class rules.
    pub fn validate(&self, password: &str) -> CasResult<()> {
        if password.len() < self.min_length {
            return Err(CasError::Sql {
                number: SQL_ERR_PASSWORD_POLICY,
                message: format!(
                    "Password validation failed. The password does not meet minimum length requirement ({}).",
                    self.min_length
                ),
            });
        }
        if self.require_uppercase && !password.chars().any(|c| c.is_ascii_uppercase()) {
            return Err(CasError::Sql {
                number: SQL_ERR_PASSWORD_POLICY,
                message: "Password validation failed. The password must contain an uppercase character.".to_string(),
            });
        }
        if self.require_lowercase && !password.chars().any(|c| c.is_ascii_lowercase()) {
            return Err(CasError::Sql {
                number: SQL_ERR_PASSWORD_POLICY,
                message: "Password validation failed. The password must contain a lowercase character.".to_string(),
            });
        }
        if self.require_digit && !password.chars().any(|c| c.is_ascii_digit()) {
            return Err(CasError::Sql {
                number: SQL_ERR_PASSWORD_POLICY,
                message: "Password validation failed. The password must contain a numeric digit.".to_string(),
            });
        }
        if self.require_symbol && !password.chars().any(|c| !c.is_ascii_alphanumeric()) {
            return Err(CasError::Sql {
                number: SQL_ERR_PASSWORD_POLICY,
                message: "Password validation failed. The password must contain a symbol character.".to_string(),
            });
        }
        Ok(())
    }
}

/// SQL Server permissions supported by the authorization engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Permission {
    Select,
    Insert,
    Update,
    Delete,
    Execute,
    Alter,
    Control,
    CreateTable,
    CreateView,
    CreateProcedure,
    BackupDatabase,
    ViewDefinition,
    All,
    // SEC: permissoes adicionais (database/server scope).
    References,
    TakeOwnership,
    CreateFunction,
    CreateSchema,
    CreateRole,
    CreateDatabase,
    BackupLog,
    Connect,
    Impersonate,
    AlterAnyUser,
    AlterAnyRole,
    AlterAnySchema,
    ViewDatabaseState,
    // SEC: server scope.
    ControlServer,
    CreateAnyDatabase,
    AlterAnyDatabase,
    ViewAnyDatabase,
    ViewServerState,
    AlterAnyLogin,
    AlterAnyServerRole,
    ConnectSql,
    ViewAnyDefinition,
    AlterServerState,
    AlterSettings,
    // SEC: demais permissoes de servidor do SQL Server 2022 (SSMS Propriedades do Servidor > Permissoes).
    // ponytail: gravadas/listadas/negadas como as outras; o motor nao tem os recursos que elas protegem.
    AdministerBulkOperations,
    AlterAnyAvailabilityGroup,
    AlterAnyConnection,
    AlterAnyCredential,
    AlterAnyEndpoint,
    AlterAnyEventNotification,
    AlterAnyEventSession,
    AlterAnyLinkedServer,
    AlterAnyServerAudit,
    AlterResources,
    AlterTrace,
    AuthenticateServer,
    ConnectAnyDatabase,
    CreateAnyEventSession,
    CreateAvailabilityGroup,
    CreateDdlEventNotification,
    CreateEndpoint,
    CreateLogin,
    CreateServerRole,
    CreateTraceEventNotification,
    ExternalAccessAssembly,
    ImpersonateAnyLogin,
    SelectAllUserSecurables,
    Shutdown,
    UnsafeAssembly,
    ViewAnyCryptographicallySecuredDefinition,
    ViewAnyErrorLog,
    ViewAnyPerformanceDefinition,
    ViewAnySecurityDefinition,
    ViewServerPerformanceState,
    ViewServerSecurityState,
    // Service Broker, CLR e Ledger (banco, salvo RECEIVE na fila e SEND no serviço).
    Receive,
    Send,
    CreateQueue,
    CreateService,
    CreateContract,
    CreateMessageType,
    CreateRoute,
    AlterAnyRoute,
    CreateRemoteServiceBinding,
    AlterAnyRemoteServiceBinding,
    CreateAssembly,
    CreateAggregate,
    CreateType,
    EnableLedger,
    AlterLedger,
    ViewLedgerContent,
    GenerateLedgerDigest,
    AlterLedgerConfiguration,
    AlterAnyContract,
    AlterAnyMessageType,
    AlterAnyService,
    AlterAnyAssembly,
}

/// SEC: `(permissao, nome T-SQL, sys.server_permissions.type)` das permissoes so de servidor.
const SERVER_PERMS: &[(Permission, &str, &str)] = &[
    (Permission::ControlServer, "CONTROL SERVER", "CL  "),
    (Permission::CreateAnyDatabase, "CREATE ANY DATABASE", "CRDB"),
    (Permission::AlterAnyDatabase, "ALTER ANY DATABASE", "ALDB"),
    (Permission::ViewAnyDatabase, "VIEW ANY DATABASE", "VWDB"),
    (Permission::ViewServerState, "VIEW SERVER STATE", "VWSS"),
    (Permission::AlterAnyLogin, "ALTER ANY LOGIN", "ALLG"),
    (Permission::AlterAnyServerRole, "ALTER ANY SERVER ROLE", "ALSR"),
    (Permission::ConnectSql, "CONNECT SQL", "COSQ"),
    (Permission::ViewAnyDefinition, "VIEW ANY DEFINITION", "VWAD"),
    (Permission::AlterServerState, "ALTER SERVER STATE", "ALSS"),
    (Permission::AlterSettings, "ALTER SETTINGS", "ALST"),
    (Permission::AdministerBulkOperations, "ADMINISTER BULK OPERATIONS", "ADBO"),
    (Permission::AlterAnyAvailabilityGroup, "ALTER ANY AVAILABILITY GROUP", "ALAG"),
    (Permission::AlterAnyConnection, "ALTER ANY CONNECTION", "ALCO"),
    (Permission::AlterAnyCredential, "ALTER ANY CREDENTIAL", "ALCD"),
    (Permission::AlterAnyEndpoint, "ALTER ANY ENDPOINT", "ALHE"),
    (Permission::AlterAnyEventNotification, "ALTER ANY EVENT NOTIFICATION", "ALES"),
    (Permission::AlterAnyEventSession, "ALTER ANY EVENT SESSION", "AAES"),
    (Permission::AlterAnyLinkedServer, "ALTER ANY LINKED SERVER", "ALLS"),
    (Permission::AlterAnyServerAudit, "ALTER ANY SERVER AUDIT", "ALAA"),
    (Permission::AlterResources, "ALTER RESOURCES", "ALRS"),
    (Permission::AlterTrace, "ALTER TRACE", "ALTR"),
    (Permission::AuthenticateServer, "AUTHENTICATE SERVER", "AUTH"),
    (Permission::ConnectAnyDatabase, "CONNECT ANY DATABASE", "CADB"),
    (Permission::CreateAnyEventSession, "CREATE ANY EVENT SESSION", "CRES"),
    (Permission::CreateAvailabilityGroup, "CREATE AVAILABILITY GROUP", "CRAC"),
    (Permission::CreateDdlEventNotification, "CREATE DDL EVENT NOTIFICATION", "CRDE"),
    (Permission::CreateEndpoint, "CREATE ENDPOINT", "CRHE"),
    (Permission::CreateLogin, "CREATE LOGIN", "CRLG"),
    (Permission::CreateServerRole, "CREATE SERVER ROLE", "CRSR"),
    (Permission::CreateTraceEventNotification, "CREATE TRACE EVENT NOTIFICATION", "CRTE"),
    (Permission::ExternalAccessAssembly, "EXTERNAL ACCESS ASSEMBLY", "XA  "),
    (Permission::ImpersonateAnyLogin, "IMPERSONATE ANY LOGIN", "IAL "),
    (Permission::SelectAllUserSecurables, "SELECT ALL USER SECURABLES", "SUS "),
    (Permission::Shutdown, "SHUTDOWN", "SHDN"),
    (Permission::UnsafeAssembly, "UNSAFE ASSEMBLY", "XU  "),
    (Permission::ViewAnyCryptographicallySecuredDefinition, "VIEW ANY CRYPTOGRAPHICALLY SECURED DEFINITION", "VACD"),
    (Permission::ViewAnyErrorLog, "VIEW ANY ERROR LOG", "VAEL"),
    (Permission::ViewAnyPerformanceDefinition, "VIEW ANY PERFORMANCE DEFINITION", "VAPD"),
    (Permission::ViewAnySecurityDefinition, "VIEW ANY SECURITY DEFINITION", "VASD"),
    (Permission::ViewServerPerformanceState, "VIEW SERVER PERFORMANCE STATE", "VSPS"),
    (Permission::ViewServerSecurityState, "VIEW SERVER SECURITY STATE", "VSSS"),
];

impl Permission {
    /// Não existe na 0.2.3: a pasta leva a marca `permissions` e o cluster usa o formato novo.
    /// As variantes novas ficam no fim do `enum`, a partir de `Receive`.
    pub fn is_new_in_024(self) -> bool {
        self >= Permission::Receive
    }

    /// SEC: permissões de servidor reconhecidas pelo motor (para `sys.fn_my_permissions`).
    pub fn server_permissions() -> impl Iterator<Item = (Permission, &'static str, &'static str)> {
        SERVER_PERMS.iter().copied()
    }

    /// Returns true if `self` encompasses `requested` (e.g. `All` or `Control` covers everything).
    pub fn covers(self, requested: Permission) -> bool {
        self == requested
            || self == Permission::All
            || self == Permission::Control
            || (self == Permission::ControlServer && requested.is_server_level())
            || !legacy_023::ativo() && matches!((self, requested),
                (Permission::AlterAnyRoute, Permission::CreateRoute)
                | (Permission::AlterAnyRemoteServiceBinding, Permission::CreateRemoteServiceBinding)
                | (Permission::AlterAnyContract, Permission::CreateContract)
                | (Permission::AlterAnyAssembly, Permission::CreateAssembly)
                | (Permission::AlterAnyMessageType, Permission::CreateMessageType)
                | (Permission::AlterAnyService, Permission::CreateService)
                | (Permission::AlterAnyEndpoint, Permission::CreateEndpoint)
                // ALTER do banco também cobre o que os ALTER ANY abaixo cobrem.
                | (Permission::Alter, Permission::AlterAnyRoute | Permission::CreateRoute
                    | Permission::AlterAnyRemoteServiceBinding | Permission::CreateRemoteServiceBinding
                    | Permission::AlterAnyContract | Permission::CreateContract
                    | Permission::AlterAnyAssembly
                    | Permission::AlterAnyMessageType | Permission::CreateMessageType
                    | Permission::AlterAnyService | Permission::CreateService
                    | Permission::CreateQueue
                    | Permission::CreateTable | Permission::CreateView | Permission::CreateProcedure | Permission::CreateFunction
                    | Permission::CreateSchema | Permission::CreateRole | Permission::CreateAggregate | Permission::CreateAssembly | Permission::CreateType
                    | Permission::AlterAnyUser | Permission::AlterAnyRole | Permission::AlterAnySchema)
                | (Permission::AlterAnySchema, Permission::CreateSchema)
                | (Permission::AlterAnyRole, Permission::CreateRole))
    }

    /// SEC: permissoes que existem apenas em escopo de servidor.
    pub fn is_server_level(self) -> bool {
        SERVER_PERMS.iter().any(|(p, _, _)| *p == self)
    }

    /// SEC: codigo de 4 caracteres de `sys.database_permissions.type` / `sys.server_permissions.type`.
    pub fn type_code(self, server_scope: bool) -> &'static str {
        if let Some((_, _, code)) = SERVER_PERMS.iter().find(|(p, _, _)| *p == self) {
            // CREATE ANY DATABASE e CREATE DATABASE compartilham o codigo CRDB
            return code;
        }
        match self {
            Permission::Select => "SL  ",
            Permission::Insert => "IN  ",
            Permission::Update => "UP  ",
            Permission::Delete => "DL  ",
            Permission::Execute => "EX  ",
            Permission::References => "RF  ",
            Permission::Alter => "AL  ",
            Permission::Control => "CL  ",
            Permission::TakeOwnership => "TO  ",
            Permission::ViewDefinition => "VW  ",
            Permission::CreateTable => "CRTB",
            Permission::CreateView => "CRVW",
            Permission::CreateProcedure => "CRPR",
            Permission::CreateFunction => "CRFN",
            Permission::CreateSchema => "CRSM",
            Permission::Receive => "RC  ",
            Permission::Send => "SN  ",
            Permission::CreateQueue => "CRQU",
            Permission::CreateService => "CRSV",
            Permission::CreateContract => "CRSC",
            Permission::CreateMessageType => "CRMT",
            Permission::AlterAnyContract => "ALSC",
            Permission::AlterAnyAssembly => "ALAS",
            Permission::AlterAnyMessageType => "ALMT",
            Permission::AlterAnyService => "ALSV",
            Permission::CreateRoute => "CRRT",
            Permission::AlterAnyRoute => "ALRT",
            Permission::CreateRemoteServiceBinding => "CRSB",
            Permission::AlterAnyRemoteServiceBinding => "ALSB",
            Permission::CreateAssembly => "CRAS",
            Permission::CreateAggregate => "CRAG",
            Permission::CreateType => "CRTY",
            Permission::EnableLedger => "EL  ",
            Permission::AlterLedger => "ALR ",
            Permission::ViewLedgerContent => "VLC ",
            // ponytail: código sem documentação da Microsoft; trocar quando lido de um SQL Server 2022.
            Permission::GenerateLedgerDigest => "GLD ",
            Permission::AlterLedgerConfiguration => "ALC ",
            Permission::CreateRole => "CRRL",
            Permission::CreateDatabase => "CRDB",
            Permission::BackupDatabase => "BADB",
            Permission::BackupLog => "BALO",
            Permission::Connect => "CO  ",
            Permission::Impersonate => "IM  ",
            Permission::AlterAnyUser => "ALUS",
            Permission::AlterAnyRole => "ALRL",
            Permission::AlterAnySchema => "ALSM",
            Permission::ViewDatabaseState => "VWDS",
            Permission::All => {
                if server_scope {
                    "CL  "
                } else {
                    "ALL "
                }
            }
            _ => "    ", // permissoes de servidor: resolvidas por SERVER_PERMS acima
        }
    }
}

/// SEC: quem executa — login efetivo e, sob `EXECUTE AS USER`, o usuario de banco assumido
/// (sem o bypass de sysadmin, como no SQL Server).
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub login: String,
    pub as_user: Option<String>,
    /// Banco em que `as_user` vale; nos outros ele é o guest (TRUSTWORTHY não existe aqui).
    pub as_db: Option<String>,
    pub as_principal_id: Option<i32>,
}

impl Caller {
    pub fn login(login: &str) -> Self {
        Self {
            login: login.to_string(),
            as_user: None,
            as_db: None,
            as_principal_id: None,
        }
    }
}

/// SEC: falha de autenticacao com numero/estado/severidade reais do SQL Server.
#[derive(Debug, Clone)]
pub struct AuthFailure {
    pub number: i32,
    pub state: u8,
    pub severity: u8,
    pub message: String,
}

/// SEC: estado/severidade do token ERROR para os erros de seguranca que o SQL Server emite.
pub fn sec_error_class(number: i32) -> Option<(u8, u8)> {
    match number {
        229 | 230 | 297 | 262 | 916 => Some((5, 14)),
        4606 | 4611 | 4618 | 15173 | 15247 | 15284 => Some((1, 16)),
        15144 | 15150 | 15151 | 15517 | 15406 | 15007 | 15008 | 15009 | 15010 | 15011 | 15023 | 15025 | 15281 | 15350 | 15377 => {
            Some((1, 16))
        }
        2760 => Some((1, 16)),
        _ => None,
    }
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some((_, name, _)) = SERVER_PERMS.iter().find(|(p, _, _)| p == self) {
            return f.write_str(name);
        }
        let s = match self {
            Permission::Select => "SELECT",
            Permission::Insert => "INSERT",
            Permission::Update => "UPDATE",
            Permission::Delete => "DELETE",
            Permission::Execute => "EXECUTE",
            Permission::Alter => "ALTER",
            Permission::Control => "CONTROL",
            Permission::CreateTable => "CREATE TABLE",
            Permission::CreateView => "CREATE VIEW",
            Permission::CreateProcedure => "CREATE PROCEDURE",
            Permission::BackupDatabase => "BACKUP DATABASE",
            Permission::ViewDefinition => "VIEW DEFINITION",
            Permission::All => "ALL",
            Permission::References => "REFERENCES",
            Permission::TakeOwnership => "TAKE OWNERSHIP",
            Permission::CreateFunction => "CREATE FUNCTION",
            Permission::CreateSchema => "CREATE SCHEMA",
            Permission::CreateRole => "CREATE ROLE",
            Permission::CreateDatabase => "CREATE DATABASE",
            Permission::BackupLog => "BACKUP LOG",
            Permission::Connect => "CONNECT",
            Permission::Impersonate => "IMPERSONATE",
            Permission::AlterAnyUser => "ALTER ANY USER",
            Permission::AlterAnyRole => "ALTER ANY ROLE",
            Permission::AlterAnySchema => "ALTER ANY SCHEMA",
            Permission::ViewDatabaseState => "VIEW DATABASE STATE",
            Permission::Receive => "RECEIVE",
            Permission::Send => "SEND",
            Permission::CreateQueue => "CREATE QUEUE",
            Permission::CreateService => "CREATE SERVICE",
            Permission::CreateContract => "CREATE CONTRACT",
            Permission::CreateMessageType => "CREATE MESSAGE TYPE",
            Permission::AlterAnyContract => "ALTER ANY CONTRACT",
            Permission::AlterAnyAssembly => "ALTER ANY ASSEMBLY",
            Permission::AlterAnyMessageType => "ALTER ANY MESSAGE TYPE",
            Permission::AlterAnyService => "ALTER ANY SERVICE",
            Permission::CreateRoute => "CREATE ROUTE",
            Permission::AlterAnyRoute => "ALTER ANY ROUTE",
            Permission::CreateRemoteServiceBinding => "CREATE REMOTE SERVICE BINDING",
            Permission::AlterAnyRemoteServiceBinding => "ALTER ANY REMOTE SERVICE BINDING",
            Permission::CreateAssembly => "CREATE ASSEMBLY",
            Permission::CreateAggregate => "CREATE AGGREGATE",
            Permission::CreateType => "CREATE TYPE",
            Permission::EnableLedger => "ENABLE LEDGER",
            Permission::AlterLedger => "ALTER LEDGER",
            Permission::ViewLedgerContent => "VIEW LEDGER CONTENT",
            Permission::GenerateLedgerDigest => "GENERATE LEDGER DIGEST",
            Permission::AlterLedgerConfiguration => "ALTER LEDGER CONFIGURATION",
            _ => unreachable!("permissao de servidor tratada por SERVER_PERMS"),
        };
        f.write_str(s)
    }
}

impl FromStr for Permission {
    type Err = CasError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s
            .trim()
            .to_ascii_uppercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        match normalized.as_str() {
            "SELECT" => Ok(Permission::Select),
            "INSERT" => Ok(Permission::Insert),
            "UPDATE" => Ok(Permission::Update),
            "DELETE" => Ok(Permission::Delete),
            "EXECUTE" | "EXEC" => Ok(Permission::Execute),
            "ALTER" => Ok(Permission::Alter),
            "CONTROL" => Ok(Permission::Control),
            "CREATE TABLE" | "CREATETABLE" => Ok(Permission::CreateTable),
            "CREATE VIEW" | "CREATEVIEW" => Ok(Permission::CreateView),
            "CREATE PROCEDURE" | "CREATE PROC" | "CREATEPROCEDURE" => {
                Ok(Permission::CreateProcedure)
            }
            "BACKUP DATABASE" | "BACKUPDATABASE" => Ok(Permission::BackupDatabase),
            "VIEW DEFINITION" | "VIEWDEFINITION" => Ok(Permission::ViewDefinition),
            "ALL" | "ALL PRIVILEGES" => Ok(Permission::All),
            "REFERENCES" => Ok(Permission::References),
            "TAKE OWNERSHIP" => Ok(Permission::TakeOwnership),
            "CREATE FUNCTION" => Ok(Permission::CreateFunction),
            "CREATE SCHEMA" => Ok(Permission::CreateSchema),
            "CREATE ROLE" => Ok(Permission::CreateRole),
            "CREATE DATABASE" => Ok(Permission::CreateDatabase),
            "BACKUP LOG" => Ok(Permission::BackupLog),
            "CONNECT" => Ok(Permission::Connect),
            "IMPERSONATE" => Ok(Permission::Impersonate),
            "ALTER ANY USER" => Ok(Permission::AlterAnyUser),
            "ALTER ANY ROLE" => Ok(Permission::AlterAnyRole),
            "ALTER ANY SCHEMA" => Ok(Permission::AlterAnySchema),
            "VIEW DATABASE STATE" => Ok(Permission::ViewDatabaseState),
            "VIEW DATABASE PERFORMANCE STATE" => Ok(Permission::ViewDatabaseState),
            "RECEIVE" => Ok(Permission::Receive),
            "SEND" => Ok(Permission::Send),
            "CREATE QUEUE" => Ok(Permission::CreateQueue),
            "CREATE SERVICE" => Ok(Permission::CreateService),
            "CREATE CONTRACT" => Ok(Permission::CreateContract),
            "CREATE MESSAGE TYPE" => Ok(Permission::CreateMessageType),
            "ALTER ANY CONTRACT" => Ok(Permission::AlterAnyContract),
            "ALTER ANY ASSEMBLY" => Ok(Permission::AlterAnyAssembly),
            "ALTER ANY MESSAGE TYPE" => Ok(Permission::AlterAnyMessageType),
            "ALTER ANY SERVICE" => Ok(Permission::AlterAnyService),
            "CREATE ROUTE" => Ok(Permission::CreateRoute),
            "ALTER ANY ROUTE" => Ok(Permission::AlterAnyRoute),
            "CREATE REMOTE SERVICE BINDING" => Ok(Permission::CreateRemoteServiceBinding),
            "ALTER ANY REMOTE SERVICE BINDING" => Ok(Permission::AlterAnyRemoteServiceBinding),
            "CREATE ASSEMBLY" => Ok(Permission::CreateAssembly),
            "CREATE AGGREGATE" => Ok(Permission::CreateAggregate),
            "CREATE TYPE" => Ok(Permission::CreateType),
            "ENABLE LEDGER" => Ok(Permission::EnableLedger),
            "ALTER LEDGER" => Ok(Permission::AlterLedger),
            "VIEW LEDGER CONTENT" => Ok(Permission::ViewLedgerContent),
            "GENERATE LEDGER DIGEST" => Ok(Permission::GenerateLedgerDigest),
            "ALTER LEDGER CONFIGURATION" => Ok(Permission::AlterLedgerConfiguration),
            other => SERVER_PERMS
                .iter()
                .find(|(_, name, _)| *name == other)
                .map(|(p, _, _)| *p)
                .ok_or_else(|| CasError::Invalid(format!("unknown permission: '{}'", s))),
        }
    }
}

/// Estado de uma entrada de permissão. A 0.2.3 recusa `Revoke` ao ler o arquivo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PermissionState {
    Grant,
    Deny,
    GrantWithGrantOption,
    Revoke,
}

impl PermissionState {
    fn is_grant(self) -> bool {
        matches!(self, Self::Grant | Self::GrantWithGrantOption)
    }
}

/// Authenticated session returned on successful login.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthSession {
    pub login_name: String,
    pub principal_id: i32,
    pub default_database: String,
    pub server_roles: Vec<String>,
    pub is_sysadmin: bool,
    pub authenticated_at: DateTime<Utc>,
}

/// Safe public view of a server login (excludes password hash).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginInfo {
    pub principal_id: i32,
    pub name: String,
    pub default_database: String,
    pub is_disabled: bool,
    pub check_policy: bool,
    pub failed_attempts: u32,
    pub locked_until: Option<DateTime<Utc>>,
    pub server_roles: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
    /// SEC: CHECK_EXPIRATION / MUST_CHANGE e SID binario do login.
    pub check_expiration: bool,
    pub must_change: bool,
    pub sid: Vec<u8>,
    pub windows_login: bool,
    #[serde(default)]
    pub entra_login: bool,
}

/// Row model for `sys.server_principals`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerPrincipalRow {
    pub name: String,
    pub principal_id: i32,
    pub principal_type: String,
    pub type_desc: String,
    pub is_disabled: bool,
    pub create_date: DateTime<Utc>,
    pub modify_date: DateTime<Utc>,
    pub default_database_name: Option<String>,
    pub is_fixed_role: bool,
}

/// Row model for `sys.database_principals`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabasePrincipalRow {
    pub name: String,
    pub principal_id: i32,
    pub principal_type: String,
    pub type_desc: String,
    pub default_schema_name: Option<String>,
    pub create_date: DateTime<Utc>,
    pub modify_date: DateTime<Utc>,
    pub owning_principal_id: Option<i32>,
    pub is_fixed_role: bool,
}

/// Security audit events persisted as append-only JSONL in `<data_dir>/security_audit.log`.
/// Structurally excludes passwords and secret hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type")]
pub enum AuditEvent {
    LoginSuccess {
        timestamp: DateTime<Utc>,
        login_name: String,
        principal_id: i32,
    },
    LoginFailure {
        timestamp: DateTime<Utc>,
        login_name: String,
        reason: String,
    },
    PermissionChange {
        timestamp: DateTime<Utc>,
        database: String,
        grantee: String,
        object: Option<String>,
        permission: Permission,
        action: String,
    },
    LoginChange {
        timestamp: DateTime<Utc>,
        login_name: String,
        action: String,
    },
    AdminAction {
        timestamp: DateTime<Utc>,
        actor: String,
        action: String,
        target: Option<String>,
        database: Option<String>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
struct LoginRecord {
    principal_id: i32,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password_hash: Option<PasswordHash>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    windows_login: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entra: Option<EntraIdentity>,
    default_database: String,
    is_disabled: bool,
    check_policy: bool,
    failed_attempts: u32,
    locked_until: Option<DateTime<Utc>>,
    server_roles: BTreeSet<String>,
    created_at: DateTime<Utc>,
    modified_at: DateTime<Utc>,
    #[serde(default)]
    check_expiration: bool,
    #[serde(default)]
    must_change: bool,
    #[serde(default)]
    sid_hex: String,
}

/// SEC: SID de login — `sa` = 0x01; demais = 16 bytes estaveis derivados do nome (guardados no registro).
fn derive_sid(name_key: &str) -> Vec<u8> {
    if name_key == "sa" {
        return vec![0x01];
    }
    use sha2::Digest;
    let mut h = Sha256::new();
    h.update(b"cassql-login-sid:");
    h.update(name_key.as_bytes());
    h.finalize()[..16].to_vec()
}

impl LoginRecord {
    fn windows_sid_hex(&self) -> &str {
        if self.windows_login { &self.sid_hex } else { "" }
    }

    fn sid(&self) -> Vec<u8> {
        if let Ok(b) = hex::decode(&self.sid_hex) {
            if !b.is_empty() {
                return b;
            }
        }
        derive_sid(&normalize_ident(&self.name))
    }

    fn to_info(&self) -> LoginInfo {
        LoginInfo {
            check_expiration: self.check_expiration,
            must_change: self.must_change,
            sid: self.sid(),
            windows_login: self.windows_login,
            entra_login: self.entra.is_some(),
            principal_id: self.principal_id,
            name: self.name.clone(),
            default_database: self.default_database.clone(),
            is_disabled: self.is_disabled,
            check_policy: self.check_policy,
            failed_attempts: self.failed_attempts,
            locked_until: self.locked_until,
            server_roles: self.server_roles.iter().cloned().collect(),
            created_at: self.created_at,
            modified_at: self.modified_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerRoleRecord {
    principal_id: i32,
    name: String,
    is_fixed_role: bool,
    #[serde(default = "default_owner")]
    owner_login: String,
    created_at: DateTime<Utc>,
    modified_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DatabaseUserRecord {
    principal_id: i32,
    name: String,
    login_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    windows_sid_hex: String,
    default_schema: String,
    created_at: DateTime<Utc>,
    modified_at: DateTime<Utc>,
}

impl DatabaseUserRecord {
    fn matches_login(&self, key: &str, login: Option<&LoginRecord>) -> bool {
        if self.windows_sid_hex.is_empty() {
            !key.is_empty() && self.login_name == key && !login.is_some_and(|l| l.windows_login)
        } else {
            login.is_some_and(|l| l.windows_login && l.sid_hex == self.windows_sid_hex)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DatabaseRoleRecord {
    principal_id: i32,
    name: String,
    is_fixed_role: bool,
    owning_principal_id: i32,
    /// Normalized member names (users or nested database roles).
    members: BTreeSet<String>,
    created_at: DateTime<Utc>,
    modified_at: DateTime<Utc>,
}

/// SEC: classe do securavel de uma permissao (valores de `sys.database_permissions.class`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum PermClass {
    #[default]
    Database,
    Object,
    Schema,
    User,
    Role,
    /// Serviço do Service Broker; o nome diferencia maiúsculas.
    Service,
    Assembly,
    Contract,
    MessageType,
    Type,
}

impl PermClass {
    pub fn code(self) -> u8 {
        match self {
            PermClass::Database => 0,
            PermClass::Object => 1,
            PermClass::Schema => 3,
            PermClass::User | PermClass::Role => 4,
            PermClass::Assembly => 5,
            PermClass::MessageType => 15,
            PermClass::Contract => 16,
            PermClass::Type => 6,
            PermClass::Service => 17,
        }
    }
    pub fn desc(self) -> &'static str {
        match self {
            PermClass::Database => "DATABASE",
            PermClass::Object => "OBJECT_OR_COLUMN",
            PermClass::Schema => "SCHEMA",
            PermClass::User | PermClass::Role => "DATABASE_PRINCIPAL",
            PermClass::Assembly => "ASSEMBLY",
            PermClass::MessageType => "MESSAGE_TYPE",
            PermClass::Contract => "SERVICE_CONTRACT",
            PermClass::Type => "TYPE",
            PermClass::Service => "SERVICE",
        }
    }

    pub fn securable_prefix(self) -> Option<&'static str> {
        match self {
            Self::Assembly => Some("ASSEMBLY"),
            Self::Service => Some("SERVICE"),
            Self::Contract => Some("CONTRACT"),
            Self::MessageType => Some("MESSAGE TYPE"),
            Self::Type => Some("TYPE"),
            _ => None,
        }
    }

    /// O tipo herda as permissões do schema dele.
    fn in_schema_of(self, schema: Option<&str>, object: &str) -> bool {
        self == Self::Type && object.split_once('.').zip(schema).is_some_and(|((of, _), schema)| of.eq_ignore_ascii_case(schema))
    }

    fn parent_permission(self, permission: Permission) -> Permission {
        match (self, permission) {
            (Self::Assembly, Permission::Alter) => Permission::AlterAnyAssembly,
            (Self::Contract, Permission::Alter) => Permission::AlterAnyContract,
            (Self::MessageType, Permission::Alter) => Permission::AlterAnyMessageType,
            (Self::Service, Permission::Alter) => Permission::AlterAnyService,
            (Self::Contract | Self::MessageType | Self::Service | Self::Type, Permission::TakeOwnership) => Permission::Control,
            _ => permission,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PermissionEntry {
    grantee: String,
    object: Option<String>,
    permission: Permission,
    state: PermissionState,
    #[serde(default)]
    class: PermClass,
    /// SEC: colunas (GRANT SELECT (a,b) ON t); vazio = objeto inteiro. Normalizadas em minusculas.
    #[serde(default)]
    columns: Vec<String>,
    /// SEC: entrada por coluna (mesmo que as colunas tenham sido todas revogadas depois).
    #[serde(default)]
    col_scoped: bool,
    /// SEC: quem concedeu (vazio = dono atual do securável).
    #[serde(default)]
    grantor: String,
}

/// SEC: permissao de escopo de servidor (GRANT CREATE ANY DATABASE TO login ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerPermissionEntry {
    grantee: String,
    permission: Permission,
    state: PermissionState,
    #[serde(default)]
    grantor: String,
    /// SEC: alvo da permissao (ex.: IMPERSONATE ON LOGIN::x).
    #[serde(default)]
    object: Option<String>,
}

impl ServerPermissionEntry {
    fn granting_principal(&self) -> &str {
        if self.grantor.is_empty() { "sa" } else { &self.grantor }
    }
}

fn default_owner() -> String {
    "sa".to_string()
}

/// De onde veio a segurança do banco renomeado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityRename {
    /// Do nome atual.
    Moved,
    /// Do nome novo: o atual não tinha nenhuma.
    Adopted,
    /// Do nome novo, comprovadamente do próprio banco. A do nome atual continua lá.
    Original,
}

/// O que o RESTORE faz com as permissões de um nome.
pub enum PermissionFate {
    /// São do objeto que agora tem este nome, em geral o mesmo.
    Belongs(String),
    /// O nome tem um objeto, sem prova de que é o mesmo: o GRANT sai e o DENY fica.
    Doubt,
    /// O nome voltou para um objeto que traz as próprias permissões.
    Discard,
    /// Não há objeto com o nome: a sobra fica até alguém criar outro.
    Keep,
}

impl PermissionEntry {
    fn granting_principal<'a>(&'a self, owner: &'a str) -> &'a str {
        if self.grantor.is_empty() { owner } else { &self.grantor }
    }

    fn source(&self) -> (&str, &str, Permission) {
        (&self.grantee, &self.grantor, self.permission)
    }

    fn covers_option(&self, class: PermClass, object: &Option<String>, permission: Permission, columns: &[String]) -> bool {
        self.state == PermissionState::GrantWithGrantOption
            && ((self.class == class && (self.object == *object || (class == PermClass::Object && object_matches(&self.object, object)))
                && self.permission.covers(permission))
                || ((self.class == PermClass::Database && class.securable_prefix().is_some()
                    || self.class == PermClass::Schema && object.as_deref().is_some_and(|o| class.in_schema_of(self.object.as_deref(), o)))
                    && self.permission.covers(class.parent_permission(permission))))
            && (!self.col_scoped || (!columns.is_empty() && columns.iter().all(|col| self.columns.iter().any(|c| c.eq_ignore_ascii_case(col)))))
    }

    /// Comando que refaz a permissão.
    fn grant_statement(&self) -> String {
        let quote = |name: &str| format!("[{}]", name.replace(']', "]]"));
        let object = self.object.as_deref().unwrap_or_default();
        let on = match (self.class, object.split_once('.')) {
            (PermClass::Object, Some((schema, name))) => format!("{}.{}", quote(schema), quote(name)),
            (PermClass::Schema, _) => format!("SCHEMA::{}", quote(object)),
            (PermClass::Type, Some((schema, name))) => format!("TYPE::{}.{}", quote(schema), quote(name)),
            (class, _) if class.securable_prefix().is_some() => format!("{}::{}", class.securable_prefix().unwrap(), quote(object)),
            _ => quote(object),
        };
        let columns: Vec<String> = self.columns.iter().map(|c| quote(c)).collect();
        let columns = if columns.is_empty() { String::new() } else { format!(" ({})", columns.join(", ")) };
        let option = if self.state == PermissionState::GrantWithGrantOption { " WITH GRANT OPTION" } else { "" };
        format!("GRANT {}{columns} ON {on} TO {}{option}", self.permission, quote(&self.grantee))
    }

    fn is_on(&self, class: PermClass, object: &str) -> bool {
        self.class == class && match class {
            PermClass::Database => self.object.is_none(),
            PermClass::Schema | PermClass::User | PermClass::Role => self.object.as_deref().is_some_and(|entry| entry.eq_ignore_ascii_case(object)),
            _ => self.object.as_deref().is_some_and(|entry| match class {
                class if class.securable_prefix().is_some() => securable_matches(class, entry, object),
                _ => object_matches(&self.object, &Some(object.to_ascii_lowercase())),
            }),
        }
    }
}

fn securable_matches(class: PermClass, entry: &str, object: &str) -> bool {
    if class == PermClass::Service { entry == object } else { entry.eq_ignore_ascii_case(object) }
}

#[derive(Serialize, Deserialize)]
struct PermissionImage {
    db: String,
    class: PermClass,
    object: String,
    entries: Vec<PermissionEntry>,
    #[serde(default)]
    ids: Option<BTreeMap<String, i32>>,
}

#[derive(Serialize, Deserialize)]
struct PrincipalImage {
    db: String,
    users: BTreeMap<String, DatabaseUserRecord>,
    roles: BTreeMap<String, DatabaseRoleRecord>,
    logins: BTreeMap<String, i32>,
}

/// Logins, papéis e permissões de servidor. Os nomes dos campos não se repetem nas outras imagens.
#[derive(Serialize, Deserialize)]
struct ServerImage {
    /// Banco cujo dono o comando troca.
    db: Option<String>,
    server_logins: BTreeMap<String, LoginRecord>,
    server_roles: BTreeMap<String, ServerRoleRecord>,
    server_permissions: Vec<ServerPermissionEntry>,
    /// ID do login dono do banco em `db`.
    owner: Option<i32>,
    /// Banco, ID do usuário, ID do login e SID: DROP LOGIN desfaz o vínculo.
    links: Vec<(String, i32, i32, String)>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SecurityImage {
    Permissions(PermissionImage),
    Principals(PrincipalImage),
    Server(ServerImage),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DatabaseSecurity {
    next_principal_id: i32,
    users: BTreeMap<String, DatabaseUserRecord>,
    roles: BTreeMap<String, DatabaseRoleRecord>,
    permissions: Vec<PermissionEntry>,
    /// SEC: login dono do banco (mapeado para `dbo`); `sa` por padrao.
    #[serde(default = "default_owner")]
    owner_login: String,
    /// SEC: TDE ligado (ALTER DATABASE SET ENCRYPTION ON) e quando mudou.
    #[serde(default)]
    encrypted: bool,
    #[serde(default)]
    encryption_changed: Option<DateTime<Utc>>,
}

impl DatabaseSecurity {
    fn new_bootstrapped(now: DateTime<Utc>) -> Self {
        let mut roles = BTreeMap::new();
        for &(role_name, role_id) in BUILTIN_DATABASE_ROLES {
            roles.insert(
                role_name.to_string(),
                DatabaseRoleRecord {
                    principal_id: role_id,
                    name: role_name.to_string(),
                    is_fixed_role: true,
                    owning_principal_id: 1,
                    members: BTreeSet::new(),
                    created_at: now,
                    modified_at: now,
                },
            );
        }

        let mut users = BTreeMap::new();
        users.insert(
            "dbo".to_string(),
            DatabaseUserRecord {
                principal_id: 1,
                name: "dbo".to_string(),
                login_name: "sa".to_string(),
                windows_sid_hex: String::new(),
                default_schema: "dbo".to_string(),
                created_at: now,
                modified_at: now,
            },
        );
        if let Some(db_owner) = roles.get_mut("db_owner") {
            db_owner.members.insert("dbo".to_string());
        }

        Self {
            next_principal_id: 5,
            users,
            roles,
            permissions: Vec::new(),
            owner_login: "sa".to_string(),
            encrypted: false,
            encryption_changed: None,
        }
    }

    fn ensure_builtin_roles(&mut self, now: DateTime<Utc>) {
        for &(role_name, role_id) in BUILTIN_DATABASE_ROLES {
            self.roles
                .entry(role_name.to_string())
                .or_insert_with(|| DatabaseRoleRecord {
                    principal_id: role_id,
                    name: role_name.to_string(),
                    is_fixed_role: true,
                    owning_principal_id: 1,
                    members: BTreeSet::new(),
                    created_at: now,
                    modified_at: now,
                });
        }
    }

    /// Resolve the transitive set of principals (the user, `"public"`, and all directly/indirectly inherited roles).
    fn effective_principals(&self, user_key: &str) -> BTreeSet<String> {
        self.role_closure(&[user_key, "public"])
    }

    fn role_closure(&self, roots: &[&str]) -> BTreeSet<String> {
        let mut visited: BTreeSet<_> = roots.iter().map(|root| (*root).to_string()).collect();
        let mut queue: VecDeque<_> = visited.iter().cloned().collect();

        while let Some(member) = queue.pop_front() {
            for (role_key, role) in &self.roles {
                if role.members.contains(&member) && visited.insert(role_key.clone()) {
                    queue.push_back(role_key.clone());
                }
            }
        }
        visited
    }

    fn has_principal(&self, key: &str) -> bool {
        self.principal_id(key).is_some()
    }

    fn principal_id(&self, key: &str) -> Option<i32> {
        self.users.get(key).map(|u| u.principal_id).or_else(|| self.roles.get(key).map(|r| r.principal_id))
    }

    fn principal_name(&self, id: i32) -> Option<&str> {
        self.users.iter().find(|(_, p)| p.principal_id == id).map(|(name, _)| name.as_str())
            .or_else(|| self.roles.iter().find(|(_, p)| p.principal_id == id).map(|(name, _)| name.as_str()))
    }

    fn option_covers(&self, p: &PermissionEntry, spec: &PermSpec) -> bool {
        p.covers_option(spec.class, &spec.object, spec.permission, &spec.columns)
            && !self.option_revoked(p, &spec.columns)
    }

    fn option_revoked(&self, p: &PermissionEntry, columns: &[String]) -> bool {
        !p.col_scoped && self.permissions.iter().any(|r| r.state == PermissionState::Revoke
            && r.class == p.class && r.object == p.object && r.source() == p.source()
            && (columns.is_empty() || r.columns.iter().any(|col| columns.iter().any(|c| c.eq_ignore_ascii_case(col)))))
    }

    fn check_grantor_drop(&self, principal: &str) -> CasResult<()> {
        if !legacy_023::ativo() && self.permissions.iter().any(|p| p.grantor == principal) {
            return Err(sql_err(15284, "The database principal has granted or denied permissions to objects in the database and cannot be dropped."));
        }
        Ok(())
    }

    fn principal_permissions<'a>(&'a self, class: PermClass, principal: &'a str) -> impl Iterator<Item = &'a PermissionEntry> {
        self.permissions.iter().filter(move |p| p.grantee == principal || p.is_on(class, principal))
    }

    fn check_drop_targets(&self, class: PermClass, principal: &str, targets: Option<&[(PermClass, String)]>) -> CasResult<()> {
        // Pode chegar um GRANT em outro objeto enquanto a sessão espera as travas dos anteriores.
        if targets.is_some_and(|targets| self.principal_permissions(class, principal).any(|p|
            !targets.iter().any(|(class, name)| p.is_on(*class, name)))) {
            return Err(sql_err(1222, "As permissões do principal mudaram durante o DROP. Repita o comando."));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AuthState {
    version: u32,
    // A 0.2.3 descarta a marca se regravar o arquivo. A marca anterior também exige nova normalização.
    #[serde(default, rename = "owner_grantors_normalized", skip_serializing_if = "std::ops::Not::not")]
    grantors_normalized: bool,
    next_server_principal_id: i32,
    policy: PasswordPolicy,
    logins: BTreeMap<String, LoginRecord>,
    server_roles: BTreeMap<String, ServerRoleRecord>,
    databases: BTreeMap<String, DatabaseSecurity>,
    /// SEC: GRANT/DENY de escopo de servidor.
    #[serde(default)]
    server_permissions: Vec<ServerPermissionEntry>,
    /// Eventos gravados junto da política e ainda não retirados depois da exportação (ver `audit`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_audit: Vec<audit::PendingAudit>,
}

impl AuthState {
    fn check_server_grantor_drop(&self, key: &str, name: &str) -> CasResult<()> {
        if self.server_permissions.iter().any(|p| p.granting_principal() == key) {
            return Err(sql_err(15173, format!("Server principal '{name}' has granted one or more permission(s). Revoke the permission(s) before dropping the server principal.")));
        }
        Ok(())
    }

    fn normalize_legacy_grantors(&mut self) {
        if self.grantors_normalized { return; }
        for db in self.databases.values_mut() {
            let mut options: BTreeMap<String, Vec<PermissionEntry>> = BTreeMap::new();
            for p in db.permissions.iter().filter(|p| p.state == PermissionState::GrantWithGrantOption) {
                options.entry(p.grantee.clone()).or_default().push(p.clone());
            }
            for p in &mut db.permissions {
                if !options.get(&p.grantor).into_iter().flatten().any(|option| {
                    option.covers_option(p.class, &p.object, p.permission, &p.columns)
                }) {
                    p.grantor.clear();
                }
            }
        }
        let options: BTreeSet<_> = self.server_permissions.iter().filter(|p| p.state == PermissionState::GrantWithGrantOption)
            .map(|p| (p.grantee.clone(), p.permission, p.object.clone())).collect();
        for p in &mut self.server_permissions {
            if p.grantor != "sa" && !options.contains(&(p.grantor.clone(), p.permission, p.object.clone())) {
                p.grantor = "sa".into();
            }
        }
        self.grantors_normalized = true;
    }

    fn bootstrap(sa_password: &str) -> Self {
        let now = det::now_utc();
        let mut server_roles = BTreeMap::new();
        for &(role_name, role_id) in BUILTIN_SERVER_ROLES {
            server_roles.insert(
                role_name.to_string(),
                ServerRoleRecord {
                    principal_id: role_id,
                    name: role_name.to_string(),
                    is_fixed_role: true,
                    owner_login: "sa".to_string(),
                    created_at: now,
                    modified_at: now,
                },
            );
        }

        let mut sa_roles = BTreeSet::new();
        sa_roles.insert("sysadmin".to_string());
        sa_roles.insert("public".to_string());

        let mut logins = BTreeMap::new();
        logins.insert(
            "sa".to_string(),
            LoginRecord {
                principal_id: 1,
                name: "sa".to_string(),
                password_hash: Some(PasswordHash::from_password(sa_password)),
                windows_login: false,
                entra: None,
                default_database: "master".to_string(),
                is_disabled: false,
                check_policy: false,
                failed_attempts: 0,
                locked_until: None,
                server_roles: sa_roles,
                created_at: now,
                modified_at: now,
                check_expiration: false,
                must_change: false,
                sid_hex: "01".to_string(),
            },
        );

        let mut databases = BTreeMap::new();
        databases.insert("master".to_string(), DatabaseSecurity::new_bootstrapped(now));

        Self {
            version: 1,
            grantors_normalized: true,
            next_server_principal_id: 256,
            policy: PasswordPolicy::default(),
            logins,
            server_roles,
            databases,
            server_permissions: Vec::new(),
            pending_audit: Vec::new(),
        }
    }
}

/// Resumo do que decide permissão em cada banco; a chave vazia é o servidor.
pub type PermissionVersions = Arc<BTreeMap<String, u64>>;

/// Persistent SQL Server-compatible Authentication, Authorization, and Audit Manager.
pub struct AuthManager {
    data_dir: PathBuf,
    security_path: PathBuf,
    audit_path: PathBuf,
    state: RwLock<AuthState>,
    /// SEC: contexto de seguranca por sessao (pilha de EXECUTE AS). Chave = spid.
    sessions: Mutex<HashMap<u16, SessionSec>>,
    /// Falhas do logon Raft por login, só neste nó: o estado replicado não muda.
    cluster_failures: Mutex<HashMap<String, (u32, std::time::Instant)>>,
    versions: RwLock<PermissionVersions>,
    /// Estado em vigor para onde uma gravação recusada volta: o do disco, mais as tentativas de senha ainda
    /// não gravadas, que não podem se perder.
    saved: Mutex<AuthState>,
    audit: audit::AuditExport,
}

/// SEC: um nivel de `EXECUTE AS` (a pilha permite REVERT).
#[derive(Debug, Clone)]
struct ExecCtx {
    saved_login: String,
    saved_user: Option<(String, String)>,
    no_revert: bool,
}

#[derive(Debug, Clone, Default)]
struct SessionSec {
    stack: Vec<ExecCtx>,
    /// Os níveis abaixo deste são de quem chamou o módulo em execução: o REVERT de dentro não os alcança.
    floor: usize,
    /// Usuario de banco impersonado (EXECUTE AS USER) e o banco dele — desliga o bypass de sysadmin.
    as_user: Option<(String, String)>,
    /// Login original da conexao (ORIGINAL_LOGIN()).
    original_login: Option<String>,
}

impl SessionSec {
    fn push(&mut self, caller: &Caller, as_user: Option<(String, String)>, no_revert: bool) {
        self.original_login.get_or_insert_with(|| caller.login.clone());
        let saved_user = std::mem::replace(&mut self.as_user, as_user);
        self.stack.push(ExecCtx { saved_login: caller.login.clone(), saved_user, no_revert });
    }

    /// Volta um nível e devolve o login dele.
    fn pop(&mut self) -> Option<String> {
        let ctx = self.stack.pop()?;
        self.as_user = ctx.saved_user;
        if self.stack.is_empty() {
            self.original_login = None;
        }
        Some(ctx.saved_login)
    }
}

impl fmt::Debug for AuthManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthManager")
            .field("data_dir", &self.data_dir)
            .field("security_path", &self.security_path)
            .field("audit_path", &self.audit_path)
            .finish()
    }
}

impl AuthManager {
    /// Open or bootstrap `AuthManager` in `data_dir`.
    /// Uses `CASSQL_SA_PASSWORD` env var on first bootstrap when present.
    pub fn open(data_dir: impl AsRef<Path>) -> CasResult<Self> {
        Self::open_with_sa_password(data_dir, None)
    }

    /// Open or bootstrap `AuthManager` from a `ServerConfig`.
    pub fn from_config(config: &ServerConfig) -> CasResult<Self> {
        Self::open_with_sa_password(&config.data_dir, None)
    }

    /// Open or bootstrap `AuthManager` from a `ServerConfig` with an optional explicit initial `sa` password.
    pub fn from_config_with_sa_password(
        config: &ServerConfig,
        sa_password: Option<&str>,
    ) -> CasResult<Self> {
        Self::open_with_sa_password(&config.data_dir, sa_password)
    }

    /// Open or bootstrap `AuthManager` with an optional explicit initial `sa` password.
    /// Precedence on first bootstrap: explicit `sa_password` -> `CASSQL_SA_PASSWORD` env -> default bootstrap password.
    pub fn open_with_sa_password(
        data_dir: impl AsRef<Path>,
        sa_password: Option<&str>,
    ) -> CasResult<Self> {
        Self::open_inner(data_dir.as_ref(), sa_password, true)
    }

    /// Mantém os concedentes originais para que o replay do formato antigo não mude de resultado.
    pub fn open_for_raft(data_dir: impl AsRef<Path>) -> CasResult<Self> {
        Self::open_inner(data_dir.as_ref(), None, false)
    }

    fn open_inner(data_dir: &Path, sa_password: Option<&str>, normalize_grantors: bool) -> CasResult<Self> {
        let data_dir = data_dir.to_path_buf();
        fs::create_dir_all(&data_dir)?;
        let security_path = data_dir.join(SECURITY_FILE_NAME);
        let audit_path = data_dir.join(AUDIT_LOG_FILE_NAME);

        let (state, bootstrapped) = if security_path.try_exists()? {
            let content = fs::read_to_string(&security_path)?;
            let mut loaded: AuthState = serde_json::from_str(&content)?;
            if normalize_grantors { loaded.normalize_legacy_grantors(); }
            let now = det::now_utc();
            for &(role_name, role_id) in BUILTIN_SERVER_ROLES {
                loaded
                    .server_roles
                    .entry(role_name.to_string())
                    .or_insert_with(|| ServerRoleRecord {
                        principal_id: role_id,
                        name: role_name.to_string(),
                        is_fixed_role: true,
                        owner_login: "sa".to_string(),
                        created_at: now,
                        modified_at: now,
                    });
            }
            // SEC: ids dos papeis fixos seguem os do SQL Server (dados antigos tinham dbcreator=5).
            for &(role_name, role_id) in BUILTIN_SERVER_ROLES {
                if let Some(r) = loaded.server_roles.get_mut(role_name) {
                    r.principal_id = role_id;
                }
            }
            for db_sec in loaded.databases.values_mut() {
                db_sec.ensure_builtin_roles(now);
                for &(role_name, role_id) in BUILTIN_DATABASE_ROLES {
                    if let Some(r) = db_sec.roles.get_mut(role_name) {
                        r.principal_id = role_id;
                    }
                }
            }
            (loaded, false)
        } else {
            let env_pw = std::env::var(ENV_SA_PASSWORD).ok();
            let initial_pw = sa_password
                .filter(|s| !s.is_empty())
                .or_else(|| env_pw.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or(DEFAULT_BOOTSTRAP_SA_PASSWORD);
            (AuthState::bootstrap(initial_pw), true)
        };

        let mgr = Self {
            data_dir,
            security_path,
            audit_path,
            state: RwLock::new(state.clone()),
            sessions: Mutex::new(HashMap::new()),
            cluster_failures: Mutex::default(),
            versions: RwLock::default(),
            saved: Mutex::new(state.clone()),
            audit: Default::default(),
        };
        mgr.note_permissions(&*mgr.rd()?);

        if bootstrapped {
            let mut guard = mgr
                .state
                .write()
                .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;
            mgr.persist_state_locked(&mut guard)?;
            drop(guard);
            mgr.append_audit(&AuditEvent::AdminAction {
                timestamp: det::now_utc(),
                actor: "system".to_string(),
                action: "BOOTSTRAP_SECURITY".to_string(),
                target: Some("sa".to_string()),
                database: Some("master".to_string()),
            })?;
        }
        // Pendentes de uma execução anterior.
        mgr.export_pending();
        // Inclui arquivos gravados por versões que não restringiam a DACL no Windows.
        for path in [&mgr.security_path, &mgr.audit_path] {
            if path.exists() { cassql_core::private_fs::protect(path); }
        }

        Ok(mgr)
    }

    /// Return the path to the persisted `security.json` file.
    pub fn security_file_path(&self) -> &Path {
        &self.security_path
    }

    /// Return the path to the append-only `security_audit.log` file.
    pub fn audit_log_path(&self) -> &Path {
        &self.audit_path
    }

    /// Generate a cryptographically random strong password for `sa`
    /// that satisfies `PasswordPolicy`.
    pub fn generate_random_sa_password() -> String {
        generate_random_sa_password()
    }

    /// Returns `true` if the built-in `sa` login currently uses the default bootstrap password.
    pub fn is_using_default_sa_password(&self) -> bool {
        self.rd().is_ok_and(|g| {
            g.logins
                .get("sa")
                .and_then(|l| l.password_hash.as_ref())
                .is_some_and(|hash| hash.verify(DEFAULT_BOOTSTRAP_SA_PASSWORD))
        })
    }

    /// Get the current password/lockout policy.
    pub fn password_policy(&self) -> CasResult<PasswordPolicy> {
        let guard = self
            .state
            .read()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;
        Ok(guard.policy.clone())
    }

    /// Update the password/lockout policy and persist it.
    pub fn set_password_policy(&self, policy: PasswordPolicy) -> CasResult<()> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;
        guard.policy = policy;
        self.persist_state_locked(&mut guard)?;
        drop(guard);
        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "UPDATE_PASSWORD_POLICY".to_string(),
            target: None,
            database: None,
        })
    }

    /// Create a new SQL login using the manager's default `enforce_policy` setting.
    pub fn create_login(
        &self,
        name: &str,
        password: &str,
        default_db: Option<&str>,
    ) -> CasResult<i32> {
        let enforce = self
            .state
            .read()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?
            .policy
            .enforce_policy;
        self.create_login_with_options(name, password, default_db, enforce)
    }

    /// Create a new SQL login with explicit `check_policy` control (`CHECK_POLICY = ON/OFF`).
    pub fn create_login_with_options(
        &self,
        name: &str,
        password: &str,
        default_db: Option<&str>,
        check_policy: bool,
    ) -> CasResult<i32> {
        self.create_login_record(name, Some(password), None, None, default_db, (check_policy, false, false))
    }

    #[cfg(windows)]
    pub fn create_windows_login(&self, name: &str, default_db: Option<&str>) -> CasResult<i32> {
        use std::ptr::null;
        use windows_sys::Win32::{Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER}, Security::{LookupAccountNameW, SidTypeUser}};

        let name = name.trim();
        let not_found = || sql_err(15401, "Conta individual do Windows não encontrada. Use DOMÍNIO\\usuário.");
        if !name.split_once('\\').is_some_and(|(domain, user)| !domain.is_empty() && !user.is_empty() && !user.contains('\\'))
            || name.contains('\0')
        {
            return Err(not_found());
        }
        let account: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let (mut sid_len, mut domain_len, mut kind) = (0, 0, 0);
        unsafe {
            LookupAccountNameW(null(), account.as_ptr(), std::ptr::null_mut(), &mut sid_len,
                std::ptr::null_mut(), &mut domain_len, &mut kind);
            if GetLastError() != ERROR_INSUFFICIENT_BUFFER || sid_len == 0 || sid_len > 68 || domain_len > 1024 {
                return Err(not_found());
            }
        }
        let mut sid = vec![0u32; (sid_len as usize).div_ceil(4)];
        let mut domain = vec![0u16; domain_len as usize];
        let found = unsafe {
            LookupAccountNameW(null(), account.as_ptr(), sid.as_mut_ptr().cast(), &mut sid_len,
                domain.as_mut_ptr(), &mut domain_len, &mut kind)
        };
        if found == 0 || kind != SidTypeUser || sid_len as usize > sid.len() * size_of::<u32>() {
            return Err(not_found());
        }
        let sid = unsafe { std::slice::from_raw_parts(sid.as_ptr().cast::<u8>(), sid_len as usize) };
        self.create_login_record(name, None, Some(sid), None, default_db, (false, false, false))
    }

    pub fn create_entra_login(&self, name: &str, identity: EntraIdentity, default_db: Option<&str>) -> CasResult<i32> {
        if det::is_active() || identity.tenant_id.is_nil() || identity.object_id.is_nil() {
            return Err(sql_err(40517, "Login Microsoft Entra exige identidade válida em modo standalone."));
        }
        self.create_login_record(name, None, None, Some(identity), default_db, (false, false, false))
    }

    fn create_login_record(
        &self,
        name: &str,
        password: Option<&str>,
        windows_sid: Option<&[u8]>,
        entra: Option<EntraIdentity>,
        default_db: Option<&str>,
        (check_policy, check_expiration, must_change): (bool, bool, bool),
    ) -> CasResult<i32> {
        let trimmed = name.trim();
        let key = normalize_ident(trimmed);
        if key.is_empty() {
            return Err(CasError::Invalid("login name cannot be empty".to_string()));
        }

        let mut state = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;
        let mut staged = entra.is_some().then(|| state.clone());
        let guard = staged.as_mut().unwrap_or(&mut state);
        if guard.logins.contains_key(&key)
            || guard.server_roles.contains_key(&key)
            || (entra.is_some() && guard.has_unbound_login_permissions(&key))
        {
            return Err(CasError::Sql {
                number: 15025,
                message: format!("The server principal '{}' already exists.", trimmed),
            });
        }

        if let Some(password) = password.filter(|_| check_policy || guard.policy.enforce_policy) {
            guard.policy.validate(password)?;
        }
        if let Some(sid) = windows_sid {
            let sid = hex::encode(sid);
            if guard.logins.values().any(|l| l.windows_login && l.sid_hex == sid) {
                return Err(sql_err(15025, "A conta do Windows já está vinculada a outro login."));
            }
        }
        if entra.is_some() && guard.logins.values().any(|login| login.entra == entra) {
            return Err(sql_err(15025, "A identidade Microsoft Entra já está vinculada a outro login."));
        }

        let now = det::now_utc();
        let principal_id = guard.next_server_principal_id;
        guard.next_server_principal_id += 1;

        let mut roles = BTreeSet::new();
        roles.insert("public".to_string());

        guard.logins.insert(
            key,
            LoginRecord {
                principal_id,
                name: trimmed.to_string(),
                password_hash: password.map(PasswordHash::from_password),
                windows_login: windows_sid.is_some(),
                entra,
                default_database: default_db
                    .map(|d| d.trim().to_string())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| "master".to_string()),
                is_disabled: false,
                check_policy,
                failed_attempts: 0,
                locked_until: None,
                server_roles: roles,
                created_at: now,
                modified_at: now,
                check_expiration,
                must_change,
                sid_hex: if let Some(identity) = entra {
                    hex::encode(identity.object_id.as_bytes())
                } else {
                    windows_sid.map(hex::encode).unwrap_or_else(|| hex::encode(derive_sid(&normalize_ident(trimmed))))
                },
            },
        );

        self.persist_state_locked(guard)?;
        if let Some(staged) = staged { *state = staged; }
        drop(state);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(),
            login_name: trimmed.to_string(),
            action: "CREATE_LOGIN".to_string(),
        })?;

        Ok(principal_id)
    }

    /// Change an existing login's password (honoring password policy if enabled).
    pub fn alter_login_password(&self, name: &str, new_password: &str) -> CasResult<()> {
        let key = normalize_ident(name);
        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let check_policy = {
            let login = guard
                .logins
                .get(&key)
                .ok_or_else(|| CasError::NotFound(format!("login '{}'", name)))?;
            if login.windows_login {
                return Err(sql_err(15151, "A senha do login Windows é administrada pelo sistema operacional."));
            }
            if login.entra.is_some() {
                return Err(sql_err(15151, "O login Microsoft Entra não usa senha SQL."));
            }
            login.check_policy || guard.policy.enforce_policy
        };

        if check_policy {
            guard.policy.validate(new_password)?;
        }

        let login_display = {
            let login = guard
                .logins
                .get_mut(&key)
                .ok_or_else(|| CasError::NotFound(format!("login '{}'", name)))?;
            login.password_hash = Some(PasswordHash::from_password(new_password));
            login.modified_at = det::now_utc();
            login.name.clone()
        };

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(),
            login_name: login_display,
            action: "ALTER_LOGIN_PASSWORD".to_string(),
        })
    }

    /// Enable or disable an existing login.
    pub fn set_login_disabled(&self, name: &str, disabled: bool) -> CasResult<()> {
        let key = normalize_ident(name);
        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let login = guard
            .logins
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", name)))?;
        login.is_disabled = disabled;
        login.modified_at = det::now_utc();
        let login_display = login.name.clone();

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(),
            login_name: login_display,
            action: if disabled {
                "DISABLE_LOGIN".to_string()
            } else {
                "ENABLE_LOGIN".to_string()
            },
        })
    }

    /// Unlock a locked-out login and reset its failed-attempt counter.
    pub fn unlock_login(&self, name: &str) -> CasResult<()> {
        let key = normalize_ident(name);
        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let login = guard
            .logins
            .get_mut(&key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", name)))?;
        login.failed_attempts = 0;
        login.locked_until = None;
        login.modified_at = det::now_utc();
        let login_display = login.name.clone();

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(),
            login_name: login_display,
            action: "UNLOCK_LOGIN".to_string(),
        })
    }

    /// Drop an existing login (cannot drop built-in `sa`).
    pub fn drop_login(&self, name: &str) -> CasResult<()> {
        let key = normalize_ident(name);
        if key == "sa" {
            return Err(CasError::Permission(
                "Cannot drop the built-in 'sa' login.".to_string(),
            ));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        if guard.logins.get(&key).is_some_and(|login| login.entra.is_some()) {
            return Err(sql_err(15151, "Use DROP LOGIN para remover o vínculo Microsoft Entra."));
        }
        if guard.logins.get(&key).is_some_and(|login| login.windows_login)
            && guard.databases.values().any(|db| normalize_ident(&db.owner_login) == key)
        {
            return Err(sql_err(15174, "Transfira a propriedade dos bancos antes de remover o login Windows."));
        }
        guard.check_server_grantor_drop(&key, name)?;
        let removed = guard
            .logins
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", name)))?;

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(),
            login_name: removed.name,
            action: "DROP_LOGIN".to_string(),
        })
    }

    /// Create a user-defined server role (`CREATE SERVER ROLE ... [AUTHORIZATION ...]`).
    pub fn create_server_role(
        &self,
        role_name: &str,
        authorization: Option<&str>,
    ) -> CasResult<i32> {
        let trimmed = role_name.trim();
        let role_key = normalize_ident(trimmed);
        if role_key.is_empty() {
            return Err(CasError::Invalid("server role name cannot be empty".to_string()));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        if guard.server_roles.contains_key(&role_key) || guard.logins.contains_key(&role_key) {
            return Err(sql_err(
                15025,
                format!("The server principal '{}' already exists.", trimmed),
            ));
        }

        let owner_login = match authorization.map(str::trim).filter(|s| !s.is_empty()) {
            Some(auth) => {
                let auth_key = normalize_ident(auth);
                if let Some(l) = guard.logins.get(&auth_key) {
                    l.name.clone()
                } else if let Some(r) = guard.server_roles.get(&auth_key) {
                    r.name.clone()
                } else {
                    return Err(sql_err(
                        15151,
                        format!(
                            "Cannot find the server principal '{}', because it does not exist or you do not have permission.",
                            auth
                        ),
                    ));
                }
            }
            None => "sa".to_string(),
        };

        let now = det::now_utc();
        let principal_id = guard.next_server_principal_id;
        guard.next_server_principal_id += 1;

        guard.server_roles.insert(
            role_key,
            ServerRoleRecord {
                principal_id,
                name: trimmed.to_string(),
                is_fixed_role: false,
                owner_login,
                created_at: now,
                modified_at: now,
            },
        );

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "CREATE_SERVER_ROLE".to_string(),
            target: Some(trimmed.to_string()),
            database: None,
        })?;

        Ok(principal_id)
    }

    /// Drop a user-defined server role (`DROP SERVER ROLE ...`).
    /// Cannot drop fixed server roles (15150) or roles that still have members (15144).
    pub fn drop_server_role(&self, role_name: &str) -> CasResult<()> {
        let role_key = normalize_ident(role_name);
        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let Some(role) = guard.server_roles.get(&role_key) else {
            return Err(sql_err(
                15151,
                format!(
                    "Cannot drop the server role '{}', because it does not exist or you do not have permission.",
                    role_name
                ),
            ));
        };
        if role.is_fixed_role {
            return Err(sql_err(
                15150,
                format!("Cannot drop the server role '{}'.", role_name),
            ));
        }
        if guard
            .logins
            .values()
            .any(|l| l.server_roles.contains(&role_key))
        {
            return Err(sql_err(
                15144,
                "The role has members. It must be empty before it can be dropped.",
            ));
        }
        if guard.server_roles.iter().any(|(key, role)| {
            key != &role_key && normalize_ident(&role.owner_login) == role_key
        }) {
            return Err(sql_err(15174, "Transfira a propriedade antes de remover o papel de servidor."));
        }

        guard.check_server_grantor_drop(&role_key, role_name)?;
        let removed = guard.server_roles.remove(&role_key).expect("checked above");
        guard
            .server_permissions
            .retain(|e| e.grantee != role_key && e.object.as_deref() != Some(role_key.as_str()));

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "DROP_SERVER_ROLE".to_string(),
            target: Some(removed.name),
            database: None,
        })
    }

    /// Rename a user-defined server role (`ALTER SERVER ROLE ... WITH NAME = ...`).
    pub fn rename_server_role(&self, old_name: &str, new_name: &str) -> CasResult<()> {
        let old_key = normalize_ident(old_name);
        let new_trimmed = new_name.trim();
        let new_key = normalize_ident(new_trimmed);
        if new_key.is_empty() {
            return Err(CasError::Invalid("server role name cannot be empty".to_string()));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let Some(existing) = guard.server_roles.get(&old_key) else {
            return Err(sql_err(
                15151,
                format!(
                    "Cannot alter the server role '{}', because it does not exist or you do not have permission.",
                    old_name
                ),
            ));
        };
        if existing.is_fixed_role {
            return Err(sql_err(
                15150,
                format!("Cannot alter the server role '{}'.", old_name),
            ));
        }

        if new_key != old_key {
            if guard.server_roles.contains_key(&new_key) || guard.logins.contains_key(&new_key) {
                return Err(sql_err(
                    15025,
                    format!("The server principal '{}' already exists.", new_trimmed),
                ));
            }
            if let Some(mut rec) = guard.server_roles.remove(&old_key) {
                rec.name = new_trimmed.to_string();
                rec.modified_at = det::now_utc();
                guard.server_roles.insert(new_key.clone(), rec);
            }
            for login in guard.logins.values_mut() {
                if login.server_roles.remove(&old_key) {
                    login.server_roles.insert(new_key.clone());
                }
            }
            for role in guard.server_roles.values_mut() {
                if normalize_ident(&role.owner_login) == old_key {
                    role.owner_login = new_trimmed.to_string();
                }
            }
            for perm in guard.server_permissions.iter_mut() {
                if perm.grantee == old_key {
                    perm.grantee = new_key.clone();
                }
                if perm.grantor == old_key {
                    perm.grantor = new_key.clone();
                }
                if perm.object.as_deref() == Some(old_key.as_str()) {
                    perm.object = Some(new_key.clone());
                }
            }
        }

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "RENAME_SERVER_ROLE".to_string(),
            target: Some(new_trimmed.to_string()),
            database: None,
        })
    }

    /// Returns `true` if a server role (fixed or user-defined) exists.
    pub fn server_role_exists(&self, role_name: &str) -> bool {
        self.rd()
            .is_ok_and(|g| g.server_roles.contains_key(&normalize_ident(role_name)))
    }

    /// Add a login to a server-level role (e.g. `sysadmin`, `securityadmin`, `dbcreator`, or user-defined).
    pub fn add_server_role_member(&self, role_name: &str, login_name: &str) -> CasResult<()> {
        self.change_server_role_member(None, role_name, login_name, true)
    }

    /// Remove a login from a server-level role (cannot remove `public`, nor `sysadmin` from `sa`).
    pub fn drop_server_role_member(&self, role_name: &str, login_name: &str) -> CasResult<()> {
        self.change_server_role_member(None, role_name, login_name, false)
    }

    fn change_server_role_member(&self, caller: Option<&Caller>, role_name: &str, login_name: &str, add: bool) -> CasResult<()> {
        let role_key = normalize_ident(role_name);
        let login_key = normalize_ident(login_name);
        let mut guard = self.wr()?;
        if let Some(caller) = caller {
            Self::authorize_server_role_member(&guard, caller, role_name, login_name, &role_key, &login_key, add)?;
        }
        if !add && role_key == "public" {
            return Err(CasError::Permission(
                "Cannot remove a login from the 'public' server role.".to_string(),
            ));
        }
        if !add && login_key == "sa" && role_key == "sysadmin" {
            return Err(CasError::Permission(
                "Cannot remove 'sa' from the 'sysadmin' server role.".to_string(),
            ));
        }

        if !guard.server_roles.contains_key(&role_key) {
            return Err(CasError::NotFound(format!("server role '{}'", role_name)));
        }
        let login = guard
            .logins
            .get_mut(&login_key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", login_name)))?;
        let action = if add {
            login.server_roles.insert(role_key.clone());
            "ADD_SERVER_ROLE_MEMBER"
        } else {
            login.server_roles.remove(&role_key);
            "DROP_SERVER_ROLE_MEMBER"
        };
        login.modified_at = det::now_utc();
        let login_display = login.name.clone();

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: format!("{action}:{role_key}"),
            target: Some(login_display),
            database: None,
        })
    }

    /// Get non-secret metadata for a login.
    pub fn get_login(&self, name: &str) -> Option<LoginInfo> {
        let key = normalize_ident(name);
        let guard = self.state.read().ok()?;
        guard.logins.get(&key).map(LoginRecord::to_info)
    }

    pub fn authorize_cluster_login(&self, name: &str, principal_id: Option<i32>) -> CasResult<()> {
        let guard = self.rd()?;
        let key = normalize_ident(name);
        guard.cluster_login(&key, principal_id).map(|_| ())
    }

    /// O logon Raft não grava no estado replicado; tentativas e bloqueio ficam em memória neste nó.
    pub fn authenticate_cluster(&self, name: &str, password: &str) -> CasResult<AuthSession> {
        let guard = self.rd()?;
        let key = normalize_ident(name);
        let (max_attempts, lockout) = (guard.policy.max_failed_attempts,
            std::time::Duration::from_secs(guard.policy.lockout_duration_secs.max(1) as u64));
        // A auditoria grava em disco: nada de levar a trava do estado até lá.
        let login = guard.cluster_login(&key, None).ok().cloned();
        drop(guard);
        let failure = |reason: &str| {
            let _ = self.append_audit(&AuditEvent::LoginFailure {
                timestamp: det::now_utc(), login_name: name.to_string(), reason: reason.into(),
            });
            sql_err(18456, "Falha no logon SQL do cluster.")
        };
        let now = std::time::Instant::now();
        {
            let mut failures = self.cluster_failures.lock().unwrap_or_else(|error| error.into_inner());
            failures.retain(|_, (_, last)| now.duration_since(*last) < lockout);
            if max_attempts > 0 && failures.get(&key).is_some_and(|(count, _)| *count >= max_attempts) {
                drop(failures);
                return Err(failure("cluster_login_locked_out"));
            }
        }
        let Some(login) = login else { return Err(failure("cluster_login_unavailable")) };
        if !login.password_hash.as_ref().is_some_and(|hash| hash.verify(password)) {
            let mut failures = self.cluster_failures.lock().unwrap_or_else(|error| error.into_inner());
            // ponytail: limite de entradas evita crescimento com nomes inventados; contador por IP só se houver ataque distribuído real.
            if failures.len() < 4096 || failures.contains_key(&key) {
                let entry = failures.entry(key).or_insert((0, now));
                *entry = (entry.0.saturating_add(1), now);
            }
            drop(failures);
            return Err(failure("cluster_invalid_credentials"));
        }
        self.cluster_failures.lock().unwrap_or_else(|error| error.into_inner()).remove(&key);
        Ok(AuthSession {
            login_name: login.name.clone(), principal_id: login.principal_id,
            default_database: login.default_database.clone(), server_roles: login.server_roles.iter().cloned().collect(),
            is_sysadmin: login.server_roles.contains("sysadmin"), authenticated_at: det::now_utc(),
        })
    }

    /// List all logins (excluding password hashes).
    pub fn list_logins(&self) -> Vec<LoginInfo> {
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        guard.logins.values().map(LoginRecord::to_info).collect()
    }

    /// Authenticate a SQL login with constant-time PBKDF2-HMAC-SHA256 verification,
    /// lockout enforcement, audit logging, and SQL Server error 18456 on failure.
    pub fn authenticate(&self, username: &str, password: &str) -> CasResult<AuthSession> {
        let key = normalize_ident(username);
        let now = det::now_utc();

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let max_attempts = guard.policy.max_failed_attempts;
        let lockout_secs = guard.policy.lockout_duration_secs;

        let Some(login) = guard.logins.get_mut(&key) else {
            drop(guard);
            let _ = self.append_audit(&AuditEvent::LoginFailure {
                timestamp: now,
                login_name: username.to_string(),
                reason: "unknown_login".to_string(),
            });
            return Err(login_failed_error(username));
        };

        let login_display = login.name.clone();

        let Some(hash) = login.password_hash.as_ref().filter(|_| !login.windows_login && login.entra.is_none()) else {
            return Err(login_failed_error(username));
        };
        // SEC: 18470 = conta desabilitada (o SQL Server so informa depois de validar a senha).
        if login.is_disabled && hash.verify(password) {
            drop(guard);
            let _ = self.append_audit(&AuditEvent::LoginFailure {
                timestamp: now,
                login_name: login_display.clone(),
                reason: "login_disabled".to_string(),
            });
            return Err(sql_err(
                18470,
                format!("Login failed for user '{}'. Reason: The account is disabled.", login_display),
            ));
        }

        // SEC: bloqueio so existe com CHECK_POLICY = ON (login) e dura ate UNLOCK/ENABLE ou o fim da janela.
        if let Some(until) = login.locked_until {
            if login.check_policy && now < until {
                drop(guard);
                let _ = self.append_audit(&AuditEvent::LoginFailure {
                    timestamp: now,
                    login_name: login_display.clone(),
                    reason: "login_locked_out".to_string(),
                });
                return Err(sql_err(
                    18486,
                    format!(
                        "Login failed for user '{}' because the account is currently locked out. The system administrator can unlock it.",
                        login_display
                    ),
                ));
            } else {
                login.locked_until = None;
                login.failed_attempts = 0;
            }
        }

        if !hash.verify(password) {
            let mut reason = "invalid_credentials".to_string();
            if login.check_policy {
                login.failed_attempts = login.failed_attempts.saturating_add(1);
                if max_attempts > 0 && login.failed_attempts >= max_attempts {
                    login.locked_until = Some(now + Duration::seconds(lockout_secs.max(1)));
                    reason = "invalid_credentials_account_locked".to_string();
                }
                login.modified_at = now;
                let (failed, locked) = (login.failed_attempts, login.locked_until);
                if let Some(kept) = self.saved.lock().unwrap_or_else(|e| e.into_inner()).logins.get_mut(&key) {
                    (kept.failed_attempts, kept.locked_until) = (failed, locked);
                }
                self.persist_state_locked(&mut guard)?;
            }
            drop(guard);
            let _ = self.append_audit(&AuditEvent::LoginFailure {
                timestamp: now,
                login_name: login_display,
                reason,
            });
            return Err(login_failed_error(username));
        }

        // SEC: MUST_CHANGE -> o SQL Server recusa o login com 18488 ate a senha ser trocada.
        if login.must_change {
            drop(guard);
            return Err(sql_err(
                18488,
                format!(
                    "Login failed for user '{}'. Reason: The password of the account must be changed.",
                    login_display
                ),
            ));
        }

        let need_persist = login.failed_attempts > 0 || login.locked_until.is_some();
        login.failed_attempts = 0;
        login.locked_until = None;

        let session = AuthSession {
            login_name: login.name.clone(),
            principal_id: login.principal_id,
            default_database: login.default_database.clone(),
            server_roles: login.server_roles.iter().cloned().collect(),
            is_sysadmin: login.server_roles.contains("sysadmin"),
            authenticated_at: now,
        };

        if need_persist {
            self.persist_state_locked(&mut guard)?;
        }
        drop(guard);

        self.append_audit(&AuditEvent::LoginSuccess {
            timestamp: now,
            login_name: session.login_name.clone(),
            principal_id: session.principal_id,
        })?;

        Ok(session)
    }

    /// Chamado pelo TDS somente após o provedor validar o token.
    pub fn authenticate_entra(&self, identity: EntraIdentity) -> CasResult<AuthSession> {
        let now = det::now_utc();
        let state = self.rd()?;
        let mut matching = state.logins.iter().filter(|(_, login)| login.entra == Some(identity));
        let (key, login) = matching.next().ok_or_else(|| login_failed_error("Microsoft Entra"))?;
        if matching.next().is_some() || login.is_disabled || !state.server_perm(key, Permission::ConnectSql, None) {
            return Err(login_failed_error("Microsoft Entra"));
        }
        let session = AuthSession {
            login_name: login.name.clone(),
            principal_id: login.principal_id,
            default_database: login.default_database.clone(),
            server_roles: login.server_roles.iter().cloned().collect(),
            is_sysadmin: state.login_is_sysadmin(key),
            authenticated_at: now,
        };
        drop(state);
        self.append_audit(&AuditEvent::LoginSuccess {
            timestamp: now, login_name: session.login_name.clone(), principal_id: session.principal_id,
        })?;
        Ok(session)
    }

    pub fn authorize_entra_session(&self, name: &str, principal_id: i32, database: Option<&str>) -> CasResult<()> {
        let state = self.rd()?;
        let key = normalize_ident(name);
        if !state.logins.get(&key).is_some_and(|login| {
            login.principal_id == principal_id && login.entra.is_some() && !login.is_disabled
                && state.server_perm(&key, Permission::ConnectSql, None)
                && database.is_none_or(|database| {
                    state.resolve_ctx_with_guest_policy(&key, None, &normalize_ident(database), true).is_some()
                })
        }) {
            return Err(login_failed_error("Microsoft Entra"));
        }
        Ok(())
    }

    /// Recebe somente o SID do token autenticado pelo SSPI, nunca um nome fornecido pelo cliente.
    #[cfg(windows)]
    pub fn authenticate_windows_sid(&self, sid: &[u8]) -> CasResult<AuthSession> {
        let sid = hex::encode(sid);
        let now = det::now_utc();
        let guard = self.rd()?;
        let found = guard.logins.iter().find(|(_, login)| login.windows_login && login.sid_hex == sid);
        let reason = match found {
            None => Some("unknown_windows_sid"),
            Some((_, login)) if login.is_disabled => Some("login_disabled"),
            Some((key, _)) if !guard.server_perm(key, Permission::ConnectSql, None) => Some("connect_sql_denied"),
            Some(_) => None,
        };
        if let Some(reason) = reason {
            let login_name = found.map_or_else(|| format!("SID:{sid}"), |(_, l)| l.name.clone());
            drop(guard);
            let _ = self.append_audit(&AuditEvent::LoginFailure { timestamp: now, login_name, reason: reason.to_string() });
            return Err(login_failed_error("Windows"));
        }
        let (key, login) = found.ok_or_else(|| login_failed_error("Windows"))?;
        let session = AuthSession {
            login_name: login.name.clone(),
            principal_id: login.principal_id,
            default_database: login.default_database.clone(),
            server_roles: login.server_roles.iter().cloned().collect(),
            is_sysadmin: guard.login_is_sysadmin(key),
            authenticated_at: now,
        };
        drop(guard);
        self.append_audit(&AuditEvent::LoginSuccess {
            timestamp: now, login_name: session.login_name.clone(), principal_id: session.principal_id,
        })?;
        Ok(session)
    }

    /// Create a database user mapped to an existing server login.
    pub fn create_user(&self, db: &str, user_name: &str, login_name: &str) -> CasResult<i32> {
        self.create_user_with_schema(db, user_name, login_name, None)
    }

    /// Create a database user mapped to an existing server login with an optional default schema.
    pub fn create_user_with_schema(
        &self,
        db: &str,
        user_name: &str,
        login_name: &str,
        default_schema: Option<&str>,
    ) -> CasResult<i32> {
        let db_key = normalize_ident(db);
        let user_key = normalize_ident(user_name);
        let login_key = normalize_ident(login_name);
        if db_key.is_empty() || user_key.is_empty() {
            return Err(CasError::Invalid(
                "database and user name cannot be empty".to_string(),
            ));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let login = guard.logins.get(&login_key).ok_or_else(|| CasError::NotFound(format!("login '{}'", login_name)))?;
        let windows_sid_hex = login.windows_sid_hex().to_string();

        let now = det::now_utc();
        let db_sec = guard
            .databases
            .entry(db_key.clone())
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        db_sec.ensure_builtin_roles(now);

        if db_sec.users.contains_key(&user_key) || db_sec.roles.contains_key(&user_key) {
            return Err(CasError::Sql {
                number: 15023,
                message: format!(
                    "User, group, or role '{}' already exists in the current database.",
                    user_name.trim()
                ),
            });
        }

        let principal_id = db_sec.next_principal_id;
        db_sec.next_principal_id += 1;

        db_sec.users.insert(
            user_key,
            DatabaseUserRecord {
                principal_id,
                name: user_name.trim().to_string(),
                login_name: login_key,
                windows_sid_hex,
                default_schema: default_schema
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "dbo".to_string()),
                created_at: now,
                modified_at: now,
            },
        );

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "CREATE_USER".to_string(),
            target: Some(user_name.trim().to_string()),
            database: Some(db_key),
        })?;

        Ok(principal_id)
    }

    /// Drop a database user (cannot drop `dbo`).
    pub fn drop_user(&self, db: &str, user_name: &str) -> CasResult<()> {
        self.drop_user_locked(db, user_name, None)
    }

    fn drop_user_locked(&self, db: &str, user_name: &str, targets: Option<&[(PermClass, String)]>) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let user_key = normalize_ident(user_name);
        if user_key == "dbo" {
            return Err(CasError::Permission(
                "Cannot drop the built-in 'dbo' user.".to_string(),
            ));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let db_sec = guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", db)))?;
        db_sec.check_grantor_drop(&user_key)?;
        db_sec.check_drop_targets(PermClass::User, &user_key, targets)?;
        let removed = db_sec
            .users
            .remove(&user_key)
            .ok_or_else(|| CasError::NotFound(format!("user '{}' in database '{}'", user_name, db)))?;

        for role in db_sec.roles.values_mut() {
            role.members.remove(&user_key);
        }
        db_sec.permissions.retain(|p| p.grantee != user_key && !p.is_on(PermClass::User, &user_key));

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "DROP_USER".to_string(),
            target: Some(removed.name),
            database: Some(db_key),
        })
    }

    /// Create a user-defined database role.
    pub fn create_role(&self, db: &str, role_name: &str) -> CasResult<i32> {
        let db_key = normalize_ident(db);
        let role_key = normalize_ident(role_name);
        if db_key.is_empty() || role_key.is_empty() {
            return Err(CasError::Invalid(
                "database and role name cannot be empty".to_string(),
            ));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        if guard.db_view(&db_key).has_principal(&role_key) {
            return Err(sql_err(15023, "Usuário ou papel já existente."));
        }
        let now = det::now_utc();
        let db_sec = guard
            .databases
            .entry(db_key.clone())
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        db_sec.ensure_builtin_roles(now);

        if db_sec.roles.contains_key(&role_key) || db_sec.users.contains_key(&role_key) {
            return Err(CasError::Sql {
                number: 15023,
                message: format!(
                    "User, group, or role '{}' already exists in the current database.",
                    role_name.trim()
                ),
            });
        }

        let principal_id = db_sec.next_principal_id;
        db_sec.next_principal_id += 1;

        db_sec.roles.insert(
            role_key,
            DatabaseRoleRecord {
                principal_id,
                name: role_name.trim().to_string(),
                is_fixed_role: false,
                owning_principal_id: 1,
                members: BTreeSet::new(),
                created_at: now,
                modified_at: now,
            },
        );

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "CREATE_ROLE".to_string(),
            target: Some(role_name.trim().to_string()),
            database: Some(db_key),
        })?;

        Ok(principal_id)
    }

    /// Drop a user-defined database role (cannot drop fixed database roles).
    pub fn drop_role(&self, db: &str, role_name: &str) -> CasResult<()> {
        self.drop_role_locked(db, role_name, None)
    }

    fn drop_role_locked(&self, db: &str, role_name: &str, targets: Option<&[(PermClass, String)]>) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let role_key = normalize_ident(role_name);

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let db_sec = guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", db)))?;

        if let Some(role) = db_sec.roles.get(&role_key) {
            if role.is_fixed_role {
                return Err(CasError::Permission(format!(
                    "Cannot drop fixed database role '{}'.",
                    role.name
                )));
            }
        }

        db_sec.check_grantor_drop(&role_key)?;
        db_sec.check_drop_targets(PermClass::Role, &role_key, targets)?;
        let removed = db_sec
            .roles
            .remove(&role_key)
            .ok_or_else(|| CasError::NotFound(format!("role '{}' in database '{}'", role_name, db)))?;

        for role in db_sec.roles.values_mut() {
            role.members.remove(&role_key);
        }
        db_sec.permissions.retain(|p| p.grantee != role_key && !p.is_on(PermClass::Role, &role_key));

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "DROP_ROLE".to_string(),
            target: Some(removed.name),
            database: Some(db_key),
        })
    }

    /// Add a database user (or nested database role) to a database role.
    pub fn add_role_member(
        &self,
        db: &str,
        role_name: &str,
        member_name: &str,
    ) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let role_key = normalize_ident(role_name);
        let member_key = normalize_ident(member_name);

        if role_key == member_key {
            return Err(CasError::Invalid("a role cannot be a member of itself".to_string()));
        }
        if role_key == "public" {
            return Err(CasError::Permission(
                "All users are implicitly members of 'public'.".to_string(),
            ));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let now = det::now_utc();
        let db_sec = guard
            .databases
            .entry(db_key.clone())
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        db_sec.ensure_builtin_roles(now);

        if !db_sec.roles.contains_key(&role_key) {
            return Err(CasError::NotFound(format!(
                "role '{}' in database '{}'",
                role_name, db
            )));
        }
        if !db_sec.has_principal(&member_key) {
            return Err(CasError::NotFound(format!(
                "principal '{}' in database '{}'",
                member_name, db
            )));
        }

        // Prevent circular role nesting: check if `role_key` is already reachable from `member_key`?
        // If `role_key` were added as parent of `member_key`, a cycle exists if `member_key` is already
        // a transitive parent of `role_key` (i.e. `effective_principals(role_key)` contains `member_key`).
        if db_sec.roles.contains_key(&member_key)
            && db_sec.effective_principals(&role_key).contains(&member_key)
        {
            return Err(CasError::Invalid(format!(
                "circular role membership detected between '{}' and '{}'",
                role_name, member_name
            )));
        }

        if let Some(role) = db_sec.roles.get_mut(&role_key) {
            role.members.insert(member_key.clone());
            role.modified_at = now;
        }

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: format!("ADD_ROLE_MEMBER:{}", role_key),
            target: Some(member_name.trim().to_string()),
            database: Some(db_key),
        })
    }

    /// Remove a user or nested role from a database role.
    pub fn drop_role_member(
        &self,
        db: &str,
        role_name: &str,
        member_name: &str,
    ) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let role_key = normalize_ident(role_name);
        let member_key = normalize_ident(member_name);

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let db_sec = guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", db)))?;
        let role = db_sec
            .roles
            .get_mut(&role_key)
            .ok_or_else(|| CasError::NotFound(format!("role '{}' in database '{}'", role_name, db)))?;

        role.members.remove(&member_key);
        role.modified_at = det::now_utc();

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: format!("DROP_ROLE_MEMBER:{}", role_key),
            target: Some(member_name.trim().to_string()),
            database: Some(db_key),
        })
    }

    /// Grant a permission to a database user or role on a database (`object = None`) or object.
    pub fn grant(
        &self,
        db: &str,
        grantee: &str,
        object: Option<&str>,
        perm: Permission,
        with_grant_option: bool,
    ) -> CasResult<()> {
        let state = if with_grant_option {
            PermissionState::GrantWithGrantOption
        } else {
            PermissionState::Grant
        };
        self.set_permission(db, grantee, object, perm, state)
    }

    /// Deny a permission to a database user or role on a database (`object = None`) or object.
    /// Explicit DENY always overrides GRANT (direct or via roles), except for `sysadmin`.
    pub fn deny(
        &self,
        db: &str,
        grantee: &str,
        object: Option<&str>,
        perm: Permission,
    ) -> CasResult<()> {
        self.set_permission(db, grantee, object, perm, PermissionState::Deny)
    }

    fn set_permission(
        &self,
        db: &str,
        grantee: &str,
        object: Option<&str>,
        perm: Permission,
        perm_state: PermissionState,
    ) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let grantee_key = normalize_ident(grantee);
        let obj_norm = object
            .map(normalize_object_name)
            .filter(|s| !s.is_empty());

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let now = det::now_utc();
        let db_sec = guard
            .databases
            .entry(db_key.clone())
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        db_sec.ensure_builtin_roles(now);

        if !db_sec.has_principal(&grantee_key) {
            return Err(CasError::NotFound(format!(
                "principal '{}' in database '{}'",
                grantee, db
            )));
        }

        db_sec.permissions.retain(|p| p.grantee != grantee_key || p.object != obj_norm
            || p.permission != perm || !p.grantor.is_empty());
        db_sec.permissions.push(PermissionEntry {
                grantee: grantee_key.clone(),
                object: obj_norm.clone(),
                permission: perm,
                state: perm_state,
                class: if obj_norm.is_some() { PermClass::Object } else { PermClass::Database },
                columns: Vec::new(),
                col_scoped: false,
                grantor: String::new(),
        });

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        let action = match perm_state {
            PermissionState::Grant => "GRANT",
            PermissionState::Deny => "DENY",
            PermissionState::GrantWithGrantOption => "GRANT_WITH_GRANT_OPTION",
            PermissionState::Revoke => "REVOKE",
        };
        self.append_audit(&AuditEvent::PermissionChange {
            timestamp: det::now_utc(),
            database: db_key,
            grantee: grantee_key,
            object: obj_norm,
            permission: perm,
            action: action.to_string(),
        })
    }

    /// Revoke any GRANT or DENY entry matching `(grantee, object, perm)` in `db`.
    pub fn revoke(
        &self,
        db: &str,
        grantee: &str,
        object: Option<&str>,
        perm: Permission,
    ) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let grantee_key = normalize_ident(grantee);
        let obj_norm = object
            .map(normalize_object_name)
            .filter(|s| !s.is_empty());

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let db_sec = guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", db)))?;

        db_sec.permissions.retain(|p| {
            !(p.grantee == grantee_key && p.object == obj_norm && p.permission == perm)
        });

        self.persist_state_locked(&mut guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::PermissionChange {
            timestamp: det::now_utc(),
            database: db_key,
            grantee: grantee_key,
            object: obj_norm,
            permission: perm,
            action: "REVOKE".to_string(),
        })
    }

    /// Check whether `login` has `perm` on `object` in `db`, enforcing SQL Server authorization rules:
    /// 1. `sysadmin` server role bypasses all checks.
    /// 2. Explicit `DENY` (direct or via any inherited role) ALWAYS overrides `GRANT`.
    /// 3. Fixed database roles (`db_owner`, `db_datareader`, `db_datawriter`, `db_ddladmin`) provide standard implicit grants.
    /// 4. Explicit `GRANT` / `GRANT WITH GRANT OPTION` (direct or via roles) grants permission.
    pub fn check_permission(
        &self,
        login: &str,
        db: &str,
        object: Option<&str>,
        perm: Permission,
    ) -> CasResult<()> {
        let login_key = normalize_ident(login);
        let db_key = normalize_ident(db);
        let obj_norm = object
            .map(normalize_object_name)
            .filter(|s| !s.is_empty());

        let guard = self
            .state
            .read()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        let login_rec = guard.logins.get(&login_key).ok_or_else(|| {
            CasError::Permission(format!("Login '{}' does not exist.", login))
        })?;

        if login_rec.is_disabled {
            return Err(CasError::Permission(format!(
                "Login '{}' is disabled.",
                login_rec.name
            )));
        }

        // Rule 1: sysadmin bypasses all permission checks.
        if login_rec.server_roles.contains("sysadmin") {
            return Ok(());
        }

        let Some(db_sec) = guard.databases.get(&db_key) else {
            return Err(permission_denied_error(login, db, object, perm));
        };

        // Resolve the database user mapped to this login.
        let Some((user_key, _)) = db_sec
            .users
            .iter()
            .find(|(_, u)| u.matches_login(&login_key, Some(login_rec)))
        else {
            return Err(permission_denied_error(login, db, object, perm));
        };

        let effective = db_sec.effective_principals(user_key);
        if let Some(object) = &obj_norm {
            let (schema, name) = object.split_once('.').unwrap_or(("dbo", object));
            let ctx = Ctx { sysadmin: false, dbo: false, control: false, user: user_key.clone(), effective };
            return if AuthState::verdict(db_sec, &ctx, schema, name, perm, &[]) == Verdict::Allowed {
                Ok(())
            } else {
                Err(permission_denied_error(login, db, Some(object), perm))
            };
        }

        // Rule 2: Explicit DENY (direct or via any role) ALWAYS overrides GRANT.
        for entry in &db_sec.permissions {
            if entry.state == PermissionState::Deny
                && effective.contains(&entry.grantee)
                && entry.permission.covers(perm)
                && object_matches(&entry.object, &obj_norm)
            {
                return Err(permission_denied_error(login, db, object, perm));
            }
        }

        // Rule 3: Implicit grants from fixed database roles.
        if fixed_roles_grant(&effective, perm) {
            return Ok(());
        }

        // Rule 4: Explicit GRANT / GRANT WITH GRANT OPTION (direct or via any role).
        for entry in &db_sec.permissions {
            if matches!(
                entry.state,
                PermissionState::Grant | PermissionState::GrantWithGrantOption
            ) && effective.contains(&entry.grantee)
                && entry.permission.covers(perm)
                && object_matches(&entry.object, &obj_norm)
            {
                return Ok(());
            }
        }

        Err(permission_denied_error(login, db, object, perm))
    }

    /// Return rows for `sys.server_principals`.
    pub fn sys_server_principals(&self) -> Vec<ServerPrincipalRow> {
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        for login in guard.logins.values() {
            rows.push(ServerPrincipalRow {
                name: login.name.clone(),
                principal_id: login.principal_id,
                principal_type: if login.entra.is_some() { "E" } else if login.windows_login { "U" } else { "S" }.into(),
                type_desc: if login.entra.is_some() { "EXTERNAL_LOGIN" } else if login.windows_login { "WINDOWS_LOGIN" } else { "SQL_LOGIN" }.into(),
                is_disabled: login.is_disabled,
                create_date: login.created_at,
                modify_date: login.modified_at,
                default_database_name: Some(login.default_database.clone()),
                is_fixed_role: false,
            });
        }
        for role in guard.server_roles.values() {
            rows.push(ServerPrincipalRow {
                name: role.name.clone(),
                principal_id: role.principal_id,
                principal_type: "R".to_string(),
                type_desc: "SERVER_ROLE".to_string(),
                is_disabled: false,
                create_date: role.created_at,
                modify_date: role.modified_at,
                default_database_name: None,
                is_fixed_role: role.is_fixed_role,
            });
        }
        rows.sort_by_key(|r| r.principal_id);
        rows
    }

    /// Return `(columns, rows)` tabular representation for `sys.server_principals`.
    pub fn sys_server_principals_table(&self) -> (Vec<String>, Vec<Vec<String>>) {
        let cols = vec![
            "name".to_string(),
            "principal_id".to_string(),
            "type".to_string(),
            "type_desc".to_string(),
            "is_disabled".to_string(),
            "create_date".to_string(),
            "modify_date".to_string(),
            "default_database_name".to_string(),
            "is_fixed_role".to_string(),
        ];
        let rows = self
            .sys_server_principals()
            .into_iter()
            .map(|r| {
                vec![
                    r.name,
                    r.principal_id.to_string(),
                    r.principal_type,
                    r.type_desc,
                    if r.is_disabled { "1" } else { "0" }.to_string(),
                    r.create_date.to_rfc3339(),
                    r.modify_date.to_rfc3339(),
                    r.default_database_name.unwrap_or_else(|| "NULL".to_string()),
                    if r.is_fixed_role { "1" } else { "0" }.to_string(),
                ]
            })
            .collect();
        (cols, rows)
    }

    /// Return rows for `sys.database_principals` in `db`.
    pub fn sys_database_principals(&self, db: &str) -> Vec<DatabasePrincipalRow> {
        let db_key = normalize_ident(db);
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        let Some(db_sec) = guard.databases.get(&db_key) else {
            return Vec::new();
        };

        let mut rows = Vec::new();
        for user in db_sec.users.values() {
            rows.push(DatabasePrincipalRow {
                name: user.name.clone(),
                principal_id: user.principal_id,
                principal_type: if user.windows_sid_hex.is_empty() { "S" } else { "U" }.into(),
                type_desc: if user.windows_sid_hex.is_empty() { "SQL_USER" } else { "WINDOWS_USER" }.into(),
                default_schema_name: Some(user.default_schema.clone()),
                create_date: user.created_at,
                modify_date: user.modified_at,
                owning_principal_id: None,
                is_fixed_role: false,
            });
        }
        for role in db_sec.roles.values() {
            rows.push(DatabasePrincipalRow {
                name: role.name.clone(),
                principal_id: role.principal_id,
                principal_type: "R".to_string(),
                type_desc: "DATABASE_ROLE".to_string(),
                default_schema_name: None,
                create_date: role.created_at,
                modify_date: role.modified_at,
                owning_principal_id: Some(role.owning_principal_id),
                is_fixed_role: role.is_fixed_role,
            });
        }
        rows.sort_by_key(|r| r.principal_id);
        rows
    }

    /// Return `(columns, rows)` tabular representation for `sys.database_principals` in `db`.
    pub fn sys_database_principals_table(&self, db: &str) -> (Vec<String>, Vec<Vec<String>>) {
        let cols = vec![
            "name".to_string(),
            "principal_id".to_string(),
            "type".to_string(),
            "type_desc".to_string(),
            "default_schema_name".to_string(),
            "create_date".to_string(),
            "modify_date".to_string(),
            "owning_principal_id".to_string(),
            "is_fixed_role".to_string(),
        ];
        let rows = self
            .sys_database_principals(db)
            .into_iter()
            .map(|r| {
                vec![
                    r.name,
                    r.principal_id.to_string(),
                    r.principal_type,
                    r.type_desc,
                    r.default_schema_name.unwrap_or_else(|| "NULL".to_string()),
                    r.create_date.to_rfc3339(),
                    r.modify_date.to_rfc3339(),
                    r.owning_principal_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "NULL".to_string()),
                    if r.is_fixed_role { "1" } else { "0" }.to_string(),
                ]
            })
            .collect();
        (cols, rows)
    }

    /// Append a custom administrative audit event (never pass passwords in `action`/`target`).
    pub fn record_admin_action(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        database: Option<&str>,
    ) -> CasResult<()> {
        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.map(str::to_string),
            database: database.map(str::to_string),
        })
    }

    pub fn permission_versions(&self) -> PermissionVersions {
        self.versions.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Algo que decide permissão no servidor ou num destes bancos mudou desde `seen`?
    pub fn permissions_changed<'a>(&self, seen: &PermissionVersions, dbs: impl IntoIterator<Item = &'a str>) -> bool {
        let now = self.permission_versions();
        std::iter::once("").chain(dbs).map(normalize_ident).any(|db| seen.get(&db) != now.get(&db))
    }

    /// Chamar com o estado preso, depois de mudá-lo. Tentativas de logon e senha ficam de fora: não mudam permissão.
    fn note_permissions(&self, state: &AuthState) {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        let sum = |json: serde_json::Result<String>| BuildHasherDefault::<DefaultHasher>::default().hash_one(json.unwrap_or_default());
        let logins: Vec<_> = state.logins.iter().map(|(key, l)| (key, l.principal_id, l.is_disabled, &l.sid_hex, &l.server_roles)).collect();
        let mut all: BTreeMap<_, _> = state.databases.iter().map(|(db, sec)| (db.clone(), sum(serde_json::to_string(sec)))).collect();
        all.insert(String::new(), sum(serde_json::to_string(&(logins, &state.server_roles, &state.server_permissions))));
        *self.versions.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(all);
    }

    fn persist_state_locked(&self, state: &mut AuthState) -> CasResult<()> {
        self.prune_audit(state);
        let result = (|| {
            det::ensure_writable()?;
            fs::create_dir_all(&self.data_dir)?;
            let json = serde_json::to_string_pretty(state)?;
            let mut rand_suffix = [0u8; 8];
            det::fill_bytes(&mut rand_suffix);
            let tmp_path = self.data_dir.join(format!(
                "{}.tmp.{}.{}", SECURITY_FILE_NAME, std::process::id(), hex::encode(rand_suffix)
            ));
            {
                let mut file = cassql_core::private_fs::create_secret(&tmp_path)?;
                file.write_all(json.as_bytes())?;
                file.sync_all()?;
            }
            let replace = if det::is_active() { cassql_core::replace::replace_file_durable } else { cassql_core::replace::replace_file };
            // Tem os hashes das senhas: recusado, não pode ficar para trás.
            replace(&tmp_path, &self.security_path).inspect_err(|_| { let _ = fs::remove_file(&tmp_path); })?;
            #[cfg(unix)]
            if det::is_active() { fs::File::open(&self.data_dir)?.sync_all()?; }
            Ok(())
        })();
        if let Err(error) = result {
            *state = self.saved.lock().unwrap_or_else(|e| e.into_inner()).clone();
            self.note_permissions(state);
            return Err(error);
        }
        *self.saved.lock().unwrap_or_else(|e| e.into_inner()) = state.clone();
        self.forget_audit(state);
        self.note_permissions(state);
        Ok(())
    }
}

// ============================================================================
// SEC: autorizacao real (objeto/coluna/schema/banco/servidor), ciclo de vida de
// principals, contexto de sessao (EXECUTE AS) e linhas de catalogo.
// ============================================================================

fn sql_err(number: i32, message: impl Into<String>) -> CasError {
    CasError::Sql {
        number,
        message: message.into(),
    }
}

/// Resultado interno de uma verificacao de permissao.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    Denied,
    DeniedColumn(String),
}

struct Ctx {
    sysadmin: bool,
    dbo: bool,
    /// CONTROL SERVER: pode tudo em qualquer banco, mas não é dbo e o DENY vale.
    control: bool,
    user: String,
    effective: BTreeSet<String>,
}

fn implied_perm(effective: &BTreeSet<String>, perm: Permission, database_scope: bool) -> (bool, bool) {
    let has = |r: &str| effective.contains(r);
    let deny = (has("db_denydatareader") && perm == Permission::Select)
        || (has("db_denydatawriter")
            && matches!(perm, Permission::Insert | Permission::Update | Permission::Delete));
    let grant = (has("db_datareader") && perm == Permission::Select)
        || (has("db_datawriter")
            && matches!(perm, Permission::Insert | Permission::Update | Permission::Delete))
        || (has("db_ddladmin")
            // Formato antigo: a lista da 0.2.3, sem exceção no banco.
            && if legacy_023::ativo() { matches!(
                perm,
                Permission::CreateTable | Permission::CreateView | Permission::CreateProcedure | Permission::CreateFunction
                    | Permission::CreateSchema | Permission::Alter | Permission::References | Permission::ViewDefinition
            ) } else { (!database_scope || perm != Permission::Alter)
            && matches!(
                perm,
                Permission::CreateTable
                    | Permission::CreateView
                    | Permission::CreateProcedure
                    | Permission::CreateFunction
                    | Permission::CreateSchema
                    | Permission::CreateQueue
                    | Permission::CreateService
                    | Permission::CreateContract
                    | Permission::CreateMessageType
                    | Permission::AlterAnyContract | Permission::AlterAnyMessageType | Permission::AlterAnyService
                    | Permission::CreateRoute | Permission::AlterAnyRoute
                    | Permission::CreateRemoteServiceBinding | Permission::AlterAnyRemoteServiceBinding
                    | Permission::CreateAssembly
                    | Permission::AlterAnyAssembly
                    | Permission::CreateAggregate
                    | Permission::CreateType
                    | Permission::AlterAnySchema
                    | Permission::EnableLedger
                    | Permission::AlterLedger
                    | Permission::Alter
                    | Permission::References
            ) })
        || (has("db_backupoperator")
            && matches!(perm, Permission::BackupDatabase | Permission::BackupLog))
        || (has("db_securityadmin")
            && matches!(
                perm,
                Permission::AlterAnyRole | Permission::CreateRole | Permission::ViewDefinition
            ))
        || (has("db_accessadmin") && matches!(perm, Permission::AlterAnyUser));
    (grant, deny)
}

impl AuthState {
    fn has_unbound_login_permissions(&self, key: &str) -> bool {
        self.databases.values().any(|db| {
            normalize_ident(&db.owner_login) == key || db.users.values().any(|user| user.login_name == key)
        }) || self.server_roles.values().any(|role| normalize_ident(&role.owner_login) == key)
            || self.server_permissions.iter().any(|entry| entry.grantee == key || entry.object.as_deref() == Some(key))
    }

    fn cluster_login(&self, key: &str, principal_id: Option<i32>) -> CasResult<&LoginRecord> {
        self.logins.get(key).filter(|login| {
            principal_id.is_none_or(|id| id == login.principal_id) && !login.is_disabled
                && !login.windows_login && login.entra.is_none() && !login.check_policy && !login.check_expiration
                && !login.must_change && login.failed_attempts == 0 && login.locked_until.is_none()
                && self.server_perm(key, Permission::ConnectSql, None)
                && self.resolve_ctx_with_guest_policy(key, None, "master", true).is_some()
        }).ok_or_else(|| sql_err(18456, "A identidade SQL não está autorizada neste cluster."))
    }
    fn db_view(&self, db_key: &str) -> std::borrow::Cow<'_, DatabaseSecurity> {
        match self.databases.get(db_key) {
            Some(d) => std::borrow::Cow::Borrowed(d),
            None => std::borrow::Cow::Owned(DatabaseSecurity::new_bootstrapped(det::now_utc())),
        }
    }

    fn login_is_sysadmin(&self, login_key: &str) -> bool {
        self.logins
            .get(login_key)
            .is_some_and(|l| l.server_roles.contains("sysadmin"))
    }

    /// Contexto de seguranca do chamador no banco; `None` = sem acesso ao banco (erro 916).
    fn resolve_ctx(&self, caller: &Caller, db_key: &str) -> Option<Ctx> {
        // Fora do banco em que foi assumido, o usuário não é ninguém: sobra o guest. O login dele também não vale.
        let home = caller.as_db.as_deref().is_some_and(|db| normalize_ident(db) == db_key);
        if let Some(id) = caller.as_principal_id {
            let user = caller.as_user.as_deref()?;
            if !home || self.db_view(db_key).users.get(&normalize_ident(user)).is_none_or(|user| user.principal_id != id) {
                return None;
            }
        }
        let as_user = caller.as_user.as_deref().map(|user| if home { user } else { "" });
        self.resolve_ctx_with_guest_policy(&normalize_ident(&caller.login), as_user, db_key, false)
    }

    fn may_impersonate_login(&self, caller: &Caller, target_key: &str) -> bool {
        let login_key = normalize_ident(&caller.login);
        caller.as_user.is_none()
            && (self.login_is_sysadmin(&login_key)
                || login_key == target_key
                || self.server_perm(&login_key, Permission::ControlServer, None)
                || self.server_perm(&login_key, Permission::Impersonate, Some(target_key)))
    }

    /// `(login, usuário)` de quem passa a executar como `target` no banco; `None` = não existe ou `caller` não pode.
    fn impersonation(&self, caller: &Caller, db_key: &str, target: &str, check: bool) -> Option<(String, String)> {
        let target_key = normalize_ident(target);
        let dbs = self.db_view(db_key);
        let user = dbs.users.get(&target_key)?;
        if check {
            let ctx = self.resolve_ctx(caller, db_key)?;
            let entry = |deny: bool| dbs.permissions.iter().any(|p| {
                p.class == PermClass::User
                    && p.object.as_deref() == Some(target_key.as_str())
                    && matches!(p.permission, Permission::Impersonate | Permission::Control)
                    && (p.state == PermissionState::Deny) == deny
                    && ctx.effective.contains(&p.grantee)
            });
            if !(ctx.sysadmin || ctx.dbo || ctx.user == target_key || ((ctx.control || entry(false)) && !entry(true))) {
                return None;
            }
        }
        let mapped = if target_key == "dbo" { normalize_ident(&dbs.owner_login) } else { user.login_name.clone() };
        let login = self.logins.get(&mapped).map_or_else(|| caller.login.clone(), |l| l.name.clone());
        Some((login, user.name.clone()))
    }

    fn resolve_ctx_with_guest_policy(&self, login_key: &str, as_user: Option<&str>, db_key: &str, check_guest_connect: bool) -> Option<Ctx> {
        if as_user.is_none() && self.login_is_sysadmin(login_key) {
            return Some(Ctx {
                sysadmin: true,
                dbo: true,
                control: true,
                user: "dbo".to_string(),
                effective: BTreeSet::new(),
            });
        }
        let db = self.db_view(db_key);
        let user_key = match as_user {
            Some(u) => {
                let k = normalize_ident(u);
                db.users.contains_key(&k).then_some(k)
            }
            None => {
                if normalize_ident(&db.owner_login) == login_key {
                    Some("dbo".to_string())
                } else {
                    db.users
                        .iter()
                        .find(|(k, u)| k.as_str() != "dbo" && u.matches_login(login_key, self.logins.get(login_key)))
                        .map(|(k, _)| k.clone())
                }
            }
        };
        let guest_fallback = user_key.is_none();
        let control = as_user.is_none() && self.server_perm(login_key, Permission::ControlServer, None);
        // Sem usuário no banco, o nome é o do login, que pode ser também o de um usuário de outro login: só o public vale.
        let unmapped = guest_fallback && control;
        let user_key = user_key.or_else(|| {
            if unmapped {
                return Some(login_key.to_string());
            }
            (GUEST_DATABASES.contains(&db_key) || db.users.contains_key("guest")).then(|| "guest".to_string())
        })?;
        let mut effective = db.effective_principals(if unmapped { "public" } else { &user_key });
        if user_key == "dbo" && !unmapped {
            effective.insert("db_owner".to_string());
        }
        let dbo = !guest_fallback && (user_key == "dbo" || effective.contains("db_owner"));
        if !dbo
            && (!guest_fallback || check_guest_connect)
            && db.permissions.iter().any(|p| {
                p.state == PermissionState::Deny
                    && p.permission == Permission::Connect
                    && effective.contains(&p.grantee)
            })
        {
            return None;
        }
        Some(Ctx {
            sysadmin: false,
            dbo,
            control,
            user: user_key,
            effective,
        })
    }

    fn verdict(
        db: &DatabaseSecurity,
        ctx: &Ctx,
        schema: &str,
        name: &str,
        perm: Permission,
        cols: &[String],
    ) -> Verdict {
        if ctx.sysadmin || ctx.dbo {
            return Verdict::Allowed;
        }
        let target = format!("{}.{}", schema, name);
        let antigo = legacy_023::ativo();
        let database_scope = schema.is_empty() && name.is_empty();
        let (imp_grant, imp_deny) = implied_perm(&ctx.effective, perm, database_scope);
        // O contexto do banco só existe se o usuário já pode entrar nele.
        let mut inherited_grant = imp_grant || ctx.control || (!antigo && database_scope && perm == Permission::Connect);
        let mut table_deny_hard = imp_deny;
        let mut obj_deny = false;
        let mut col_grant = BTreeSet::new();
        let mut col_deny = BTreeSet::new();
        let mut object_grants = Vec::new();
        let mut revokes = BTreeMap::<_, BTreeSet<_>>::new();
        for p in &db.permissions {
            // ALTER ANY SCHEMA no banco vale como ALTER em cada schema, não no banco.
            let any_schema = !antigo && perm == Permission::Alter && !schema.is_empty()
                && p.class == PermClass::Database && p.permission == Permission::AlterAnySchema;
            if !ctx.effective.contains(&p.grantee) || !(any_schema || p.permission.covers(perm)) {
                continue;
            }
            let in_scope = match p.class {
                PermClass::Database => true,
                PermClass::Schema => p.object.as_deref() == Some(schema),
                PermClass::Object => object_matches(&p.object, &Some(target.clone())),
                _ => false,
            };
            if !in_scope {
                continue;
            }
            match (p.state, p.col_scoped || !p.columns.is_empty()) {
                (PermissionState::Revoke, _) => revokes.entry(p.source()).or_default().extend(p.columns.iter().map(String::as_str)),
                (PermissionState::Deny, true) => col_deny.extend(p.columns.iter().map(String::as_str)),
                (PermissionState::Deny, false) if p.class == PermClass::Object => obj_deny = true,
                (PermissionState::Deny, false) => table_deny_hard = true,
                (_, true) => col_grant.extend(p.columns.iter().map(String::as_str)),
                (_, false) if p.class == PermClass::Object => object_grants.push(p.source()),
                (_, false) => inherited_grant = true,
            }
        }
        let table_grant = inherited_grant || !object_grants.is_empty();
        // REVOKE suprime apenas o GRANT do mesmo beneficiário e concedente, não os demais caminhos.
        let mut removed = BTreeSet::new();
        if !inherited_grant && !object_grants.is_empty() && !revokes.is_empty() {
            removed.extend(revokes.values().flatten().copied());
            removed.retain(|c| !col_grant.contains(c) && object_grants.iter().all(|source| {
                revokes.get(source).is_some_and(|columns| columns.contains(c))
            }));
        }
        if cols.is_empty() {
            return if table_deny_hard || obj_deny || !table_grant || !removed.is_empty() {
                Verdict::Denied
            } else {
                Verdict::Allowed
            };
        }
        let any_col_entry = !col_grant.is_empty() || !col_deny.is_empty() || (!obj_deny && !removed.is_empty());
        // `[""]` = "alguma coluna" (`COUNT(*)`, `WHERE 1 = 0`, MERGE, UPDATE/DELETE com FROM): basta uma coluna com GRANT e sem
        // DENY. Antes só a tabela inteira valia, e quem tinha `SELECT (id)` recebia 230 na coluna `''` (NEO5A/NEO5B r19).
        if cols.len() == 1 && cols[0].is_empty() && !table_deny_hard {
            let alguma = if table_grant && !obj_deny {
                true
            } else {
                col_grant.iter().any(|c| !col_deny.contains(c))
            };
            if alguma {
                return Verdict::Allowed;
            }
        }
        for c in cols {
            let c = c.to_ascii_lowercase();
            let blocked = col_deny.contains(c.as_str())
                || table_deny_hard
                || (obj_deny && !col_grant.contains(c.as_str()))
                || !(col_grant.contains(c.as_str()) || (table_grant && !removed.contains(c.as_str())));
            if blocked {
                return if any_col_entry {
                    Verdict::DeniedColumn(c)
                } else {
                    Verdict::Denied
                };
            }
        }
        Verdict::Allowed
    }

    /// Serviço ou assembly: valem as entradas do banco e as do próprio securável; DENY prevalece.
    fn securable_verdict(db: &DatabaseSecurity, ctx: &Ctx, class: PermClass, object: &str, perm: Permission) -> bool {
        if ctx.sysadmin || ctx.dbo {
            return true;
        }
        let (granted, denied) = AuthState::securable_state(db, ctx, class, object, perm);
        granted && !denied
    }

    /// (concedida, negada) no serviço ou assembly.
    fn securable_state(db: &DatabaseSecurity, ctx: &Ctx, class: PermClass, object: &str, perm: Permission) -> (bool, bool) {
        let (mut granted, mut denied) = implied_perm(&ctx.effective, perm, class == PermClass::Database);
        granted |= ctx.control;
        for p in &db.permissions {
            let covers = if p.class == PermClass::Database || p.class == PermClass::Schema && class.in_schema_of(p.object.as_deref(), object) {
                p.permission.covers(class.parent_permission(perm))
            } else {
                p.is_on(class, object) && p.permission.covers(perm)
            };
            if covers && ctx.effective.contains(&p.grantee) {
                match p.state {
                    PermissionState::Deny => denied = true,
                    PermissionState::Grant | PermissionState::GrantWithGrantOption => granted = true,
                    PermissionState::Revoke => (),
                }
            }
        }
        (granted, denied)
    }

    fn controls(db: &DatabaseSecurity, ctx: &Ctx, spec: &PermSpec) -> bool {
        let object = spec.object.as_deref().unwrap_or("");
        match spec.class {
            class if class.securable_prefix().is_some() => Self::securable_verdict(db, ctx, class, object, Permission::Control),
            PermClass::Object => {
                let (schema, name) = object.split_once('.').unwrap_or(("dbo", object));
                Self::verdict(db, ctx, schema, name, Permission::Control, &[]) == Verdict::Allowed
            }
            PermClass::Schema => Self::verdict(db, ctx, object, "", Permission::Control, &[]) == Verdict::Allowed,
            _ => Self::verdict(db, ctx, "", "", Permission::Control, &[]) == Verdict::Allowed,
        }
    }

    /// Permissao de escopo de servidor (sysadmin, papeis fixos e GRANT/DENY de servidor).
    fn server_perm(&self, login_key: &str, perm: Permission, object: Option<&str>) -> bool {
        let Some(login) = self.logins.get(login_key) else {
            return false;
        };
        self.server_perm_for_roles(login_key, &login.server_roles, perm, object)
    }

    fn server_perm_for_roles(&self, login_key: &str, roles: &BTreeSet<String>, perm: Permission, object: Option<&str>) -> bool {
        if roles.contains("sysadmin") {
            return true;
        }
        let mut granted = matches!(
            (perm, ()),
            (Permission::ConnectSql, _) | (Permission::ViewAnyDatabase, _)
        );
        let has = |r: &str| roles.contains(r);
        if (has("dbcreator")
            && matches!(
                perm,
                Permission::CreateAnyDatabase | Permission::CreateDatabase | Permission::AlterAnyDatabase
            ))
            || (has("securityadmin") && matches!(perm, Permission::AlterAnyLogin | Permission::CreateLogin))
            || (has("serveradmin")
                && matches!(
                    perm,
                    Permission::AlterSettings
                        | Permission::ViewServerState
                        | Permission::AlterAnyEndpoint
                        | Permission::CreateEndpoint
                        | Permission::AlterResources
                        | Permission::AlterServerState
                        | Permission::Shutdown
                ))
            || (has("processadmin") && matches!(perm, Permission::AlterServerState | Permission::AlterAnyConnection))
            || (has("setupadmin") && matches!(perm, Permission::AlterAnyLinkedServer))
            || (has("bulkadmin") && matches!(perm, Permission::AdministerBulkOperations))
            || (has("diskadmin") && matches!(perm, Permission::AlterResources))
        {
            granted = true;
        }
        let mut denied = false;
        for e in &self.server_permissions {
            if !(e.grantee == login_key || e.grantee == "public" || roles.contains(&e.grantee)) || !e.permission.covers(perm) {
                continue;
            }
            if let Some(o) = object {
                if e.object.as_deref().is_some_and(|eo| eo != o) {
                    continue;
                }
            } else if e.object.is_some() {
                continue;
            }
            match e.state {
                PermissionState::Deny => denied = true,
                PermissionState::Grant | PermissionState::GrantWithGrantOption => granted = true,
                PermissionState::Revoke => (),
            }
        }
        granted && !denied
    }
}

/// SEC: opcoes de ALTER LOGIN / CREATE LOGIN alem da senha.
#[derive(Debug, Clone, Default)]
pub struct LoginOpts {
    pub password: Option<String>,
    pub old_password: Option<String>,
    pub default_db: Option<String>,
    pub check_policy: Option<bool>,
    pub check_expiration: Option<bool>,
    pub must_change: bool,
    pub enable: Option<bool>,
    pub unlock: bool,
    pub new_name: Option<String>,
}

/// SEC: especificacao de um securavel em GRANT/DENY/REVOKE de banco.
#[derive(Debug, Clone)]
pub struct PermSpec {
    pub class: PermClass,
    pub object: Option<String>,
    pub columns: Vec<String>,
    pub permission: Permission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermVerb {
    Grant { with_grant_option: bool },
    Deny { cascade: bool },
    Revoke { cascade: bool, grant_option_for: bool },
}

impl PermVerb {
    fn audit_action(self) -> &'static str {
        match self {
            Self::Grant { .. } => "GRANT",
            Self::Deny { .. } => "DENY",
            Self::Revoke { grant_option_for: true, .. } => "REVOKE GRANT OPTION FOR",
            Self::Revoke { .. } => "REVOKE",
        }
    }

    fn revoke_option_action(downgraded: bool, removed: bool) -> &'static str {
        match (downgraded, removed) {
            (true, true) => "REVOKE GRANT OPTION FOR; REVOKE",
            (true, false) => "REVOKE GRANT OPTION FOR",
            (false, true) => "REVOKE",
            (false, false) => "REVOKE GRANT OPTION FOR (NO CHANGE)",
        }
    }
}

/// Concedentes que perderam a opção neste escopo. Um ciclo só fica de pé se
/// ainda for alcançável a partir de uma concessão independente.
fn lost_grantors<'a>(root: &'a str, deny: bool, options: impl Iterator<Item = (&'a str, &'a str)>) -> BTreeSet<&'a str> {
    let mut outgoing = BTreeMap::<_, Vec<_>>::new();
    let mut incoming = Vec::new();
    for (grantor, grantee) in options {
        outgoing.entry(grantor).or_default().push(grantee);
        incoming.push((grantor, grantee));
    }
    let walk = |mut pending: Vec<&'a str>| {
        let mut seen = BTreeSet::new();
        while let Some(user) = pending.pop() {
            if seen.insert(user) {
                pending.extend(outgoing.get(user).into_iter().flatten().copied().filter(|u| !deny || *u != root));
            }
        }
        seen
    };
    let mut affected = walk(vec![root]);
    let supported = walk(incoming.into_iter().filter_map(|(grantor, grantee)| {
        (!affected.contains(grantor) && (!deny || grantee != root)).then_some(grantee)
    }).collect());
    affected.retain(|grantor| !supported.contains(grantor));
    affected
}

fn require_cascade(cascade: bool) -> CasResult<()> {
    if !cascade {
        return Err(sql_err(4611, "To revoke or deny grantable privileges, specify the CASCADE option."));
    }
    Ok(())
}

/// SEC: linha de `sys.database_permissions` / `sys.server_permissions` (ids resolvidos pelo executor).
#[derive(Debug, Clone)]
pub struct PermRow {
    pub class: PermClass,
    pub server_scope: bool,
    pub object: Option<String>,
    pub column: Option<String>,
    pub grantee_id: i32,
    pub grantor_id: i32,
    pub grantor_is_owner: bool,
    pub permission: Permission,
    pub state: PermissionState,
}

/// SEC: linha completa de `sys.database_principals`.
#[derive(Debug, Clone)]
pub struct DbPrincipalFull {
    pub name: String,
    pub principal_id: i32,
    pub type_code: &'static str,
    pub type_desc: &'static str,
    pub default_schema: Option<String>,
    pub owning_principal_id: Option<i32>,
    pub sid: Option<Vec<u8>>,
    pub fixed: bool,
    pub has_login: bool,
    pub created_at: DateTime<Utc>,
    pub modified_at: DateTime<Utc>,
}

/// SEC: estado (cabecalho 'state') do erro 18456 etc.
pub fn login_error_state(number: i32) -> u8 {
    if number == SQL_ERR_LOGIN_FAILED {
        8
    } else {
        1
    }
}

impl AuthManager {
    fn rd(&self) -> CasResult<std::sync::RwLockReadGuard<'_, AuthState>> {
        self.state
            .read()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))
    }

    fn wr(&self) -> CasResult<std::sync::RwLockWriteGuard<'_, AuthState>> {
        self.state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))
    }

    // ------------------------------------------------------------------ sessao

    fn sess(&self) -> std::sync::MutexGuard<'_, HashMap<u16, SessionSec>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn caller(&self, spid: u16, login: &str) -> Caller {
        let (as_user, as_db) = self.sess().get(&spid).and_then(|s| s.as_user.clone()).unzip();
        Caller { login: login.to_string(), as_user, as_db, as_principal_id: None }
    }

    pub fn original_login(&self, spid: u16, current: &str) -> String {
        self.sess()
            .get(&spid)
            .and_then(|s| s.original_login.clone())
            .unwrap_or_else(|| current.to_string())
    }

    pub fn end_session(&self, spid: u16) {
        self.sess().remove(&spid);
    }

    /// Entrada de módulo ou de `EXEC ('..')`: o contexto trocado lá dentro acaba junto. `run_as` é o usuário do `WITH EXECUTE AS`,
    /// `(quem chama, banco, usuário)`. Devolve a marca para `end_module` e o login efetivo, se mudou.
    pub fn begin_module(&self, spid: u16, run_as: Option<(&Caller, &str, &str)>) -> CasResult<((usize, usize), Option<String>)> {
        let Some((caller, db, user)) = run_as else {
            let mut sessions = self.sess();
            let Some(s) = sessions.get_mut(&spid) else { return Ok(((0, 0), None)) };
            let base = s.stack.len();
            return Ok(((base, std::mem::replace(&mut s.floor, base)), None));
        };
        let (login, user) = self.rd()?.impersonation(caller, &normalize_ident(db), user, false)
            .ok_or_else(|| exec_as_user_error(user))?;
        let mut sessions = self.sess();
        let s = sessions.entry(spid).or_default();
        let base = s.stack.len();
        s.push(caller, Some((user, db.to_string())), false);
        Ok(((base, std::mem::replace(&mut s.floor, base + 1)), Some(login)))
    }

    /// Saída do módulo: desfaz o que ficou aberto nele. Devolve o login a restaurar.
    pub fn end_module(&self, spid: u16, (base, floor): (usize, usize)) -> Option<String> {
        let mut sessions = self.sess();
        let s = sessions.get_mut(&spid)?;
        s.floor = floor;
        let mut login = None;
        while s.stack.len() > base {
            login = s.pop();
        }
        login
    }

    /// `caller` pode criar no banco um módulo que executa como `user`?
    pub fn can_impersonate(&self, caller: &Caller, db: &str, user: &str) -> bool {
        self.rd().is_ok_and(|g| g.impersonation(caller, &normalize_ident(db), user, true).is_some())
    }

    /// Ha EXECUTE AS ativo (usuario impersonado ou login trocado)?
    pub fn has_exec_context(&self, spid: u16) -> bool {
        self.sess().get(&spid).is_some_and(|s| !s.stack.is_empty())
    }

    /// Empilha um EXECUTE AS. Devolve `(login_efetivo, usuario_impersonado)`.
    pub fn exec_as(
        &self,
        spid: u16,
        caller: &Caller,
        db: &str,
        user_target: bool,
        target: &str,
        no_revert: bool,
    ) -> CasResult<(String, Option<String>)> {
        let target_key = normalize_ident(target);
        let guard = self.rd()?;
        let (new_login, new_user) = if user_target {
            let (login, user) = guard.impersonation(caller, &normalize_ident(db), target, true)
                .ok_or_else(|| exec_as_user_error(target))?;
            (login, Some(user))
        } else {
            let Some(trec) = guard.logins.get(&target_key) else {
                return Err(exec_as_login_error(target));
            };
            // o usuário assumido não leva os direitos de servidor do login: como dbo, o dono do banco virava o próprio sa
            if !guard.may_impersonate_login(caller, &target_key) {
                return Err(exec_as_login_error(target));
            }
            (trec.name.clone(), None)
        };
        drop(guard);
        let mut sessions = self.sess();
        let s = sessions.entry(spid).or_default();
        s.push(caller, new_user.clone().map(|user| (user, db.to_string())), no_revert);
        Ok((new_login, new_user))
    }

    /// Desempilha um EXECUTE AS. `None` = nada a reverter (ou WITH NO REVERT).
    pub fn revert(&self, spid: u16) -> Option<String> {
        let mut sessions = self.sess();
        let s = sessions.get_mut(&spid)?;
        if s.stack.len() <= s.floor || s.stack.last().is_none_or(|c| c.no_revert) {
            return None;
        }
        s.pop()
    }

    // -------------------------------------------------------------- autorizacao

    /// Usuario de banco do chamador em `db` (`dbo`, o usuario mapeado, `guest`), ou `None` sem acesso.
    pub fn current_db_user(&self, caller: &Caller, db: &str) -> Option<String> {
        let guard = self.rd().ok()?;
        let ctx = guard.resolve_ctx(caller, &normalize_ident(db))?;
        let dbs = guard.db_view(&normalize_ident(db));
        dbs.users
            .get(&ctx.user)
            .map(|u| u.name.clone())
            .or_else(|| (ctx.user == "guest").then(|| "guest".to_string()))
            .or(Some(ctx.user))
    }

    /// O chamador consegue acessar o banco (USE / login com banco default)?
    pub fn check_db_access(&self, caller: &Caller, db: &str) -> CasResult<()> {
        let guard = self.rd()?;
        if guard
            .resolve_ctx(caller, &normalize_ident(db))
            .is_some()
        {
            Ok(())
        } else {
            Err(db_access_error(&caller.login, db))
        }
    }

    pub fn is_sysadmin_caller(&self, caller: &Caller) -> bool {
        caller.as_user.is_none()
            && self
                .rd()
                .map(|g| g.login_is_sysadmin(&normalize_ident(&caller.login)))
                .unwrap_or(false)
    }

    /// `dbo`/db_owner/sysadmin no banco (sem excecao por DENY).
    pub fn is_dbo(&self, caller: &Caller, db: &str) -> bool {
        let Ok(guard) = self.rd() else { return false };
        guard
            .resolve_ctx(caller, &normalize_ident(db))
            .is_some_and(|c| c.dbo)
    }

    /// Verificacao booleana (sem erro) de permissao sobre um objeto/schema/banco.
    pub fn can(
        &self,
        caller: &Caller,
        db: &str,
        schema: Option<&str>,
        name: Option<&str>,
        perm: Permission,
        cols: &[String],
    ) -> Verdict {
        let Ok(guard) = self.rd() else { return Verdict::Denied };
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else {
            return Verdict::Denied;
        };
        let dbs = guard.db_view(&db_key);
        // Sem schema nem nome a pergunta é do banco: as concessões no schema `dbo` não valem.
        let schema = schema.map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| if name.is_some() { "dbo".to_string() } else { String::new() });
        let name = name.map(|s| s.to_ascii_lowercase()).unwrap_or_default();
        AuthState::verdict(&dbs, &ctx, &schema, &name, perm, cols)
    }

    /// TAKE OWNERSHIP sobre um schema. Como no SQL Server, o GRANT de TAKE OWNERSHIP no banco não desce ao schema.
    pub fn can_take_schema(&self, caller: &Caller, db: &str, schema: &str) -> bool {
        let Ok(guard) = self.rd() else { return false };
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else { return false };
        let mut probe = guard.db_view(&db_key).into_owned();
        probe.permissions.retain(|p| {
            p.class != PermClass::Database || p.permission != Permission::TakeOwnership || p.state == PermissionState::Deny
        });
        AuthState::verdict(&probe, &ctx, &schema.to_ascii_lowercase(), "", Permission::TakeOwnership, &[]) == Verdict::Allowed
    }

    /// Colunas com esta permissão efetiva, usando a mesma decisão do executor.
    pub fn permitted_columns<'a>(&self, caller: &Caller, (db, schema, name): (&str, &str, &str), perm: Permission, columns: &'a [String]) -> Vec<&'a str> {
        let Ok(guard) = self.rd() else { return Vec::new() };
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else { return Vec::new() };
        let dbs = guard.db_view(&db_key);
        let (schema, name) = (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
        columns.iter().filter(|column| AuthState::verdict(&dbs, &ctx, &schema, &name, perm, std::slice::from_ref(column)) == Verdict::Allowed)
            .map(String::as_str).collect()
    }

    /// Autoriza acesso a um objeto (SELECT/INSERT/UPDATE/DELETE/EXECUTE/REFERENCES/ALTER...).
    /// Erros: 916 (sem acesso ao banco), 229 (objeto), 230 (coluna).
    pub fn authorize_object(
        &self,
        caller: &Caller,
        db: &str,
        schema: &str,
        name: &str,
        perm: Permission,
        cols: &[String],
    ) -> CasResult<()> {
        let guard = self.rd()?;
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else {
            return Err(db_access_error(&caller.login, db));
        };
        let dbs = guard.db_view(&db_key);
        match AuthState::verdict(&dbs, &ctx, &schema.to_ascii_lowercase(), &name.to_ascii_lowercase(), perm, cols) {
            Verdict::Allowed => Ok(()),
            Verdict::Denied => Err(sql_err(
                229,
                format!(
                    "The {} permission was denied on the object '{}', database '{}', schema '{}'.",
                    perm, name, db, schema
                ),
            )),
            Verdict::DeniedColumn(c) => Err(sql_err(
                230,
                format!(
                    "The {} permission was denied on the column '{}' of the object '{}', database '{}', schema '{}'.",
                    perm, c, name, db, schema
                ),
            )),
        }
    }

    /// Autoriza uma permissao de escopo de banco (CREATE TABLE, BACKUP DATABASE...). Erro 262.
    pub fn authorize_database(&self, caller: &Caller, db: &str, perm: Permission) -> CasResult<()> {
        let guard = self.rd()?;
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else {
            return Err(db_access_error(&caller.login, db));
        };
        let dbs = guard.db_view(&db_key);
        match AuthState::verdict(&dbs, &ctx, "", "", perm, &[]) {
            Verdict::Allowed => Ok(()),
            _ => Err(sql_err(262, format!("{} permission denied in database '{}'.", perm, db))),
        }
    }

    /// Permissao ALTER no schema (necessaria para criar objetos nele). Erro 2760.
    pub fn authorize_schema_alter(&self, caller: &Caller, db: &str, schema: &str) -> CasResult<()> {
        let guard = self.rd()?;
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else {
            return Err(db_access_error(&caller.login, db));
        };
        let dbs = guard.db_view(&db_key);
        // O "objeto" aqui e o proprio schema: entradas de escopo Schema/Database aplicam.
        let probe = DatabaseSecurity {
            permissions: dbs
                .permissions
                .iter()
                .filter(|p| p.class != PermClass::Object)
                .cloned()
                .collect(),
            ..dbs.clone().into_owned()
        };
        match AuthState::verdict(&probe, &ctx, &schema.to_ascii_lowercase(), "", Permission::Alter, &[]) {
            Verdict::Allowed => Ok(()),
            _ => Err(sql_err(
                2760,
                format!(
                    "The specified schema name \"{}\" either does not exist or you do not have permission to use it.",
                    schema
                ),
            )),
        }
    }

    /// Autoriza uma permissão sobre um serviço (`SEND`...) ou um assembly. Erros: 916 e 229.
    /// O dono do objeto (`AUTHORIZATION`) fica no catálogo: quem chama o confere antes.
    pub fn authorize_securable(&self, caller: &Caller, db: &str, class: PermClass, object: &str, perm: Permission) -> CasResult<()> {
        self.authorize_owned(caller, db, class, object, perm, None)
    }

    /// Como `authorize_securable`, mas o `owner` (no tipo, o dono do schema) vale como concessão; DENY prevalece.
    pub fn authorize_owned(&self, caller: &Caller, db: &str, class: PermClass, object: &str, perm: Permission, owner: Option<i32>) -> CasResult<()> {
        if class.securable_prefix().is_none() {
            return Err(CasError::Invalid(format!("unsupported securable class: {}", class.desc())));
        }
        let guard = self.rd()?;
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else {
            return Err(db_access_error(&caller.login, db));
        };
        let dbs = guard.db_view(&db_key);
        let owns = owner.is_some() && ctx.effective.iter().any(|principal| dbs.principal_id(principal) == owner);
        let (granted, denied) = AuthState::securable_state(&dbs, &ctx, class, object, perm);
        if ctx.sysadmin || ctx.dbo || ((granted || owns) && !denied) {
            Ok(())
        } else {
            Err(sql_err(229, format!("The {} permission was denied on the object '{}', database '{}', schema 'dbo'.", perm, object, db)))
        }
    }

    /// Um diálogo sem credenciais no destino só tem os direitos de `public`.
    pub fn authorize_anonymous_broker_send(&self, db: &str, service: &str) -> CasResult<()> {
        let guard = self.rd()?;
        let dbs = guard.db_view(&normalize_ident(db));
        let ctx = Ctx { sysadmin: false, dbo: false, control: false, user: "public".into(), effective: BTreeSet::from(["public".into()]) };
        if !AuthState::securable_verdict(&dbs, &ctx, PermClass::Database, "", Permission::Connect) {
            return Err(sql_err(916, "A função public não tem CONNECT no destino do diálogo."));
        }
        if !AuthState::securable_verdict(&dbs, &ctx, PermClass::Service, service, Permission::Send) {
            return Err(sql_err(229, "A função public não tem SEND no serviço de destino."));
        }
        Ok(())
    }

    /// Permissao de servidor do login (sem erro).
    pub fn has_server_permission(&self, caller: &Caller, perm: Permission) -> bool {
        if caller.as_user.is_some() {
            return false;
        }
        self.rd()
            .map(|g| g.server_perm(&normalize_ident(&caller.login), perm, None))
            .unwrap_or(false)
    }

    /// CREATE DATABASE: sysadmin, dbcreator ou CREATE ANY DATABASE. Erro 262.
    pub fn authorize_create_database(&self, caller: &Caller) -> CasResult<()> {
        if self.has_server_permission(caller, Permission::CreateAnyDatabase) {
            Ok(())
        } else {
            Err(sql_err(262, "CREATE DATABASE permission denied in database 'master'."))
        }
    }

    /// Marca de TDE do banco (estado apenas; o motor não cifra páginas, por isso `SET ENCRYPTION ON` é recusado antes daqui).
    pub fn set_database_encryption(&self, db: &str, on: bool) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let mut guard = self.wr()?;
        let now = det::now_utc();
        let dbs = guard
            .databases
            .entry(db_key)
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.encrypted = on;
        dbs.encryption_changed = Some(now);
        self.persist_state_locked(&mut guard)
    }

    /// Bancos com a marca de TDE, gravada só por versões que a aceitavam sem cifrar: `(nome, ultima_alteracao)`.
    pub fn encrypted_databases(&self) -> Vec<(String, DateTime<Utc>)> {
        self.rd()
            .map(|g| {
                g.databases
                    .iter()
                    .filter(|(_, d)| d.encrypted)
                    .map(|(k, d)| (k.clone(), d.encryption_changed.unwrap_or_else(Utc::now)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Registra o dono (dbo) de um banco recem-criado.
    pub fn set_database_owner(&self, db: &str, owner_login: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let mut guard = self.wr()?;
        let now = det::now_utc();
        let owner_name = guard
            .logins
            .get(&normalize_ident(owner_login))
            .map(|l| l.name.clone())
            .unwrap_or_else(|| owner_login.to_string());
        let dbs = guard
            .databases
            .entry(db_key)
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.owner_login = owner_name.clone();
        if let Some(u) = dbs.users.get_mut("dbo") {
            u.login_name = normalize_ident(&owner_name);
        }
        self.persist_state_locked(&mut guard)
    }

    /// ALTER AUTHORIZATION ON DATABASE e `sp_changedbowner`: exige TAKE OWNERSHIP no banco e poder assumir o login que o recebe.
    pub fn change_database_owner(&self, caller: &Caller, db: &str, login: &str) -> CasResult<()> {
        let missing = |kind: &str, name: &str| sql_err(15151, format!("Cannot find the {kind} '{name}', because it does not exist or you do not have permission."));
        let (db_key, login_key) = (normalize_ident(db), normalize_ident(login));
        let mut state = self.wr()?;
        let mut guard = state.clone();
        let allowed = guard.resolve_ctx(caller, &db_key).is_some_and(|ctx| {
            matches!(AuthState::verdict(&guard.db_view(&db_key), &ctx, "", "", Permission::TakeOwnership, &[]), Verdict::Allowed)
        });
        if !allowed {
            return Err(missing("database", db));
        }
        if matches!(db_key.as_str(), "master" | "model" | "tempdb") {
            return Err(sql_err(15109, "Cannot change the owner of the master, model, tempdb or distribution database."));
        }
        if !guard.may_impersonate_login(caller, &login_key) {
            return Err(missing("principal", login));
        }
        let Some(record) = guard.logins.get(&login_key) else {
            return Err(if guard.server_roles.contains_key(&login_key) {
                sql_err(15353, "An entity of type database cannot be owned by a role, a group, an approle, or by principals mapped to certificates or asymmetric keys.")
            } else {
                missing("principal", login)
            });
        };
        if guard.db_view(&db_key).users.iter().any(|(key, user)| key != "dbo" && user.matches_login(&login_key, Some(record))) {
            return Err(sql_err(15110, "The proposed new database owner is already a user or aliased in the database."));
        }
        let name = record.name.clone();
        let dbs = guard.databases.entry(db_key.clone()).or_insert_with(|| DatabaseSecurity::new_bootstrapped(det::now_utc()));
        dbs.owner_login = name.clone();
        if let Some(dbo) = dbs.users.get_mut("dbo") {
            dbo.login_name = login_key;
        }
        self.persist_state_locked(&mut guard)?;
        *state = guard;
        drop(state);
        self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: caller.login.clone(),
            action: "CHANGE_DATABASE_OWNER".to_string(),
            target: Some(name),
            database: Some(db_key),
        })
    }

    pub fn database_owner(&self, db: &str) -> String {
        self.rd()
            .map(|g| g.db_view(&normalize_ident(db)).owner_login.clone())
            .unwrap_or_else(|_| "sa".to_string())
    }

    /// Remove a seguranca de um banco apagado (usuarios, papeis e permissoes).
    pub fn drop_database_security(&self, db: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        if db_key == "master" {
            return Ok(());
        }
        let mut guard = self.wr()?;
        if guard.databases.remove(&db_key).is_some() {
            self.persist_state_locked(&mut guard)?;
        }
        Ok(())
    }

    /// Renomeia a seguranca de um banco (ALTER DATABASE ... MODIFY NAME) criado em `created_at_ms`.
    pub fn rename_database_security(&self, old: &str, new: &str, created_at_ms: i64) -> CasResult<SecurityRename> {
        let (old, new) = (normalize_ident(old), normalize_ident(new));
        let mut guard = self.wr()?;
        // Versões anteriores deixavam a segurança no nome antigo. O CREATE DATABASE grava o banco e a segurança dele no mesmo
        // comando: entre os dois registros, o do próprio banco é o que nasceu com ele. Sem essa prova, vale o do nome atual.
        // ponytail: banco restaurado na 0.2.0 só ganhava o registro no primeiro usuário e fica sem prova; um id do banco no
        // registro resolveria, se um dia for preciso.
        let born_together = |key: &str| {
            let age = guard.databases.get(key)?.users.get("dbo")?.created_at.timestamp_millis() - created_at_ms;
            (0..=5_000).contains(&age).then_some(age)
        };
        if born_together(&new).is_some_and(|age| born_together(&old).is_none_or(|current| age < current)) {
            return Ok(SecurityRename::Original);
        }
        // Banco sem segurança própria foi renomeado por versão anterior: se o nome volta, a que ficou nele vale.
        let Some(moved) = guard.databases.remove(&old) else { return Ok(SecurityRename::Adopted) };
        // O que houver no nome novo é sobra de um banco que não existe mais.
        guard.databases.insert(new.clone(), moved);
        self.persist_state_locked(&mut guard).map(|()| SecurityRename::Moved)
    }

    // ---------------------------------------------------- permissões de um securável
    // Elas são guardadas pelo nome. O DROP não as apaga: quem cria, renomeia ou transfere para o nome limpa a sobra.

    /// Usuários, papéis e membros, sem o contador de IDs: uma identidade descartada nunca é reutilizada.
    pub fn principal_image(&self, db: &str) -> CasResult<String> {
        let guard = self.rd()?;
        let key = normalize_ident(db);
        let dbs = guard.db_view(&key);
        let logins = dbs.users.values().filter_map(|u| guard.logins.get(&u.login_name)
            .map(|login| (u.login_name.clone(), login.principal_id))).collect();
        Ok(serde_json::to_string(&PrincipalImage { db: key, users: dbs.users.clone(), roles: dbs.roles.clone(), logins })?)
    }

    /// Securáveis cujas permissões podem sair no DROP deste usuário ou papel.
    pub fn principal_permission_targets(&self, db: &str, class: PermClass, principal: &str) -> CasResult<BTreeSet<(PermClass, String)>> {
        let guard = self.rd()?;
        let principal = normalize_ident(principal);
        let dbs = guard.db_view(&normalize_ident(db));
        Ok(dbs.principal_permissions(class, &principal).map(|p| {
            let object = p.object.as_deref().unwrap_or_default();
            let object = if p.class == PermClass::Object && !object.contains('.') { format!("dbo.{object}") } else { object.into() };
            (p.class, object)
        }).collect())
    }

    /// O securável também pode estar numa imagem de REVOKE ainda não confirmado, mesmo sem permissão no estado atual.
    pub fn principal_permission_undo_target(image: &str, db: &str, class: PermClass, principal: &str, id: Option<i32>) -> Option<(PermClass, String)> {
        let image: PermissionImage = serde_json::from_str(image).ok()?;
        if !image.db.eq_ignore_ascii_case(db) { return None; }
        let principal = normalize_ident(principal);
        let same = |name: &str| name == principal || id.is_some_and(|id| image.ids.as_ref().and_then(|ids| ids.get(name)) == Some(&id));
        (image.entries.iter().any(|p| same(&p.grantee) || same(&p.grantor))
            || (class == image.class && image.object == principal)).then_some((image.class, image.object))
    }

    /// Só leva o hash da senha do login `secret`: é o único que o comando pode mudar ou apagar.
    pub fn server_image(&self, secret: Option<&str>, owner_db: Option<&str>) -> CasResult<String> {
        let guard = self.rd()?;
        let secret = secret.map(normalize_ident);
        let db = owner_db.map(normalize_ident);
        let id = |name: &str| guard.logins.get(&normalize_ident(name)).map(|login| login.principal_id);
        let mut server_logins = guard.logins.clone();
        for (key, login) in &mut server_logins {
            if secret.as_ref() != Some(key) { login.password_hash = None; }
        }
        Ok(serde_json::to_string(&ServerImage {
            owner: db.as_ref().and_then(|db| id(&guard.databases.get(db)?.owner_login)),
            db,
            server_logins,
            server_roles: guard.server_roles.clone(),
            server_permissions: guard.server_permissions.clone(),
            links: guard.databases.iter().flat_map(|(db, sec)| sec.users.values()
                .filter_map(move |u| Some((db.clone(), u.principal_id, id(&u.login_name)?, u.windows_sid_hex.clone())))).collect(),
        })?)
    }

    /// Quem não tem papel, permissão nem papel próprio no servidor não muda membros nem permissões dele.
    pub fn has_server_authority(&self, caller: &Caller) -> bool {
        let key = normalize_ident(&caller.login);
        self.rd().is_ok_and(|g| g.logins.get(&key).is_some_and(|l| l.server_roles.iter().any(|r| r != "public"))
            || g.server_permissions.iter().any(|p| (p.grantee == key || p.grantee == "public") && p.state != PermissionState::Deny
                && (p.permission != Permission::ConnectSql || p.state == PermissionState::GrantWithGrantOption))
            || g.server_roles.values().any(|r| normalize_ident(&r.owner_login) == key))
    }

    /// Tentativas de senha e bloqueio mudam fora da transação e não voltam. O contador de IDs também não.
    fn restore_server(&self, mut image: ServerImage) -> CasResult<()> {
        let mut guard = self.wr()?;
        let mut next = guard.clone();
        let current: BTreeMap<_, _> = next.logins.values().map(|l| (l.principal_id, l)).collect();
        for login in image.server_logins.values_mut() {
            let Some(now) = current.get(&login.principal_id) else { continue };
            (login.failed_attempts, login.locked_until) = (now.failed_attempts, now.locked_until);
            if login.password_hash.is_none() { login.password_hash.clone_from(&now.password_hash); }
        }
        let before: BTreeMap<_, _> = next.logins.iter().map(|(key, l)| (key.clone(), l.principal_id)).collect();
        let restored: BTreeMap<_, _> = image.server_logins.iter().map(|(key, l)| (l.principal_id, (key, &l.name))).collect();
        // Os vínculos seguem o ID do login: o nome pode voltar, e o login criado na transação some.
        for (db, dbs) in &mut next.databases {
            let id = if image.db.as_ref() == Some(db) { image.owner } else { before.get(&normalize_ident(&dbs.owner_login)).copied() };
            if let Some(id) = id {
                dbs.owner_login = restored.get(&id).map_or_else(default_owner, |(_, name)| (*name).clone());
                if let Some(dbo) = dbs.users.get_mut("dbo") { dbo.login_name = normalize_ident(&dbs.owner_login); }
            }
            for (_, u) in dbs.users.iter_mut().filter(|(key, _)| *key != "dbo") {
                let Some(id) = before.get(&u.login_name) else { continue };
                if let Some((key, _)) = restored.get(id) {
                    u.login_name.clone_from(key);
                } else {
                    u.login_name.clear();
                    u.windows_sid_hex.clear();
                }
            }
        }
        for (db, user, id, sid) in &image.links {
            let (Some(dbs), Some((key, _))) = (next.databases.get_mut(db), restored.get(id)) else { continue };
            if let Some(u) = dbs.users.values_mut().find(|u| u.principal_id == *user && u.login_name.is_empty()) {
                u.login_name.clone_from(key);
                u.windows_sid_hex.clone_from(sid);
            }
        }
        next.logins = image.server_logins;
        next.server_roles = image.server_roles;
        next.server_permissions = image.server_permissions;
        self.persist_state_locked(&mut next)?;
        *guard = next;
        Ok(())
    }

    fn restore_principals(&self, mut image: PrincipalImage) -> CasResult<()> {
        let mut guard = self.wr()?;
        let AuthState { databases, logins, .. } = &mut *guard;
        let Some(dbs) = databases.get_mut(&image.db) else { return Ok(()) };
        // Outra sessão pode ter removido ou recriado o login. Nunca devolva um vínculo a outro login com o nome anterior.
        let logins: BTreeMap<_, _> = logins.iter().map(|(name, login)| (login.principal_id, name)).collect();
        for u in image.users.values_mut() {
            if u.login_name.is_empty() { continue; }
            if let Some(name) = image.logins.get(&u.login_name).and_then(|id| logins.get(id)) {
                u.login_name.clone_from(name);
            } else {
                u.login_name.clear();
                u.windows_sid_hex.clear();
            }
        }
        let names: BTreeMap<_, _> = image.users.iter().map(|(name, user)| (user.principal_id, name))
            .chain(image.roles.iter().map(|(name, role)| (role.principal_id, name))).collect();
        let permissions = std::mem::take(&mut dbs.permissions);
        let remap = |name: &mut String| {
            if name.is_empty() || name == "guest" { return true; }
            let Some(before) = dbs.principal_id(name).and_then(|id| names.get(&id)) else { return false };
            name.clone_from(before);
            true
        };
        dbs.permissions = permissions.into_iter().filter_map(|mut p| {
            if !remap(&mut p.grantee) || !remap(&mut p.grantor) { return None; }
            if matches!(p.class, PermClass::User | PermClass::Role) && p.object.as_mut().is_some_and(|name| !remap(name)) {
                return None;
            }
            Some(p)
        }).collect();
        dbs.users = image.users;
        dbs.roles = image.roles;
        if let Some(dbo) = dbs.users.get_mut("dbo") {
            dbo.login_name = normalize_ident(&dbs.owner_login);
        }
        self.persist_state_locked(&mut guard)
    }

    /// `edit` diz se mudou algo. Sem conseguir gravar, a memória volta ao que era.
    fn edit_permissions(&self, db: &str, edit: impl FnOnce(&mut DatabaseSecurity) -> bool) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let mut guard = self.wr()?;
        let Some(dbs) = guard.databases.get_mut(&db_key) else { return Ok(()) };
        if !edit(dbs) {
            return Ok(());
        }
        self.persist_state_locked(&mut guard)
    }

    /// Permissões do securável agora, para o ROLLBACK e a recuperação.
    pub fn permission_image(&self, db: &str, class: PermClass, object: &str) -> CasResult<String> {
        let guard = self.rd()?;
        let db_key = normalize_ident(db);
        let dbs = guard.db_view(&db_key);
        let entries: Vec<_> = dbs.permissions.iter().filter(|p| p.is_on(class, object)).cloned().collect();
        let ids = entries.iter().flat_map(|p| [&p.grantee, &p.grantor])
            .filter_map(|name| dbs.principal_id(name).map(|id| (name.clone(), id))).collect();
        let object = if class == PermClass::Service { object.to_string() } else { object.to_ascii_lowercase() };
        Ok(serde_json::to_string(&PermissionImage { db: db.to_string(), class, object, entries, ids: Some(ids) })?)
    }

    /// Volta à imagem. Quem recebeu a permissão e foi removido do banco nesse meio tempo não volta.
    pub fn restore_permissions(&self, image: &str) -> CasResult<()> {
        let image = match serde_json::from_str(image)? {
            SecurityImage::Permissions(image) => image,
            SecurityImage::Principals(image) => return self.restore_principals(image),
            SecurityImage::Server(image) => return self.restore_server(image),
        };
        self.edit_permissions(&image.db, |dbs| {
            dbs.permissions.retain(|p| !p.is_on(image.class, &image.object));
            let restored_name = |name: &str| {
                let Some(ids) = &image.ids else {
                    return (name == "guest" || dbs.has_principal(name)).then(|| name.to_owned());
                };
                let Some(id) = ids.get(name) else { return (name == "guest").then(|| name.to_owned()); };
                dbs.users.iter().find(|(_, u)| u.principal_id == *id).map(|(key, _)| key)
                    .or_else(|| dbs.roles.iter().find(|(_, r)| r.principal_id == *id).map(|(key, _)| key)).cloned()
            };
            let back: Vec<_> = image.entries.into_iter().filter_map(|mut p| {
                p.grantee = restored_name(&p.grantee)?;
                p.grantor = restored_name(&p.grantor).unwrap_or_default();
                Some(p)
            }).collect();
            dbs.permissions.extend(back);
            true
        })
    }

    pub fn has_permissions(&self, db: &str, class: PermClass, object: &str) -> bool {
        self.rd().is_ok_and(|g| g.db_view(&normalize_ident(db)).permissions.iter().any(|p| p.is_on(class, object)))
    }

    pub fn clear_permissions(&self, db: &str, class: PermClass, object: &str) -> CasResult<()> {
        self.edit_permissions(db, |dbs| {
            let len = dbs.permissions.len();
            dbs.permissions.retain(|p| !p.is_on(class, object));
            dbs.permissions.len() != len
        })
    }

    /// O nome novo fica com as permissões do antigo, e só com elas.
    pub fn copy_object_permissions(&self, db: &str, from: &str, to: &str) -> CasResult<()> {
        self.edit_permissions(db, |dbs| {
            let mut copies: Vec<_> = dbs.permissions.iter().filter(|p| p.is_on(PermClass::Object, from)).cloned().collect();
            copies.iter_mut().for_each(|p| p.object = Some(to.to_ascii_lowercase()));
            let len = dbs.permissions.len();
            dbs.permissions.retain(|p| !p.is_on(PermClass::Object, to));
            let changed = dbs.permissions.len() != len || !copies.is_empty();
            dbs.permissions.extend(copies);
            changed
        })
    }

    /// Com `also`, o que vale para `column` passa a valer também para ela; sem, a coluna sai das permissões.
    pub fn change_column_permissions(&self, db: &str, object: &str, column: &str, also: Option<&str>) -> CasResult<()> {
        let column = column.to_ascii_lowercase();
        self.edit_permissions(db, |dbs| {
            let mut changed = false;
            for p in dbs.permissions.iter_mut().filter(|p| p.is_on(PermClass::Object, object) && p.columns.contains(&column)) {
                match also {
                    Some(also) => p.columns.push(also.to_ascii_lowercase()),
                    None => p.columns.retain(|c| *c != column),
                }
                changed = true;
            }
            dbs.permissions.retain(|p| !(p.col_scoped && p.columns.is_empty()));
            changed
        })
    }

    /// Objetos (`schema.nome`), schemas, serviços e assemblies que têm alguma permissão guardada.
    pub fn permission_names(&self, db: &str) -> Vec<(PermClass, String)> {
        let Ok(guard) = self.rd() else { return Vec::new() };
        let dbs = guard.db_view(&normalize_ident(db));
        let names = |class: PermClass| -> BTreeSet<String> {
            dbs.permissions.iter().filter(|p| p.class == class).filter_map(|p| p.object.clone())
                .map(|name| if class == PermClass::Object && !name.contains('.') { format!("dbo.{name}") } else { name }).collect()
        };
        [PermClass::Object, PermClass::Schema, PermClass::Service, PermClass::Assembly, PermClass::Contract, PermClass::MessageType, PermClass::Type]
            .into_iter().flat_map(|class| names(class).into_iter().map(move |name| (class, name))).collect()
    }

    /// Aplica o destino das permissões de cada nome. Devolve os GRANT retirados, como comandos.
    pub fn settle_permissions(&self, db: &str, fates: &[(PermClass, String, PermissionFate)]) -> CasResult<Vec<String>> {
        let mut lost = Vec::new();
        self.edit_permissions(db, |dbs| {
            let mut changed = false;
            for mut p in std::mem::take(&mut dbs.permissions) {
                let fate = fates.iter().find(|(class, name, _)| p.is_on(*class, name));
                let gone = match fate {
                    Some((_, name, PermissionFate::Belongs(to))) => {
                        if name != to {
                            p.object = Some(to.clone());
                            changed = true;
                        }
                        false
                    }
                    Some((.., PermissionFate::Doubt)) if p.state.is_grant() => {
                        lost.push(p.grant_statement());
                        true
                    }
                    Some((.., PermissionFate::Discard)) => true,
                    _ => false,
                };
                changed |= gone;
                if !gone {
                    dbs.permissions.push(p);
                }
            }
            changed
        })?;
        Ok(lost)
    }

    /// O chamador pode conceder? Conferido antes de travar o nome do objeto.
    pub fn may_grant(&self, caller: &Caller, db: &str, spec: &PermSpec) -> bool {
        self.may_grant_on(caller, db, spec, 1)
    }

    pub fn may_grant_on(&self, caller: &Caller, db: &str, spec: &PermSpec, owner: i32) -> bool {
        self.rd().is_ok_and(|g| self.can_grant(&g, caller, &normalize_ident(db), spec, owner, false))
    }

    /// No servidor: o chamador pode conceder `perm`? Com só a opção de concessão, o DENY fica de fora.
    pub fn may_grant_server(&self, caller: &Caller, perm: Permission, object_login: Option<&str>, deny: bool) -> bool {
        let login = normalize_ident(&caller.login);
        let obj = object_login.map(normalize_ident);
        caller.as_user.is_none() && self.rd().is_ok_and(|g| g.server_perm(&login, Permission::ControlServer, None)
            || (!deny && g.server_permissions.iter().any(|p| p.permission == perm && p.object == obj && p.grantee == login
                && p.state == PermissionState::GrantWithGrantOption)))
    }

    pub fn grant_denied(db: &str, spec: &PermSpec) -> CasError {
        if spec.class == PermClass::Database {
            return sql_err(15247, "User does not have permission to perform this action.");
        }
        let what = spec.object.as_deref().unwrap_or(db);
        let what = if spec.class == PermClass::Object { what.split_once('.').map_or(what, |(_, name)| name) } else { what };
        sql_err(15151, format!("Cannot find the object '{what}', because it does not exist or you do not have permission."))
    }

    // ---------------------------------------------------- GRANT / DENY / REVOKE

    /// Existe `perm` (WITH GRANT OPTION ou CONTROL) para o chamador poder conceder? dbo/db_owner/sysadmin/securityadmin sempre.
    fn can_grant(
        &self,
        guard: &AuthState,
        caller: &Caller,
        db_key: &str,
        spec: &PermSpec,
        owner: i32,
        deny: bool,
    ) -> bool {
        if legacy_023::ativo() { return self.can_grant_023(guard, caller, db_key, spec); }
        let Some(ctx) = guard.resolve_ctx(caller, db_key) else {
            return false;
        };
        if ctx.sysadmin || ctx.dbo {
            return true;
        }
        let dbs = guard.db_view(db_key);
        if ctx.effective.iter().any(|principal| dbs.principal_id(principal) == Some(owner)) { return true; }
        let object = spec.object.as_deref().unwrap_or("");
        let (schema, name) = match spec.class {
            PermClass::Object => object.split_once('.').unwrap_or(("dbo", object)),
            PermClass::Schema => (object, ""),
            _ => ("", ""),
        };
        let denied = match spec.class {
            class if class.securable_prefix().is_some() => AuthState::securable_state(&dbs, &ctx, class, object, spec.permission).1,
            PermClass::Role | PermClass::User => AuthState::verdict(&dbs, &ctx, schema, name, spec.permission, &spec.columns) == Verdict::Denied,
            _ => AuthState::verdict(&dbs, &ctx, schema, name, spec.permission, &spec.columns) != Verdict::Allowed,
        };
        if ctx.effective.contains("db_securityadmin") { return true; }
        if denied { return false; }
        ctx.control || AuthState::controls(&dbs, &ctx, spec)
            || (!deny && dbs.permissions.iter().any(|p| ctx.effective.contains(&p.grantee) && dbs.option_covers(p, spec)))
    }

    /// GRANT/DENY/REVOKE completo no escopo do banco. `grantor_as` = `AS principal`.
    pub fn apply_permission(
        &self,
        caller: &Caller,
        db: &str,
        grantee: &str,
        spec: &PermSpec,
        verb: PermVerb,
        grantor_as: Option<&str>,
    ) -> CasResult<()> {
        self.apply_permissions(caller, db, &[(grantee.to_string(), spec.clone())], verb, grantor_as)
    }

    pub fn apply_permissions(&self, caller: &Caller, db: &str, entries: &[(String, PermSpec)], verb: PermVerb, grantor_as: Option<&str>) -> CasResult<()> {
        self.apply_permissions_on(caller, db, entries, verb, grantor_as, 1)
    }

    pub fn apply_permissions_on(&self, caller: &Caller, db: &str, entries: &[(String, PermSpec)], verb: PermVerb, grantor_as: Option<&str>, owner: i32) -> CasResult<()> {
        let db_key = normalize_ident(db);
        // Política e eventos vão na mesma gravação; a exportação vem depois, já sem a trava do estado.
        let result = (|| {
            let mut guard = self.wr()?;
            let mut next = guard.clone();
            let mut events = Vec::with_capacity(entries.len());
            for (grantee, spec) in entries {
                let action = self.change_permission(&mut next, caller, &db_key, grantee, spec, (verb, grantor_as, owner))?;
                events.push(AuditEvent::PermissionChange {
                    timestamp: det::now_utc(), database: db_key.clone(), grantee: normalize_ident(grantee),
                    object: spec.object.clone(), permission: spec.permission, action: action.into(),
                });
            }
            self.queue_audit(&mut next, events.into_iter())?;
            self.persist_state_locked(&mut next)?;
            *guard = next;
            Ok(())
        })();
        // Também na recusa: com a fila cheia, é o que tenta esvaziá-la.
        self.export_pending();
        result
    }

    fn change_permission(&self, guard: &mut AuthState, caller: &Caller, db_key: &str, grantee: &str, spec: &PermSpec,
        (verb, grantor_as, owner): (PermVerb, Option<&str>, i32)) -> CasResult<&'static str> {
        if legacy_023::ativo() { return self.change_permission_023(guard, caller, db_key, grantee, spec, (verb, grantor_as)); }
        guard.normalize_legacy_grantors();
        let grantee_key = normalize_ident(grantee);
        let deny = matches!(verb, PermVerb::Deny { .. });
        let denied = || Self::grant_denied(db_key, spec);
        if !self.can_grant(guard, caller, db_key, spec, owner, deny) {
            return Err(denied());
        }
        let ctx = guard.resolve_ctx(caller, db_key).expect("can_grant conferiu o contexto");
        let now = det::now_utc();
        // Recusa antes de criar o registro do banco em memória.
        if !guard.db_view(db_key).has_principal(&grantee_key) && grantee_key != "guest" {
            return Err(sql_err(
                15151,
                format!(
                    "Cannot find the user '{}', because it does not exist or you do not have permission.",
                    grantee
                ),
            ));
        }
        let dbs = guard.databases.entry(db_key.to_string()).or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.ensure_builtin_roles(now);
        let owner = dbs.principal_name(owner).unwrap_or("dbo").to_owned();
        let administrator = ctx.dbo || ctx.control || ctx.effective.contains("db_securityadmin") || ctx.effective.contains(&owner);
        let has_option = |principal: &str| dbs.permissions.iter().any(|p| p.grantee == principal && dbs.option_covers(p, spec));
        let grantor = if let Some(principal) = grantor_as {
            let principal = normalize_ident(principal);
            if !dbs.has_principal(&principal) || (!ctx.effective.contains(&principal) && principal != ctx.user
                && !ctx.dbo && !ctx.control && !ctx.effective.contains("db_securityadmin")) {
                return Err(sql_err(4618, format!("You do not have permission to use {principal} in the AS clause.")));
            }
            if principal != "dbo" && principal != owner && (deny || !has_option(&principal)) {
                return Err(denied());
            }
            if principal == owner { String::new() } else { principal }
        } else if administrator || AuthState::controls(dbs, &ctx, spec) {
            String::new()
        } else if has_option(&ctx.user) {
            ctx.user
        } else if let Some(option) = dbs.permissions.iter().find(|p| ctx.effective.contains(&p.grantee)
            && dbs.option_covers(p, spec)) {
            return Err(sql_err(4618, format!("Use {} in the AS clause to grant this permission.", option.grantee)));
        } else {
            return Err(denied());
        };
        let mut action = verb.audit_action();
        let cols: Vec<String> = spec.columns.iter().map(|c| c.to_ascii_lowercase()).collect();
        let scope = |p: &PermissionEntry| {
            p.class == spec.class
                && p.object == spec.object
                && p.permission == spec.permission
        };
        let principal = if grantor.is_empty() { &owner } else { &grantor };
        let same = |p: &PermissionEntry| scope(p) && p.grantee == grantee_key && p.granting_principal(&owner) == principal;
        let covered = |p: &PermissionEntry| cols.is_empty() || (p.col_scoped && p.columns.iter().any(|c| cols.contains(c)));
        let cascade = match verb {
            PermVerb::Deny { cascade } if dbs.permissions.iter().any(|p| scope(p) && p.grantee == grantee_key
                && p.state == PermissionState::GrantWithGrantOption
                && (cols.is_empty() || !p.col_scoped || covered(p))) => Some((cascade, true)),
            PermVerb::Revoke { cascade, grant_option_for } if dbs.permissions.iter().any(|p| same(p)
                && p.state == PermissionState::GrantWithGrantOption
                && (covered(p) || (!grant_option_for && !p.col_scoped))) => Some((cascade, false)),
            _ => None,
        };
        if let Some((cascade, _)) = cascade { require_cascade(cascade)?; }
        match verb {
            PermVerb::Grant { .. } | PermVerb::Deny { .. } => {
                let st = match verb {
                    PermVerb::Grant { with_grant_option: true } => PermissionState::GrantWithGrantOption,
                    PermVerb::Grant { .. } => PermissionState::Grant,
                    _ => PermissionState::Deny,
                };
                let keep_option = |p: &PermissionEntry| st == PermissionState::Grant && p.state == PermissionState::GrantWithGrantOption;
                let table_granted = dbs.permissions.iter().any(|p| same(p) && !p.col_scoped && p.state.is_grant());
                if cols.is_empty() {
                    dbs.permissions.retain(|p| !same(p) || (!p.col_scoped && keep_option(p)));
                    if dbs.permissions.iter().any(|p| same(p) && !p.col_scoped && keep_option(p)) {
                        return Ok(action);
                    }
                } else {
                    // Uma concessão simples não tira uma opção já dada pelo mesmo concedente.
                    for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped && (p.state != st || table_granted)) {
                        if !keep_option(p) {
                            p.columns.retain(|c| !cols.contains(c));
                        }
                    }
                }
                let mut cols = cols.clone();
                if st == PermissionState::Grant && !cols.is_empty() {
                    cols.retain(|c| !table_granted
                        && !dbs.permissions.iter().any(|p| same(p) && p.col_scoped && keep_option(p) && p.columns.contains(c)));
                    if cols.is_empty() {
                        dbs.permissions.retain(|p| !scope(p) || !p.col_scoped || !p.columns.is_empty());
                        return Ok(action);
                    }
                }
                let target = if cols.is_empty() {
                    None
                } else {
                    dbs.permissions
                        .iter_mut()
                        .find(|p| same(p) && p.state == st && p.col_scoped)
                };
                match target {
                    Some(ex) => {
                        for c in &cols {
                            if !ex.columns.contains(c) {
                                ex.columns.push(c.clone());
                            }
                        }
                    }
                    None => dbs.permissions.push(PermissionEntry {
                        grantee: grantee_key.clone(),
                        object: spec.object.clone(),
                        permission: spec.permission,
                        state: st,
                        class: spec.class,
                        col_scoped: !cols.is_empty(),
                        columns: cols,
                        grantor: grantor.clone(),
                    }),
                }
            }
            PermVerb::Revoke { grant_option_for, .. } => {
                if grant_option_for {
                    let removed = dbs.permissions.iter().any(|p| same(p) && covered(p) && p.state == PermissionState::Grant);
                    let downgraded_any = dbs.permissions.iter().any(|p| same(p) && covered(p) && p.state == PermissionState::GrantWithGrantOption);
                    if cols.is_empty() {
                        dbs.permissions.retain(|p| !(same(p) && p.state == PermissionState::Grant));
                    } else {
                        for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped && p.state == PermissionState::Grant) {
                            p.columns.retain(|c| !cols.contains(c));
                        }
                    }
                    action = PermVerb::revoke_option_action(downgraded_any, removed);
                    let mut downgraded = Vec::new();
                    for p in dbs.permissions.iter_mut().filter(|p| same(p)
                        && covered(p) && p.state == PermissionState::GrantWithGrantOption) {
                        if cols.is_empty() || p.columns.iter().all(|c| cols.contains(c)) {
                            p.state = PermissionState::Grant;
                        } else {
                            let selected: Vec<_> = p.columns.iter().filter(|c| cols.contains(c)).cloned().collect();
                            if !selected.is_empty() {
                                p.columns.retain(|c| !selected.contains(c));
                                downgraded.push(PermissionEntry { state: PermissionState::Grant, columns: selected, ..p.clone() });
                            }
                        }
                    }
                    dbs.permissions.extend(downgraded);
                } else if cols.is_empty() {
                    dbs.permissions.retain(|p| !same(p));
                } else {
                    for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped) {
                        p.columns.retain(|c| !cols.contains(c));
                    }
                    if spec.class == PermClass::Object {
                        // A exceção leva o `grantor` gravado na concessão: `option_revoked` compara o nome cru.
                        let sources: BTreeSet<_> = dbs.permissions.iter().filter(|p| same(p) && !p.col_scoped)
                            .map(|p| p.grantor.clone()).collect();
                        for source in sources {
                            if let Some(p) = dbs.permissions.iter_mut().find(|p| same(p) && p.grantor == source
                                && p.state == PermissionState::Revoke) {
                                for column in &cols {
                                    if !p.columns.contains(column) { p.columns.push(column.clone()); }
                                }
                            } else {
                                dbs.permissions.push(PermissionEntry {
                                    grantee: grantee_key.clone(), object: spec.object.clone(), permission: spec.permission,
                                    state: PermissionState::Revoke, class: spec.class, col_scoped: true,
                                    columns: cols.clone(), grantor: source,
                                });
                            }
                        }
                    }
                }
            }
        }
        if let Some((_, deny)) = cascade {
            let mut targets: BTreeSet<_> = cols.iter().cloned().map(Some).collect();
            if cols.is_empty() {
                targets.insert(None);
                targets.extend(dbs.permissions.iter().filter(|p| scope(p)).flat_map(|p| p.columns.iter().cloned().map(Some)));
            }
            let mut removed = BTreeSet::new();
            let mut removed_columns = BTreeMap::<_, BTreeSet<_>>::new();
            for column in targets {
                let includes = |p: &PermissionEntry| !p.col_scoped || column.as_ref().is_some_and(|c| p.columns.contains(c));
                let cascades = |p: &PermissionEntry| scope(p) && if p.col_scoped { includes(p) } else { column.is_none() };
                let requested = column.as_slice();
                let options = dbs.permissions.iter().filter(|p| scope(p) && includes(p) && p.state == PermissionState::GrantWithGrantOption
                    && (column.is_none() || !dbs.option_revoked(p, requested)))
                    .map(|p| (p.granting_principal(&owner), p.grantee.as_str()));
                let lost = lost_grantors(&grantee_key, deny, options);
                // Todos os escopos usam o mesmo grafo, inclusive quando uma concessão
                // da tabela inteira sustenta outra de uma coluna.
                for (index, p) in dbs.permissions.iter().enumerate().filter(|(_, p)| cascades(p) && lost.contains(p.granting_principal(&owner))) {
                    if let Some(col) = &column {
                        removed_columns.entry(index).or_default().insert(col.clone());
                    } else {
                        debug_assert!(!p.col_scoped);
                        removed.insert(index);
                    }
                }
            }
            let mut index = 0;
            dbs.permissions.retain_mut(|p| {
                if let Some(columns) = removed_columns.get(&index) {
                    p.columns.retain(|c| !columns.contains(c));
                }
                let keep = !removed.contains(&index);
                index += 1;
                keep
            });
        }
        // entradas por coluna que ficaram sem nenhuma coluna somem
        dbs.permissions.retain(|p| !scope(p) || !p.col_scoped || !p.columns.is_empty());
        Ok(action)
    }

    /// GRANT/DENY/REVOKE de escopo de servidor (login ou papel de servidor como grantee).
    pub fn apply_server_permission(
        &self,
        caller: &Caller,
        grantee: &str,
        perm: Permission,
        object_login: Option<&str>,
        verb: PermVerb,
    ) -> CasResult<()> {
        self.apply_server_permissions(caller, &[(grantee.to_string(), perm)], object_login, verb, None)
    }

    /// Como `apply_server_permission`, para várias concessões: todos os beneficiários são conferidos antes de gravar.
    pub fn apply_server_permissions(
        &self,
        caller: &Caller,
        entries: &[(String, Permission)],
        object_login: Option<&str>,
        verb: PermVerb,
        grantor_as: Option<&str>,
    ) -> CasResult<()> {
        if legacy_023::ativo() { return self.apply_server_permissions_023(caller, entries, object_login, verb); }
        let obj = object_login.map(normalize_ident);
        let result = (|| {
            let mut guard = self.wr()?;
            let login = normalize_ident(&caller.login);
            let mut next = guard.clone();
            next.normalize_legacy_grantors();
            let admin = next.server_perm(&login, Permission::ControlServer, None);
            let mut events = Vec::with_capacity(entries.len());
            for (grantee, permission) in entries {
                let grantee_key = normalize_ident(grantee);
                let exists = |name: &str| next.logins.contains_key(name) || next.server_roles.contains_key(name);
                let scope = |p: &ServerPermissionEntry| p.permission == *permission && p.object == obj;
                let has_option = |principal: &str| next.server_permissions.iter().any(|p| scope(p) && p.grantee == principal
                    && p.state == PermissionState::GrantWithGrantOption);
                let grantor = grantor_as.map_or_else(|| if admin { "sa".into() } else { login.clone() }, normalize_ident);
                let acts_for_grantor = grantor == login || (grantor_as.is_some()
                    && next.logins.get(&login).is_some_and(|record| record.server_roles.contains(&grantor)));
                let grantor_admin = grantor == "sa" || next.login_is_sysadmin(&grantor);
                let deny = matches!(verb, PermVerb::Deny { .. });
                let can_delegate = caller.as_user.is_none() && (admin || (acts_for_grantor && !deny
                    && next.server_perm(&login, *permission, obj.as_deref())))
                    && (grantor_admin || (!deny && has_option(&grantor)));
                if !can_delegate {
                    return Err(sql_err(15247, "User does not have permission to perform this action."));
                }
                for name in [&grantee_key, &grantor] {
                    if !exists(name) {
                        return Err(sql_err(15151, format!("Cannot find the server principal '{name}', because it does not exist or you do not have permission.")));
                    }
                }
                let same = |p: &ServerPermissionEntry| scope(p) && p.grantee == grantee_key && p.granting_principal() == grantor;
                let mut action = verb.audit_action();
                let cascade = match verb {
                    PermVerb::Deny { cascade } if next.server_permissions.iter().any(|p| scope(p) && p.grantee == grantee_key
                        && p.state == PermissionState::GrantWithGrantOption) => Some((cascade, true)),
                    PermVerb::Revoke { cascade, .. } if next.server_permissions.iter().any(|p| same(p)
                        && p.state == PermissionState::GrantWithGrantOption) => Some((cascade, false)),
                    _ => None,
                };
                if let Some((cascade, _)) = cascade { require_cascade(cascade)?; }
                if matches!(verb, PermVerb::Grant { .. }) && admin {
                    next.server_permissions.retain(|p| !(scope(p) && p.grantee == grantee_key && p.state == PermissionState::Deny));
                }
                match verb {
                    PermVerb::Revoke { grant_option_for: true, .. } => {
                        let removed = next.server_permissions.iter().any(|p| same(p) && p.state == PermissionState::Grant);
                        next.server_permissions.retain(|p| !(same(p) && p.state == PermissionState::Grant));
                        let mut downgraded = false;
                        for p in next.server_permissions.iter_mut().filter(|p| same(p) && p.state == PermissionState::GrantWithGrantOption) {
                            p.state = PermissionState::Grant;
                            downgraded = true;
                        }
                        action = PermVerb::revoke_option_action(downgraded, removed);
                    }
                    PermVerb::Revoke { .. } => next.server_permissions.retain(|p| !same(p)),
                    PermVerb::Grant { with_grant_option: false } if next.server_permissions.iter().any(|p| same(p)
                        && p.state == PermissionState::GrantWithGrantOption) => {},
                    PermVerb::Grant { .. } | PermVerb::Deny { .. } => {
                        next.server_permissions.retain(|p| !same(p));
                        next.server_permissions.push(ServerPermissionEntry {
                            grantee: grantee_key.clone(), permission: *permission, grantor: grantor.clone(), object: obj.clone(),
                            state: match verb {
                                PermVerb::Grant { with_grant_option: true } => PermissionState::GrantWithGrantOption,
                                PermVerb::Grant { .. } => PermissionState::Grant,
                                _ => PermissionState::Deny,
                            },
                        });
                    }
                }
                if let Some((_, deny)) = cascade {
                    let options = next.server_permissions.iter().filter(|p| scope(p) && p.state == PermissionState::GrantWithGrantOption)
                        .map(|p| (p.granting_principal(), p.grantee.as_str()));
                    let lost: BTreeSet<_> = lost_grantors(&grantee_key, deny, options).into_iter().map(str::to_owned).collect();
                    let dependent = |p: &ServerPermissionEntry| scope(p) && lost.contains(p.granting_principal());
                    next.server_permissions.retain(|p| !dependent(p));
                }
                events.push(AuditEvent::PermissionChange {
                    timestamp: det::now_utc(), database: "master".into(), grantee: grantee_key,
                    object: obj.clone(), permission: *permission, action: action.into(),
                });
            }
            self.queue_audit(&mut next, events.into_iter())?;
            self.persist_state_locked(&mut next)?;
            *guard = next;
            Ok(())
        })();
        self.export_pending();
        result
    }

    // --------------------------------------------------------------- principals

    /// CREATE USER; `login` vazio = WITHOUT LOGIN. Erros: 15007 (login invalido), 15023, 15063.
    pub fn create_user_ex(
        &self,
        db: &str,
        user_name: &str,
        login_name: &str,
        default_schema: Option<&str>,
    ) -> CasResult<i32> {
        let db_key = normalize_ident(db);
        let user_key = normalize_ident(user_name);
        let login_key = normalize_ident(login_name);
        if user_key.is_empty() {
            return Err(sql_err(102, "Incorrect syntax: user name cannot be empty."));
        }
        let mut guard = self.wr()?;
        if !login_key.is_empty() && !guard.logins.contains_key(&login_key) {
            return Err(sql_err(
                15007,
                format!("'{}' is not a valid login or you do not have permission.", login_name),
            ));
        }
        let login = guard.logins.get(&login_key);
        let windows_sid_hex = login.map(LoginRecord::windows_sid_hex).unwrap_or_default().to_string();
        let login_taken = |dbs: &DatabaseSecurity| !login_key.is_empty()
            && (dbs.users.iter().any(|(k, u)| k != "dbo" && (
                if windows_sid_hex.is_empty() { u.windows_sid_hex.is_empty() && u.login_name == login_key }
                else { u.windows_sid_hex == windows_sid_hex }
            )) || normalize_ident(&dbs.owner_login) == login_key);
        {
            let dbs = guard.db_view(&db_key);
            if dbs.has_principal(&user_key) { return Err(sql_err(15023, "Usuário ou papel já existente.")); }
            if login_taken(&dbs) { return Err(sql_err(15063, "The login already has an account under a different user name.")); }
        }
        let now = det::now_utc();
        let dbs = guard
            .databases
            .entry(db_key.clone())
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.ensure_builtin_roles(now);
        if dbs.users.contains_key(&user_key) || dbs.roles.contains_key(&user_key) {
            return Err(sql_err(
                15023,
                format!("User, group, or role '{}' already exists in the current database.", user_name.trim()),
            ));
        }
        if login_taken(dbs) {
            return Err(sql_err(15063, "The login already has an account under a different user name."));
        }
        let principal_id = dbs.next_principal_id;
        dbs.next_principal_id += 1;
        dbs.users.insert(
            user_key,
            DatabaseUserRecord {
                principal_id,
                name: user_name.trim().to_string(),
                login_name: login_key,
                windows_sid_hex,
                default_schema: default_schema
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "dbo".to_string()),
                created_at: now,
                modified_at: now,
            },
        );
        self.persist_state_locked(&mut guard)?;
        drop(guard);
        let audit = self.append_audit(&AuditEvent::AdminAction {
            timestamp: det::now_utc(),
            actor: "sa".to_string(),
            action: "CREATE_USER".to_string(),
            target: Some(user_name.trim().to_string()),
            database: Some(db_key),
        });
        audit?;
        Ok(principal_id)
    }

    /// ALTER USER: NAME=, LOGIN=, DEFAULT_SCHEMA=.
    pub fn alter_user(
        &self,
        db: &str,
        user_name: &str,
        new_name: Option<&str>,
        login: Option<&str>,
        default_schema: Option<&str>,
    ) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let user_key = normalize_ident(user_name);
        let mut guard = self.wr()?;
        let login_checked = match login {
            Some(l) => {
                let k = normalize_ident(l);
                let record = guard.logins.get(&k)
                    .ok_or_else(|| sql_err(15007, format!("'{}' is not a valid login or you do not have permission.", l)))?;
                Some((k, record.windows_sid_hex().to_string()))
            }
            None => None,
        };
        let dbs = guard.databases.get_mut(&db_key).filter(|d| d.users.contains_key(&user_key));
        let Some(dbs) = dbs else {
            return Err(sql_err(
                15151,
                format!("Cannot find the user '{}', because it does not exist or you do not have permission.", user_name),
            ));
        };
        if let (Some((lk, sid)), Some(rec)) = (&login_checked, dbs.users.get(&user_key)) {
            // SQL Server: 33016 para usuário sem login (ou dbo), 33017 ao trocar SQL por Windows, 15063 se o login já tem usuário.
            if user_key == "dbo" || rec.login_name.is_empty() {
                return Err(sql_err(33016, "The user cannot be remapped to a login. Remapping can only be done for users that were mapped to Windows or SQL logins."));
            }
            if rec.windows_sid_hex.is_empty() != sid.is_empty() {
                return Err(sql_err(33017, "Cannot remap a user of one type to a login of a different type. For example, a SQL user must be mapped to a SQL login; it cannot be remapped to a Windows login."));
            }
            let taken = dbs.users.iter().any(|(k, u)| k != &user_key && k != "dbo"
                && if sid.is_empty() { u.windows_sid_hex.is_empty() && &u.login_name == lk } else { &u.windows_sid_hex == sid })
                || normalize_ident(&dbs.owner_login) == *lk;
            if taken {
                return Err(sql_err(15063, "The login already has an account under a different user name."));
            }
        }
        if let Some(nn) = new_name {
            let nk = normalize_ident(nn);
            if nk != user_key && (dbs.users.contains_key(&nk) || dbs.roles.contains_key(&nk)) {
                return Err(sql_err(15023, format!("User, group, or role '{}' already exists in the current database.", nn)));
            }
        }
        if let Some(rec) = dbs.users.get_mut(&user_key) {
            if let Some(ls) = default_schema {
                rec.default_schema = ls.trim().to_string();
            }
            if let Some((lk, sid)) = login_checked {
                rec.login_name = lk;
                rec.windows_sid_hex = sid;
            }
            rec.modified_at = det::now_utc();
        }
        if let Some(nn) = new_name {
            let nk = normalize_ident(nn);
            if nk != user_key {
                if let Some(mut rec) = dbs.users.remove(&user_key) {
                    rec.name = nn.trim().to_string();
                    dbs.users.insert(nk.clone(), rec);
                }
                for r in dbs.roles.values_mut() {
                    if r.members.remove(&user_key) {
                        r.members.insert(nk.clone());
                    }
                }
                for p in dbs.permissions.iter_mut() {
                    if p.grantee == user_key {
                        p.grantee = nk.clone();
                    }
                    if p.grantor == user_key && !legacy_023::ativo() {
                        p.grantor = nk.clone();
                    }
                    if p.class == PermClass::User && p.object.as_deref() == Some(user_key.as_str()) {
                        p.object = Some(nk.clone());
                    }
                }
            }
        }
        self.persist_state_locked(&mut guard)
    }

    /// DROP USER com erros do SQL Server (15151).
    pub fn drop_user_ex(&self, db: &str, user_name: &str) -> CasResult<()> {
        self.drop_user_with_targets(db, user_name, None)
    }

    pub fn drop_user_with_targets(&self, db: &str, user_name: &str, targets: Option<&[(PermClass, String)]>) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let user_key = normalize_ident(user_name);
        if user_key == "dbo" || user_key == "guest" {
            return Err(sql_err(15150, format!("Cannot drop the user '{}'.", user_name)));
        }
        let mut guard = self.wr()?;
        let ok = guard
            .databases
            .get_mut(&db_key)
            .is_some_and(|d| d.users.contains_key(&user_key));
        if !ok {
            return Err(sql_err(
                15151,
                format!("Cannot drop the user '{}', because it does not exist or you do not have permission.", user_name),
            ));
        }
        drop(guard);
        self.drop_user_locked(db, user_name, targets)
    }

    /// DROP ROLE com erros do SQL Server (15151 / 15144 / 15150).
    pub fn drop_role_ex(&self, db: &str, role_name: &str) -> CasResult<()> {
        self.drop_role_with_targets(db, role_name, None)
    }

    pub fn drop_role_with_targets(&self, db: &str, role_name: &str, targets: Option<&[(PermClass, String)]>) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let role_key = normalize_ident(role_name);
        let guard = self.rd()?;
        let dbs = guard.db_view(&db_key);
        let Some(role) = dbs.roles.get(&role_key) else {
            return Err(sql_err(
                15151,
                format!("Cannot drop the role '{}', because it does not exist or you do not have permission.", role_name),
            ));
        };
        if role.is_fixed_role {
            return Err(sql_err(15150, format!("Cannot drop the role '{}'.", role_name)));
        }
        if !role.members.is_empty() {
            return Err(sql_err(15144, "The role has members. It must be empty before it can be dropped."));
        }
        drop(dbs);
        drop(guard);
        self.drop_role_locked(db, role_name, targets)
    }

    /// ALTER ROLE ... WITH NAME = x.
    pub fn rename_role(&self, db: &str, old: &str, new: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let (ok, nk) = (normalize_ident(old), normalize_ident(new));
        let mut guard = self.wr()?;
        let Some(dbs) = guard.databases.get_mut(&db_key) else {
            return Err(sql_err(15151, format!("Cannot find the role '{}'.", old)));
        };
        if dbs.roles.get(&ok).is_none_or(|r| r.is_fixed_role) {
            return Err(sql_err(15151, format!("Cannot alter the role '{}', because it does not exist or you do not have permission.", old)));
        }
        if dbs.roles.contains_key(&nk) || dbs.users.contains_key(&nk) {
            return Err(sql_err(15023, format!("User, group, or role '{}' already exists in the current database.", new)));
        }
        if let Some(mut r) = dbs.roles.remove(&ok) {
            r.name = new.trim().to_string();
            dbs.roles.insert(nk.clone(), r);
        }
        for r in dbs.roles.values_mut() {
            if r.members.remove(&ok) {
                r.members.insert(nk.clone());
            }
        }
        for p in dbs.permissions.iter_mut() {
            if p.grantee == ok {
                p.grantee = nk.clone();
            }
            if p.grantor == ok && !legacy_023::ativo() {
                p.grantor = nk.clone();
            }
            if p.class == PermClass::Role && p.object.as_deref() == Some(ok.as_str()) {
                p.object = Some(nk.clone());
            }
        }
        self.persist_state_locked(&mut guard)
    }

    /// ADD MEMBER com erros do SQL Server (15014 papel; 15410 membro).
    pub fn add_role_member_ex(&self, db: &str, role: &str, member: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        {
            let guard = self.rd()?;
            let dbs = guard.db_view(&db_key);
            if !dbs.roles.contains_key(&normalize_ident(role)) {
                return Err(sql_err(15014, format!("The role '{}' does not exist in the current database.", role)));
            }
            if !dbs.has_principal(&normalize_ident(member)) {
                return Err(sql_err(15410, format!("User or role '{}' does not exist in this database.", member)));
            }
        }
        self.add_role_member(db, role, member)
    }

    pub fn drop_role_member_ex(&self, db: &str, role: &str, member: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        {
            let guard = self.rd()?;
            let dbs = guard.db_view(&db_key);
            if !dbs.roles.contains_key(&normalize_ident(role)) {
                return Err(sql_err(15014, format!("The role '{}' does not exist in the current database.", role)));
            }
            if !dbs.has_principal(&normalize_ident(member)) {
                return Err(sql_err(15410, format!("User or role '{}' does not exist in this database.", member)));
            }
        }
        let r = self.drop_role_member(db, role, member);
        if let Err(CasError::NotFound(_)) = r {
            return Ok(());
        }
        r
    }

    /// Papéis fixos exigem dbo, inclusive quando alcançados pelo papel alterado.
    pub fn role_requires_dbo(&self, db: &str, role: &str) -> CasResult<bool> {
        let guard = self.rd()?;
        let dbs = guard.db_view(&normalize_ident(db));
        let role = normalize_ident(role);
        Ok(dbs.role_closure(&[&role]).iter().any(|key| {
            dbs.roles.get(key).is_some_and(|role| role.is_fixed_role)
        }))
    }

    pub fn is_fixed_role(&self, db: &str, role: &str) -> bool {
        self.rd().is_ok_and(|g| g.db_view(&normalize_ident(db)).roles.get(&normalize_ident(role)).is_some_and(|r| r.is_fixed_role))
    }

    /// Há DENY que cubra `perm` neste papel ou usuário, dado ao chamador, a um papel dele ou a public?
    pub fn principal_denied(&self, caller: &Caller, db: &str, class: PermClass, name: &str, perm: Permission) -> bool {
        let Ok(guard) = self.rd() else { return true };
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else { return true };
        let name = normalize_ident(name);
        guard.db_view(&db_key).permissions.iter().any(|p| p.class == class && p.state == PermissionState::Deny
            && p.object.as_deref() == Some(name.as_str()) && p.permission.covers(perm) && ctx.effective.contains(&p.grantee))
    }

    /// Pode alterar o papel/usuario? dbo/db_owner/sysadmin, db_securityadmin (papeis), db_accessadmin (usuarios), ALTER ANY *.
    pub fn can_manage_principals(&self, caller: &Caller, db: &str, users: bool) -> bool {
        let Ok(guard) = self.rd() else { return false };
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(caller, &db_key) else {
            return false;
        };
        if ctx.sysadmin || ctx.dbo {
            return true;
        }
        let dbs = guard.db_view(&db_key);
        let need = if users { Permission::AlterAnyUser } else { Permission::AlterAnyRole };
        let role = if users { "db_accessadmin" } else { "db_securityadmin" };
        if dbs.permissions.iter().any(|p| p.class == PermClass::Database
            && p.state == PermissionState::Deny && p.permission.covers(need) && ctx.effective.contains(&p.grantee))
        {
            return false;
        }
        ctx.control
            || ctx.effective.contains(role)
            || dbs.permissions.iter().any(|p| {
                ctx.effective.contains(&p.grantee)
                    && p.class == PermClass::Database
                    && matches!(p.state, PermissionState::Grant | PermissionState::GrantWithGrantOption)
                    && if legacy_023::ativo() { p.permission == need || p.permission == Permission::Control } else { p.permission.covers(need) }
            })
    }

    // ------------------------------------------------------------------ logins

    pub fn can_manage_logins(&self, caller: &Caller) -> bool {
        self.has_server_permission(caller, Permission::AlterAnyLogin)
    }

    pub fn can_manage_server_roles(&self, caller: &Caller) -> bool {
        self.has_server_permission(caller, Permission::AlterAnyServerRole)
    }

    /// CREATE LOGIN com todas as opcoes. Erros: 15025 (existe), 15118 (politica).
    pub fn create_login_ex(
        &self,
        name: &str,
        password: &str,
        default_db: Option<&str>,
        check_policy: bool,
        check_expiration: bool,
        must_change: bool,
    ) -> CasResult<i32> {
        self.create_login_record(name, Some(password), None, None, default_db, (check_policy, check_expiration, must_change))
    }

    /// ALTER LOGIN (senha, banco default, politica, expiracao, MUST_CHANGE, ENABLE/DISABLE, UNLOCK, NAME).
    pub fn alter_login(&self, name: &str, o: &LoginOpts, self_service: bool) -> CasResult<()> {
        let key = normalize_ident(name);
        let mut state = self.wr()?;
        let external = state.logins.get(&key).is_some_and(|login| login.entra.is_some());
        // Valida em cópia: política recusada ou falha de gravação não altera o estado em memória.
        let mut staged = state.clone();
        let guard = &mut staged;
        let not_found = || {
            sql_err(
                15151,
                format!("Cannot alter the login '{}', because it does not exist or you do not have permission.", name),
            )
        };
        let mut policy_validate: Option<String> = None;
        {
            let global_enforce = guard.policy.enforce_policy;
            let login = guard.logins.get_mut(&key).ok_or_else(not_found)?;
            if login.windows_login && o.new_name.as_ref().is_some_and(|name| normalize_ident(name) != key) {
                return Err(sql_err(15151, "O nome de um login Windows não pode ser alterado pelo casSQL."));
            }
            if (login.windows_login || login.entra.is_some())
                && (o.password.is_some() || o.check_policy.is_some() || o.check_expiration.is_some() || o.must_change || o.unlock)
            {
                return Err(sql_err(15151, "A política de senha deste login é administrada pelo provedor externo."));
            }
            if let Some(cp) = o.check_policy {
                login.check_policy = cp;
                if !cp {
                    login.failed_attempts = 0;
                    login.locked_until = None;
                }
            }
            if let Some(ce) = o.check_expiration {
                login.check_expiration = ce;
            }
            if let Some(db) = &o.default_db {
                login.default_database = db.trim().to_string();
            }
            if let Some(pw) = &o.password {
                if self_service {
                    match &o.old_password {
                        Some(old) if login.password_hash.as_ref().is_some_and(|hash| hash.verify(old)) => {}
                        _ => {
                            return Err(sql_err(
                                15151,
                                format!("Cannot alter the login '{}', because it does not exist or you do not have permission.", name),
                            ))
                        }
                    }
                }
                if login.check_policy || global_enforce {
                    policy_validate = Some(pw.clone());
                }
                login.password_hash = Some(PasswordHash::from_password(pw));
                login.must_change = false;
            }
            if o.must_change {
                login.must_change = true;
            }
            if let Some(en) = o.enable {
                login.is_disabled = !en;
                if en {
                    login.failed_attempts = 0;
                    login.locked_until = None;
                }
            }
            if o.unlock {
                login.failed_attempts = 0;
                login.locked_until = None;
            }
            login.modified_at = det::now_utc();
        }
        if let Some(pw) = policy_validate {
            guard.policy.validate(&pw)?;
        }
        if let Some(nn) = &o.new_name {
            let nk = normalize_ident(nn);
            if nk != key {
                if key == "sa" {
                    return Err(sql_err(15405, "Cannot use the special principal 'sa'."));
                }
                if (external && (nk.is_empty() || guard.has_unbound_login_permissions(&nk))) || guard.logins.contains_key(&nk)
                    || guard.server_roles.contains_key(&nk)
                {
                    return Err(sql_err(15025, format!("The server principal '{}' already exists.", nn)));
                }
                if let Some(mut rec) = guard.logins.remove(&key) {
                    rec.name = nn.trim().to_string();
                    guard.logins.insert(nk.clone(), rec);
                }
                for d in guard.databases.values_mut() {
                    for u in d.users.values_mut() {
                        if u.login_name == key {
                            u.login_name = nk.clone();
                        }
                    }
                    if normalize_ident(&d.owner_login) == key {
                        d.owner_login = nn.trim().to_string();
                    }
                }
                for role in guard.server_roles.values_mut() {
                    if normalize_ident(&role.owner_login) == key {
                        role.owner_login = nn.trim().to_string();
                    }
                }
                for e in guard.server_permissions.iter_mut() {
                    if e.grantee == key {
                        e.grantee = nk.clone();
                    }
                    if e.grantor == key {
                        e.grantor = nk.clone();
                    }
                    if e.object.as_deref() == Some(key.as_str()) {
                        e.object = Some(nk.clone());
                    }
                }
            }
        }
        self.persist_state_locked(guard)?;
        *state = staged;
        drop(state);
        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(), login_name: key, action: "ALTER_LOGIN".into(),
        })
    }

    /// DROP LOGIN com erros SQL (15151 / 15405).
    pub fn drop_login_ex(&self, name: &str) -> CasResult<()> {
        let key = normalize_ident(name);
        if key == "sa" {
            return Err(sql_err(15405, "Cannot use the special principal 'sa'."));
        }
        let mut state = self.wr()?;
        let mut guard = state.clone();
        if guard.databases.values().any(|db| normalize_ident(&db.owner_login) == key)
            || guard.server_roles.values().any(|role| normalize_ident(&role.owner_login) == key)
        {
            return Err(sql_err(15174, "Transfira a propriedade antes de remover o login."));
        }
        guard.check_server_grantor_drop(&key, name)?;
        if guard.logins.remove(&key).is_none() {
            return Err(sql_err(
                15151,
                format!("Cannot drop the login '{}', because it does not exist or you do not have permission.", name),
            ));
        }
        for db in guard.databases.values_mut() {
            for user in db.users.values_mut().filter(|user| user.login_name == key) {
                user.login_name.clear();
                user.windows_sid_hex.clear();
            }
        }
        guard.server_permissions.retain(|e| e.grantee != key && e.object.as_deref() != Some(key.as_str()));
        self.persist_state_locked(&mut guard)?;
        *state = guard;
        drop(state);
        self.append_audit(&AuditEvent::LoginChange {
            timestamp: det::now_utc(), login_name: key, action: "DROP_LOGIN".into(),
        })
    }

    /// Adicionar a papel de servidor (erro 15014 papel / 15007 login) com checagem do chamador (15247).
    pub fn add_server_role_member_ex(&self, caller: &Caller, role: &str, login: &str, add: bool) -> CasResult<()> {
        self.change_server_role_member(Some(caller), role, login, add)
    }

    fn authorize_server_role_member(guard: &AuthState, caller: &Caller, role: &str, login: &str, role_key: &str, login_key: &str, add: bool) -> CasResult<()> {
        let role_record = guard.server_roles.get(role_key)
            .ok_or_else(|| sql_err(15014, format!("'{}' is not a known fixed role.", role)))?;
        let target = guard.logins.get(login_key)
            .ok_or_else(|| sql_err(15007, format!("'{}' is not a valid login or you do not have permission.", login)))?;
        if caller.as_user.is_some() {
            return Err(sql_err(15247, "User does not have permission to perform this action."));
        }
        let ckey = normalize_ident(&caller.login);
        let sys = guard.login_is_sysadmin(&ckey);
        let member = guard.logins.get(&ckey).is_some_and(|l| l.server_roles.contains(role_key));
        let secadmin = guard.logins.get(&ckey).is_some_and(|l| l.server_roles.contains("securityadmin"));
        if !sys && !guard.server_perm(&ckey, Permission::AlterAnyServerRole, None)
            && guard.server_permissions.iter().any(|entry| entry.state == PermissionState::Deny
                && entry.object.is_none() && entry.permission.covers(Permission::AlterAnyServerRole)
                && (entry.grantee == ckey || entry.grantee == "public"
                    || guard.logins.get(&ckey).is_some_and(|login| login.server_roles.contains(&entry.grantee))))
        {
            return Err(sql_err(15247, "User does not have permission to perform this action."));
        }
        let owner = !role_record.is_fixed_role
            && normalize_ident(&role_record.owner_login) == ckey;
        let allowed = sys
            || owner
            || (role_key != "sysadmin" && (member || secadmin))
            || guard.server_perm(&ckey, Permission::AlterAnyServerRole, None);
        if !allowed {
            return Err(sql_err(15247, "User does not have permission to perform this action."));
        }
        if !sys {
            let role_only = BTreeSet::from([role_key.to_string()]);
            // A barreira de ALTER/DROP LOGIN também vale para a autoridade do papel e a resultante.
            let mut roles = target.server_roles.clone();
            if add {
                roles.insert(role_key.to_string());
            } else {
                roles.remove(role_key);
            }
            if guard.server_perm_for_roles(role_key, &role_only, Permission::ControlServer, None)
                || guard.server_perm(login_key, Permission::ControlServer, None)
                || guard.server_perm_for_roles(login_key, &roles, Permission::ControlServer, None)
            {
                return Err(sql_err(15247, "User does not have permission to perform this action."));
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- funcoes

    pub fn login_exists(&self, login: &str) -> bool {
        self.rd().is_ok_and(|g| g.logins.contains_key(&normalize_ident(login)))
    }

    pub fn sid_of_login(&self, login: &str) -> Option<Vec<u8>> {
        self.get_login(login).map(|l| l.sid)
    }

    pub fn login_by_sid(&self, sid: &[u8]) -> Option<String> {
        self.list_logins().into_iter().find(|l| l.sid == sid).map(|l| l.name)
    }

    pub fn login_principal_id(&self, login: &str) -> Option<i32> {
        self.get_login(login).map(|l| l.principal_id)
    }

    /// IS_SRVROLEMEMBER: `None` = papel inexistente (NULL).
    pub fn is_server_role_member(&self, role: &str, login: &str) -> Option<bool> {
        let g = self.rd().ok()?;
        let role_key = normalize_ident(role);
        let role_rec = g.server_roles.get(&role_key)?;
        let l = g.logins.get(&normalize_ident(login))?;
        Some(
            role_key == "public"
                || l.server_roles.contains(&role_key)
                || (role_rec.is_fixed_role && l.server_roles.contains("sysadmin")),
        )
    }

    /// IS_MEMBER / IS_ROLEMEMBER: `None` = papel inexistente (NULL).
    pub fn is_db_role_member(&self, caller: &Caller, db: &str, role: &str, member: Option<&str>) -> Option<bool> {
        let g = self.rd().ok()?;
        let db_key = normalize_ident(db);
        let dbs = g.db_view(&db_key);
        let role_key = normalize_ident(role);
        if !dbs.roles.contains_key(&role_key) {
            return None;
        }
        let user_key = match member {
            Some(m) => {
                let k = normalize_ident(m);
                if !dbs.has_principal(&k) {
                    return None;
                }
                k
            }
            None => {
                let ctx = g.resolve_ctx(caller, &db_key)?;
                if ctx.sysadmin {
                    return Some(role_key == "public" || role_key == "db_owner");
                }
                return Some(ctx.effective.contains(&role_key) || role_key == "public");
            }
        };
        Some(dbs.effective_principals(&user_key).contains(&role_key) || role_key == "public")
    }

    /// Permissoes efetivas do chamador sobre o objeto (para fn_my_permissions / HAS_PERMS_BY_NAME).
    pub fn effective_permissions(
        &self,
        caller: &Caller,
        db: &str,
        schema: Option<&str>,
        name: Option<&str>,
    ) -> Vec<Permission> {
        const OBJ: &[Permission] = &[
            Permission::Select,
            Permission::Insert,
            Permission::Update,
            Permission::Delete,
            Permission::Execute,
            Permission::References,
            Permission::Alter,
            Permission::Control,
            Permission::TakeOwnership,
            Permission::ViewDefinition,
        ];
        const DBP: &[Permission] = &[
            Permission::CreateTable,
            Permission::CreateView,
            Permission::CreateProcedure,
            Permission::CreateFunction,
            Permission::CreateSchema,
            Permission::CreateRole,
            Permission::BackupDatabase,
            Permission::BackupLog,
            Permission::Connect,
            Permission::Alter,
            Permission::Control,
            Permission::ViewDefinition,
            Permission::ViewDatabaseState,
            Permission::Select,
            Permission::Insert,
            Permission::Update,
            Permission::Delete,
            Permission::Execute,
            Permission::References,
            Permission::AlterAnyUser,
            Permission::AlterAnyRole,
            Permission::AlterAnySchema,
            Permission::TakeOwnership,
            Permission::CreateDatabase,
            Permission::CreateQueue,
            Permission::CreateService,
            Permission::CreateContract,
            Permission::CreateMessageType,
            Permission::CreateRoute,
            Permission::AlterAnyRoute,
            Permission::CreateRemoteServiceBinding,
            Permission::AlterAnyRemoteServiceBinding,
            Permission::CreateAssembly,
            Permission::CreateAggregate,
            Permission::CreateType,
            Permission::EnableLedger,
            Permission::AlterLedger,
            Permission::ViewLedgerContent,
            Permission::GenerateLedgerDigest,
            Permission::AlterLedgerConfiguration,
            Permission::AlterAnyContract,
            Permission::AlterAnyAssembly,
            Permission::AlterAnyMessageType,
            Permission::AlterAnyService,
        ];
        let list = if schema.is_some() || name.is_some() { OBJ } else { DBP };
        list.iter()
            .copied()
            .filter(|p| self.can(caller, db, schema, name, *p, &[]) == Verdict::Allowed)
            .collect()
    }

    // ----------------------------------------------------------- linhas de catalogo

    pub fn server_role_member_rows(&self) -> Vec<(i32, i32)> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let mut rows = Vec::new();
        for l in g.logins.values() {
            for r in &l.server_roles {
                if r == "public" {
                    continue;
                }
                if let Some(role) = g.server_roles.get(r) {
                    rows.push((role.principal_id, l.principal_id));
                }
            }
        }
        rows.sort();
        rows
    }

    pub fn database_role_member_rows(&self, db: &str) -> Vec<(i32, i32)> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let dbs = g.db_view(&normalize_ident(db));
        let mut rows = Vec::new();
        for r in dbs.roles.values() {
            for m in &r.members {
                let id = dbs
                    .users
                    .get(m)
                    .map(|u| u.principal_id)
                    .or_else(|| dbs.roles.get(m).map(|x| x.principal_id));
                if let Some(id) = id {
                    rows.push((r.principal_id, id));
                }
            }
        }
        rows.sort();
        rows
    }

    pub fn database_principals_full(&self, db: &str) -> Vec<DbPrincipalFull> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let dbs = g.db_view(&normalize_ident(db));
        let now = det::now_utc();
        let mut rows = Vec::new();
        let owner_key = normalize_ident(&dbs.owner_login);
        for (key, u) in &dbs.users {
            let lk = if key == "dbo" { owner_key.clone() } else { u.login_name.clone() };
            let windows = !u.windows_sid_hex.is_empty();
            let sid = if windows {
                hex::decode(&u.windows_sid_hex).ok()
            } else if lk.is_empty() {
                None
            } else {
                g.logins.get(&lk).map(|l| l.sid()).or_else(|| Some(derive_sid(&lk)))
            };
            rows.push(DbPrincipalFull {
                name: u.name.clone(),
                principal_id: u.principal_id,
                type_code: if windows { "U" } else { "S" },
                type_desc: if windows { "WINDOWS_USER" } else { "SQL_USER" },
                default_schema: Some(u.default_schema.clone()),
                owning_principal_id: None,
                sid,
                fixed: false,
                has_login: !lk.is_empty(),
                created_at: u.created_at,
                modified_at: u.modified_at,
            });
        }
        for (id, name) in [(2, "guest"), (3, "INFORMATION_SCHEMA"), (4, "sys")] {
            if !dbs.users.contains_key(&name.to_ascii_lowercase()) {
                rows.push(DbPrincipalFull {
                    name: name.to_string(),
                    principal_id: id,
                    type_code: "S",
                    type_desc: "SQL_USER",
                    default_schema: if id == 2 { Some("guest".to_string()) } else { None },
                    owning_principal_id: None,
                    sid: if id == 2 { Some(vec![0x00]) } else { None },
                    fixed: false,
                    has_login: false,
                    created_at: now,
                    modified_at: now,
                });
            }
        }
        for r in dbs.roles.values() {
            rows.push(DbPrincipalFull {
                name: r.name.clone(),
                principal_id: r.principal_id,
                type_code: "R",
                type_desc: "DATABASE_ROLE",
                default_schema: None,
                owning_principal_id: Some(r.owning_principal_id),
                sid: if r.is_fixed_role { Some(vec![0x00]) } else { None },
                fixed: r.is_fixed_role,
                has_login: false,
                created_at: r.created_at,
                modified_at: r.modified_at,
            });
        }
        rows.sort_by_key(|r| r.principal_id);
        rows
    }

    /// `sys.database_principals`: id de um usuario/papel (0 = public).
    pub fn db_principal_id(&self, db: &str, name: &str) -> Option<i32> {
        let g = self.rd().ok()?;
        let dbs = g.db_view(&normalize_ident(db));
        let k = normalize_ident(name);
        dbs.principal_id(&k).or(match k.as_str() {
                "guest" => Some(2),
                "dbo" => Some(1),
                _ => None,
            })
    }

    pub fn database_permission_rows(&self, db: &str) -> Vec<PermRow> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let dbs = g.db_view(&normalize_ident(db));
        let id_of = |k: &str| dbs.principal_id(k).unwrap_or(1);
        let mut rows = Vec::new();
        for u in dbs.users.values() {
            rows.push(PermRow {
                class: PermClass::Database,
                server_scope: false,
                object: None,
                column: None,
                grantee_id: u.principal_id,
                grantor_id: 1,
                grantor_is_owner: false,
                permission: Permission::Connect,
                state: PermissionState::Grant,
            });
        }
        for p in &dbs.permissions {
            let grantor_id = if p.grantor.is_empty() { 1 } else { id_of(&p.grantor) };
            let base = PermRow {
                class: p.class,
                server_scope: false,
                object: p.object.clone(),
                column: None,
                grantee_id: id_of(&p.grantee),
                grantor_id,
                grantor_is_owner: p.grantor.is_empty(),
                permission: p.permission,
                state: p.state,
            };
            if p.columns.is_empty() {
                rows.push(base);
            } else {
                for c in &p.columns {
                    let mut r = base.clone();
                    r.column = Some(c.clone());
                    rows.push(r);
                }
            }
        }
        rows
    }

    pub fn server_permission_rows(&self) -> Vec<PermRow> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let mut rows = Vec::new();
        let id_of = |k: &str| -> i32 {
            g.logins
                .get(k)
                .map(|l| l.principal_id)
                .or_else(|| g.server_roles.get(k).map(|r| r.principal_id))
                .unwrap_or(1)
        };
        for l in g.logins.values() {
            rows.push(PermRow {
                class: PermClass::Database,
                server_scope: true,
                object: None,
                column: None,
                grantee_id: l.principal_id,
                grantor_id: 1,
                grantor_is_owner: false,
                permission: Permission::ConnectSql,
                state: PermissionState::Grant,
            });
        }
        rows.push(PermRow {
            class: PermClass::Database,
            server_scope: true,
            object: None,
            column: None,
            grantee_id: 2,
            grantor_id: 1,
            grantor_is_owner: false,
            permission: Permission::ViewAnyDatabase,
            state: PermissionState::Grant,
        });
        for e in &g.server_permissions {
            rows.push(PermRow {
                class: PermClass::Database,
                server_scope: true,
                object: e.object.clone(),
                column: None,
                grantee_id: id_of(&e.grantee),
                grantor_id: id_of(e.granting_principal()),
                grantor_is_owner: false,
                permission: e.permission,
                state: e.state,
            });
        }
        rows
    }

    /// Login (nome, id, sid, desativado, default db, politica, expiracao, criado, modificado) para sys.sql_logins etc.
    pub fn server_role_ids(&self) -> Vec<(String, i32)> {
        self.rd()
            .map(|g| g.server_roles.values().map(|r| (r.name.clone(), r.principal_id)).collect())
            .unwrap_or_default()
    }

    /// Papeis de servidor do login (nomes).
    pub fn server_roles_of(&self, login: &str) -> Vec<String> {
        self.get_login(login).map(|l| l.server_roles).unwrap_or_default()
    }

    /// Papeis de banco (efetivos) do chamador.
    pub fn db_roles_of(&self, caller: &Caller, db: &str) -> Vec<String> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let db_key = normalize_ident(db);
        let Some(ctx) = g.resolve_ctx(caller, &db_key) else {
            return Vec::new();
        };
        let dbs = g.db_view(&db_key);
        let mut roles: Vec<String> = dbs
            .roles
            .iter()
            .filter(|(k, _)| ctx.effective.contains(*k))
            .map(|(_, r)| r.name.clone())
            .collect();
        if ctx.sysadmin && !roles.iter().any(|r| r == "db_owner") {
            roles.push("db_owner".to_string());
        }
        roles
    }
}

fn db_access_error(login: &str, db: &str) -> CasError {
    sql_err(
        916,
        format!(
            "The server principal \"{}\" is not able to access the database \"{}\" under the current security context.",
            login, db
        ),
    )
}

fn exec_as_user_error(target: &str) -> CasError {
    sql_err(
        15517,
        format!(
            "Cannot execute as the database principal because the principal \"{}\" does not exist, this type of principal cannot be impersonated, or you do not have permission.",
            target
        ),
    )
}

fn exec_as_login_error(target: &str) -> CasError {
    sql_err(
        15406,
        format!(
            "Cannot execute as the server principal because the principal \"{}\" does not exist, this type of principal cannot be impersonated, or you do not have permission.",
            target
        ),
    )
}

fn fixed_roles_grant(effective_principals: &BTreeSet<String>, perm: Permission) -> bool {
    if effective_principals.contains("db_owner") {
        return true;
    }
    if effective_principals.contains("db_datareader") && perm == Permission::Select {
        return true;
    }
    if effective_principals.contains("db_datawriter")
        && matches!(perm, Permission::Insert | Permission::Update | Permission::Delete)
    {
        return true;
    }
    if effective_principals.contains("db_ddladmin")
        && matches!(
            perm,
            Permission::CreateTable
                | Permission::CreateView
                | Permission::CreateProcedure
                | Permission::Alter
        )
    {
        return true;
    }
    false
}

fn login_failed_error(username: &str) -> CasError {
    CasError::Sql {
        number: SQL_ERR_LOGIN_FAILED,
        message: format!("Login failed for user '{}'.", username),
    }
}

fn permission_denied_error(
    login: &str,
    db: &str,
    object: Option<&str>,
    perm: Permission,
) -> CasError {
    CasError::Permission(format!(
        "The {} permission was denied on the object '{}', database '{}' for login '{}'.",
        perm,
        object.unwrap_or("<database>"),
        db,
        login
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toda_permissao_que_a_023_nao_conhece_e_marcada_como_nova() {
        // `FromStr for Permission` da v0.2.3.
        const NOMES_023: &[&str] = &[
            "SELECT", "INSERT", "UPDATE", "DELETE", "EXECUTE", "EXEC", "ALTER", "CONTROL", "CREATE TABLE", "CREATETABLE",
            "CREATE VIEW", "CREATEVIEW", "CREATE PROCEDURE", "CREATE PROC", "CREATEPROCEDURE", "BACKUP DATABASE",
            "BACKUPDATABASE", "VIEW DEFINITION", "VIEWDEFINITION", "ALL", "ALL PRIVILEGES", "REFERENCES", "TAKE OWNERSHIP",
            "CREATE FUNCTION", "CREATE SCHEMA", "CREATE ROLE", "CREATE DATABASE", "BACKUP LOG", "CONNECT", "IMPERSONATE",
            "ALTER ANY USER", "ALTER ANY ROLE", "ALTER ANY SCHEMA", "VIEW DATABASE STATE", "VIEW DATABASE PERFORMANCE STATE",
            "CONTROL SERVER", "CREATE ANY DATABASE", "ALTER ANY DATABASE", "VIEW ANY DATABASE", "VIEW SERVER STATE",
            "ALTER ANY LOGIN", "ALTER ANY SERVER ROLE", "CONNECT SQL", "VIEW ANY DEFINITION", "ALTER SERVER STATE",
            "ALTER SETTINGS", "ADMINISTER BULK OPERATIONS", "ALTER ANY AVAILABILITY GROUP", "ALTER ANY CONNECTION",
            "ALTER ANY CREDENTIAL", "ALTER ANY ENDPOINT", "ALTER ANY EVENT NOTIFICATION", "ALTER ANY EVENT SESSION",
            "ALTER ANY LINKED SERVER", "ALTER ANY SERVER AUDIT", "ALTER RESOURCES", "ALTER TRACE", "AUTHENTICATE SERVER",
            "CONNECT ANY DATABASE", "CREATE ANY EVENT SESSION", "CREATE AVAILABILITY GROUP",
            "CREATE DDL EVENT NOTIFICATION", "CREATE ENDPOINT", "CREATE LOGIN", "CREATE SERVER ROLE",
            "CREATE TRACE EVENT NOTIFICATION", "EXTERNAL ACCESS ASSEMBLY", "IMPERSONATE ANY LOGIN",
            "SELECT ALL USER SECURABLES", "SHUTDOWN", "UNSAFE ASSEMBLY",
            "VIEW ANY CRYPTOGRAPHICALLY SECURED DEFINITION", "VIEW ANY ERROR LOG", "VIEW ANY PERFORMANCE DEFINITION",
            "VIEW ANY SECURITY DEFINITION", "VIEW SERVER PERFORMANCE STATE", "VIEW SERVER SECURITY STATE",
        ];
        // Os nomes aceitos hoje saem do próprio fonte: um nome novo entra na conferência sozinho.
        let fonte = include_str!("lib.rs");
        let inicio = fonte.find("impl FromStr for Permission").unwrap();
        let bracos = &fonte[inicio..inicio + fonte[inicio..].find("other => SERVER_PERMS").unwrap()];
        let nomes: Vec<&str> = bracos.lines().map(str::trim).filter(|l| l.starts_with('"'))
            .flat_map(|l| l.split("=>").next().unwrap().split('"').skip(1).step_by(2))
            .chain(Permission::server_permissions().map(|(_, nome, _)| nome))
            .collect();
        assert!(NOMES_023.iter().all(|nome| nomes.contains(nome)));
        for nome in nomes {
            assert_eq!(nome.parse::<Permission>().unwrap().is_new_in_024(), !NOMES_023.contains(&nome), "{nome}");
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let mut r = [0u8; 8];
        det::fill_bytes(&mut r);
        let p = std::env::temp_dir().join(format!(
            "cassql_auth_test_{}_{}_{}",
            label,
            std::process::id(),
            hex::encode(r)
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn security_preso_reverte_comandos_e_preserva_bloqueio() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_dir("security_preso");
        let _guard = TempGuard(dir.clone());
        let password = "Senha!Forte2026";
        let auth = AuthManager::open_with_sa_password(&dir, Some(password)).unwrap();
        auth.create_login_with_options("alvo", password, None, false).unwrap();
        auth.create_login_with_options("leitor", password, None, false).unwrap();
        auth.create_login_with_options("bloqueado", password, None, true).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(auth.security_file_path()).unwrap();

        assert!(auth.create_login("fantasma", password, None).is_err());
        assert!(auth.get_login("fantasma").is_none());
        assert!(auth.create_server_role("fantasma_role", None).is_err());
        assert!(!auth.server_role_exists("fantasma_role"));

        let reader = Caller::login("leitor");
        assert!(auth.has_server_permission(&reader, Permission::ConnectSql));
        assert!(auth.apply_server_permission(
            &Caller::login("sa"), "leitor", Permission::ConnectSql, None, PermVerb::Deny { cascade: false },
        ).is_err());
        assert!(auth.has_server_permission(&reader, Permission::ConnectSql));

        let change = LoginOpts { password: Some("Outra!Senha2026".into()), ..Default::default() };
        assert!(auth.alter_login("alvo", &change, false).is_err());
        assert!(auth.authenticate("alvo", password).is_ok());
        for _ in 0..5 {
            assert!(auth.authenticate("bloqueado", "errada").is_err());
        }
        let error = auth.authenticate("bloqueado", password).unwrap_err();
        assert!(matches!(error, CasError::Sql { number: 18486, .. }), "{error:?}");
        assert_eq!(auth.get_login("bloqueado").unwrap().failed_attempts, 5);
        drop(held);
        assert!(fs::read_dir(&dir).unwrap().all(|file| !file.unwrap().file_name().to_string_lossy().contains(".tmp.")), "sobrou temporário");

    }

    #[test]
    fn raft_preserva_propriedade_de_papeis_de_servidor() {
        let dir = temp_dir("raft_server_role_owner");
        let _guard = TempGuard(dir.clone());
        let auth = AuthManager::open(&dir).unwrap();
        let seed = det::DetSeed::fresh();
        let owner_id = det::scope(seed, || {
            let owner_id = auth.create_server_role("gestao", None).unwrap();
            auth.create_server_role("operacao", Some("GESTAO")).unwrap();
            assert!(matches!(auth.drop_server_role("gestao"), Err(CasError::Sql { number: 15174, .. })));
            auth.rename_server_role("gestao", "governanca").unwrap();
            owner_id
        });
        drop(auth);

        let auth = AuthManager::open(&dir).unwrap();
        {
            let guard = auth.rd().unwrap();
            assert!(!guard.server_roles.contains_key("gestao"));
            assert_eq!(guard.server_roles["governanca"].principal_id, owner_id);
            assert_eq!(guard.server_roles["operacao"].owner_login, "governanca");
        }
        det::scope(det::DetSeed::fresh(), || {
            assert!(matches!(auth.drop_server_role("governanca"), Err(CasError::Sql { number: 15174, .. })));
            auth.drop_server_role("operacao").unwrap();
            auth.drop_server_role("governanca").unwrap();
        });
        assert!(!auth.server_role_exists("governanca"));

        // Standalone segue a mesma regra de propriedade do Raft.
        auth.create_server_role("gestao_local", None).unwrap();
        auth.create_server_role("operacao_local", Some("gestao_local")).unwrap();
        assert!(matches!(auth.drop_server_role("gestao_local"), Err(CasError::Sql { number: 15174, .. })));
        auth.drop_server_role("operacao_local").unwrap();
        auth.drop_server_role("gestao_local").unwrap();
    }

    #[test]
    fn raft_protege_autoridade_efetiva_na_associacao_de_papeis() {
        let dir = temp_dir("raft_server_role_authority");
        let auth = AuthManager::open(&dir).unwrap();
        let password = generate_random_sa_password();
        let admin = Caller::login("sa");
        let owner = Caller::login("gestor");
        let delegate = Caller::login("operador");
        let target = Caller::login("membro");
        for caller in [&owner, &delegate, &target] {
            auth.create_login_with_options(&caller.login, &password, None, false).unwrap();
        }
        for role in ["administracao", "restricao", "comum"] {
            auth.create_server_role(role, Some(&owner.login)).unwrap();
        }
        let grant = PermVerb::Grant { with_grant_option: false };
        auth.apply_server_permission(&admin, "administracao", Permission::ControlServer, None, grant).unwrap();
        auth.apply_server_permission(&admin, &delegate.login, Permission::AlterAnyServerRole, None, grant).unwrap();
        auth.apply_server_permission(&admin, "restricao", Permission::ControlServer, None, PermVerb::Deny { cascade: false }).unwrap();
        let change = |caller, role, add| auth.add_server_role_member_ex(caller, role, &target.login, add);
        let denied = |caller, role, add| {
            let before = fs::read(dir.join(SECURITY_FILE_NAME)).unwrap();
            let audit = fs::metadata(&auth.audit_path).unwrap().len();
            assert!(matches!(change(caller, role, add), Err(CasError::Sql { number: 15247, .. })));
            assert!(fs::read(dir.join(SECURITY_FILE_NAME)).unwrap() == before);
            assert_eq!(fs::metadata(&auth.audit_path).unwrap().len(), audit);
        };
        det::scope(det::DetSeed::fresh(), || {
            for caller in [&owner, &delegate] {
                denied(caller, "administracao", true);
            }
            assert_eq!(auth.is_server_role_member("administracao", &target.login), Some(false));
            change(&owner, "comum", true).unwrap();
            assert_eq!(auth.is_server_role_member("comum", &target.login), Some(true));
            change(&delegate, "comum", false).unwrap();
            assert_eq!(auth.is_server_role_member("comum", &target.login), Some(false));

            change(&admin, "administracao", true).unwrap();
            denied(&delegate, "administracao", false);
            assert!(auth.has_server_permission(&target, Permission::ControlServer));
            change(&admin, "restricao", true).unwrap();
            assert!(!auth.has_server_permission(&target, Permission::ControlServer));
            denied(&owner, "restricao", false);
            assert_eq!(auth.is_server_role_member("restricao", &target.login), Some(true));
        });

        // Standalone aplica a mesma barreira; só sysadmin retira a restrição.
        denied(&owner, "restricao", false);
        change(&admin, "restricao", false).unwrap();
        assert!(auth.has_server_permission(&target, Permission::ControlServer));
        let reopened = AuthManager::open(&dir).unwrap();
        assert!(reopened.has_server_permission(&target, Permission::ControlServer));
    }

    #[test]
    fn login_raft_bloqueia_tentativas_sem_alterar_estado_replicado() {
        let dir = temp_dir("raft_cluster_lockout");
        let _guard = TempGuard(dir.clone());
        let password = generate_random_sa_password();
        let auth = AuthManager::open_with_sa_password(&dir, Some(&password)).unwrap();
        auth.create_login_with_options("leitor", &password, None, false).unwrap();
        let before = fs::read(dir.join(SECURITY_FILE_NAME)).unwrap();
        for _ in 0..5 {
            assert!(matches!(auth.authenticate_cluster("leitor", "errada"), Err(CasError::Sql { number: 18456, .. })));
        }
        assert!(matches!(auth.authenticate_cluster("leitor", &password), Err(CasError::Sql { number: 18456, .. })));
        assert_eq!(fs::read(dir.join(SECURITY_FILE_NAME)).unwrap(), before);
        let audit = fs::read_to_string(&auth.audit_path).unwrap();
        assert!(audit.contains("cluster_invalid_credentials") && audit.contains("cluster_login_locked_out"));
        assert!(!audit.contains(&password));
        assert!(auth.authenticate_cluster("outro", &password).is_err());
        auth.cluster_failures.lock().unwrap().clear();
        assert!(auth.authenticate_cluster("leitor", &password).is_ok());
    }

    #[test]
    fn login_raft_respeita_deny_connect_de_guest_e_public() {
        let dir = temp_dir("raft_guest_connect");
        let _guard = TempGuard(dir.clone());
        let password = generate_random_sa_password();
        let auth = AuthManager::open_with_sa_password(&dir, Some(&password)).unwrap();
        let id = auth.create_login_with_options("reader", &password, None, false).unwrap();
        assert!(auth.authenticate_cluster("reader", &password).is_ok());
        let spec = PermSpec { class: PermClass::Database, object: None, columns: Vec::new(), permission: Permission::Connect };
        for principal in ["guest", "public"] {
            auth.apply_permission(&Caller::login("sa"), "master", principal, &spec, PermVerb::Deny { cascade: false }, None).unwrap();
            assert!(matches!(auth.authorize_cluster_login("reader", Some(id)), Err(CasError::Sql { number: 18456, .. })));
            assert!(matches!(auth.authenticate_cluster("reader", &password), Err(CasError::Sql { number: 18456, .. })));
            assert_eq!(auth.current_db_user(&Caller::login("reader"), "master").as_deref(), Some("guest"));
            auth.apply_permission(&Caller::login("sa"), "master", principal, &spec, PermVerb::Revoke { cascade: false, grant_option_for: false }, None).unwrap();
            assert!(auth.authorize_cluster_login("reader", Some(id)).is_ok());
        }
    }

    #[test]
    fn test_pbkdf2_hash_and_constant_time_verify() {
        let pw = "SuperSecret#2026!";
        let h1 = hash_password(pw);
        let h2 = hash_password(pw);
        assert_eq!(h1.iterations, PBKDF2_ITERATIONS);
        // Distinct random salts produce different hashes.
        assert_ne!(h1.salt_hex, h2.salt_hex);
        assert_ne!(h1.hash_hex, h2.hash_hex);

        assert!(verify_password(pw, &h1));
        assert!(verify_password(pw, &h2));
        assert!(!verify_password("WrongPassword", &h1));
        assert!(!verify_password("", &h1));

        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abc", b"abcd"));

        // Debug representation must redact salt & hash.
        let dbg = format!("{:?}", h1);
        assert!(dbg.contains("REDACTED"));
        assert!(!dbg.contains(&h1.hash_hex));
        assert!(!dbg.contains(&h1.salt_hex));
    }

    #[test]
    fn test_bootstrap_and_persistence() {
        let dir = temp_dir("bootstrap");
        let _guard = TempGuard(dir.clone());

        let mgr = AuthManager::open_with_sa_password(&dir, Some("InitSa!999")).unwrap();
        let session = mgr.authenticate("sa", "InitSa!999").unwrap();
        assert_eq!(session.login_name, "sa");
        assert!(session.is_sysadmin);
        assert!(session.server_roles.contains(&"sysadmin".to_string()));
        assert!(session.server_roles.contains(&"public".to_string()));

        // Verify built-in server principals & master database principals exist.
        let sp = mgr.sys_server_principals();
        for expected in ["sa", "public", "sysadmin", "securityadmin", "dbcreator"] {
            assert!(
                sp.iter().any(|r| r.name == expected),
                "missing server principal {}",
                expected
            );
        }
        let dp = mgr.sys_database_principals("master");
        for expected in [
            "dbo",
            "public",
            "db_owner",
            "db_datareader",
            "db_datawriter",
            "db_ddladmin",
        ] {
            assert!(
                dp.iter().any(|r| r.name == expected),
                "missing database principal {}",
                expected
            );
        }

        // Create login and reload from disk to verify atomic persistence.
        mgr.create_login("alice", "Alice#1234", Some("appdb")).unwrap();
        drop(mgr);

        let reloaded = AuthManager::open(&dir).unwrap();
        let alice_session = reloaded.authenticate("ALICE", "Alice#1234").unwrap();
        assert_eq!(alice_session.login_name, "alice");
        assert_eq!(alice_session.default_database, "appdb");
        assert!(!alice_session.is_sysadmin);
    }

    #[cfg(windows)]
    #[test]
    fn windows_login_persiste_sid_sem_senha_sql() {
        let who = std::process::Command::new("whoami.exe").output().unwrap();
        assert!(who.status.success());
        let account = String::from_utf8_lossy(&who.stdout);
        let account = account.trim();
        let dir = temp_dir("windows_sid");
        let _guard = TempGuard(dir.clone());
        let mgr = AuthManager::open(&dir).unwrap();
        mgr.create_windows_login(account, None).unwrap();
        let login = mgr.get_login(account).unwrap();
        assert!(login.windows_login);
        assert!(mgr.authenticate(account, "").is_err());
        assert!(mgr.alter_login_password(account, "").is_err());
        assert!(!mgr.authenticate_windows_sid(&login.sid).unwrap().is_sysadmin);
        mgr.create_user_ex("win_db", "win_user", account, None).unwrap();
        assert_eq!(mgr.current_db_user(&mgr.caller(0, account), "win_db").as_deref(), Some("win_user"));
        let user = mgr.database_principals_full("win_db").into_iter().find(|user| user.name == "win_user").unwrap();
        assert_eq!((user.type_code, user.type_desc, user.sid.as_deref()), ("U", "WINDOWS_USER", Some(login.sid.as_slice())));
        let rename = LoginOpts { new_name: Some("outro_login".into()), ..Default::default() };
        assert!(mgr.alter_login(account, &rename, false).is_err());
        let admin = mgr.caller(0, "sa");
        mgr.apply_server_permission(&admin, account, Permission::ConnectSql, None, PermVerb::Deny { cascade: false }).unwrap();
        assert!(mgr.authenticate_windows_sid(&login.sid).is_err());
        mgr.apply_server_permission(&admin, account, Permission::ConnectSql, None, PermVerb::Revoke { cascade: false, grant_option_for: false }).unwrap();
        assert!(mgr.authenticate_windows_sid(&login.sid).is_ok());
        mgr.set_login_disabled(account, true).unwrap();
        drop(mgr);
        let reopened = AuthManager::open(&dir).unwrap();
        assert!(reopened.get_login(account).unwrap().windows_login);
        assert!(reopened.authenticate_windows_sid(&login.sid).is_err());
        assert!(reopened.authenticate_windows_sid(&[1, 1, 0, 0, 0, 0, 0, 5, 7, 0, 0, 0]).is_err());
        let failures: Vec<String> = reopened.read_audit_log().unwrap().into_iter().filter_map(|e| match e {
            AuditEvent::LoginFailure { reason, .. } => Some(reason),
            _ => None,
        }).collect();
        for reason in ["connect_sql_denied", "login_disabled", "unknown_windows_sid"] {
            assert!(failures.iter().any(|r| r == reason), "auditoria sem {reason}: {failures:?}");
        }
    }

    #[test]
    fn test_lockout_after_failed_logins_and_unlock() {
        let dir = temp_dir("lockout");
        let _guard = TempGuard(dir.clone());

        let mgr = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let mut policy = mgr.password_policy().unwrap();
        policy.max_failed_attempts = 3;
        policy.lockout_duration_secs = 600;
        mgr.set_password_policy(policy).unwrap();

        // SEC: bloqueio so existe com CHECK_POLICY = ON.
        mgr.create_login_with_options("bob", "BobGood#99", None, true).unwrap();

        // 3 failed attempts should return SQL error 18456 and trigger lockout.
        for _ in 0..3 {
            let err = mgr.authenticate("bob", "wrong").unwrap_err();
            match err {
                CasError::Sql { number, .. } => assert_eq!(number, SQL_ERR_LOGIN_FAILED),
                other => panic!("expected SQL 18456, got {:?}", other),
            }
        }

        // Even the correct password must fail while locked out (SEC: 18486 como no SQL Server).
        let locked_err = mgr.authenticate("bob", "BobGood#99").unwrap_err();
        match locked_err {
            CasError::Sql { number, .. } => assert_eq!(number, 18486),
            other => panic!("expected SQL 18486 while locked, got {:?}", other),
        }

        let info = mgr.get_login("bob").unwrap();
        assert_eq!(info.failed_attempts, 3);
        assert!(info.locked_until.is_some());

        // Unlocking restores access.
        mgr.unlock_login("bob").unwrap();
        let ok = mgr.authenticate("bob", "BobGood#99").unwrap();
        assert_eq!(ok.login_name, "bob");

        // Disable and re-enable check.
        mgr.set_login_disabled("bob", true).unwrap();
        assert!(mgr.authenticate("bob", "BobGood#99").is_err());
        mgr.set_login_disabled("bob", false).unwrap();
        assert!(mgr.authenticate("bob", "BobGood#99").is_ok());

        // Alter password check.
        mgr.alter_login_password("bob", "NewBob#777").unwrap();
        assert!(mgr.authenticate("bob", "BobGood#99").is_err());
        assert!(mgr.authenticate("bob", "NewBob#777").is_ok());
    }

    #[test]
    fn test_password_policy_enforcement() {
        let dir = temp_dir("policy");
        let _guard = TempGuard(dir.clone());

        let mgr = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let policy = PasswordPolicy {
            enforce_policy: true,
            min_length: 8,
            require_uppercase: true,
            require_lowercase: true,
            require_digit: true,
            require_symbol: true,
            max_failed_attempts: 5,
            lockout_duration_secs: 300,
        };
        mgr.set_password_policy(policy).unwrap();

        // Too short
        assert!(mgr.create_login("u1", "Ab1!", None).is_err());
        // Missing symbol
        assert!(mgr.create_login("u1", "Abcdef12", None).is_err());
        // Missing uppercase
        assert!(mgr.create_login("u1", "abcdef1!", None).is_err());
        // Valid
        assert!(mgr.create_login("u1", "Abcdef1!", None).is_ok());
    }

    #[test]
    fn test_deny_overrides_grant_role_inheritance_and_sysadmin() {
        let dir = temp_dir("rbac");
        let _guard = TempGuard(dir.clone());

        let mgr = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        mgr.create_login("alice", "Alice#123", None).unwrap();
        mgr.create_login("admin2", "Admin2#123", None).unwrap();
        mgr.add_server_role_member("sysadmin", "admin2").unwrap();

        mgr.create_user("sales", "alice_u", "alice").unwrap();
        mgr.create_role("sales", "reporting").unwrap();
        mgr.create_role("sales", "analysts").unwrap();
        // Nested role inheritance: alice_u -> analysts -> reporting
        mgr.add_role_member("sales", "analysts", "alice_u").unwrap();
        mgr.add_role_member("sales", "reporting", "analysts").unwrap();

        // Initially denied by default.
        assert!(mgr
            .check_permission("alice", "sales", Some("dbo.orders"), Permission::Select)
            .is_err());

        // Grant via inherited parent role `reporting`.
        mgr.grant("sales", "reporting", Some("dbo.orders"), Permission::Select, false)
            .unwrap();
        assert!(mgr
            .check_permission("alice", "sales", Some("dbo.orders"), Permission::Select)
            .is_ok());
        // Unqualified table name matches dbo.orders.
        assert!(mgr
            .check_permission("alice", "sales", Some("orders"), Permission::Select)
            .is_ok());
        // Still cannot INSERT.
        assert!(mgr
            .check_permission("alice", "sales", Some("dbo.orders"), Permission::Insert)
            .is_err());

        // Direct DENY overrides inherited GRANT.
        mgr.deny("sales", "alice_u", Some("dbo.orders"), Permission::Select)
            .unwrap();
        assert!(mgr
            .check_permission("alice", "sales", Some("dbo.orders"), Permission::Select)
            .is_err());

        // Revoking the direct DENY restores inherited GRANT.
        mgr.revoke("sales", "alice_u", Some("dbo.orders"), Permission::Select)
            .unwrap();
        assert!(mgr
            .check_permission("alice", "sales", Some("dbo.orders"), Permission::Select)
            .is_ok());

        // Role-level DENY overrides direct user GRANT and fixed role db_datareader.
        mgr.add_role_member("sales", "db_datareader", "alice_u").unwrap();
        mgr.grant("sales", "alice_u", Some("dbo.orders"), Permission::Select, true)
            .unwrap();
        mgr.deny("sales", "analysts", Some("dbo.orders"), Permission::Select)
            .unwrap();
        assert!(mgr
            .check_permission("alice", "sales", Some("dbo.orders"), Permission::Select)
            .is_err());

        // sysadmin bypasses all permission checks (even without a database user or with DENY on public).
        mgr.deny("sales", "public", Some("dbo.orders"), Permission::All)
            .unwrap();
        assert!(mgr
            .check_permission("sa", "sales", Some("dbo.orders"), Permission::Delete)
            .is_ok());
        assert!(mgr
            .check_permission("admin2", "sales", Some("dbo.orders"), Permission::Select)
            .is_ok());
    }

    #[test]
    fn test_audit_log_never_contains_passwords() {
        let dir = temp_dir("audit");
        let _guard = TempGuard(dir.clone());

        let sa_secret = "UltraSecretSaPw_998877!";
        let user_secret = "VeryPrivateUserPw_554433!";
        let wrong_secret = "AttemptedWrongPw_112233!";
        let new_secret = "RotatedSecretPw_667788!";

        let mgr = AuthManager::open_with_sa_password(&dir, Some(sa_secret)).unwrap();
        mgr.create_login("carol", user_secret, None).unwrap();
        let _ = mgr.authenticate("carol", wrong_secret);
        mgr.authenticate("carol", user_secret).unwrap();
        mgr.alter_login_password("carol", new_secret).unwrap();
        mgr.create_user("hr", "carol", "carol").unwrap();
        mgr.grant("hr", "carol", Some("dbo.payroll"), Permission::Select, false)
            .unwrap();

        let raw_log = fs::read_to_string(mgr.audit_log_path()).unwrap();
        for secret in [sa_secret, user_secret, wrong_secret, new_secret] {
            assert!(
                !raw_log.contains(secret),
                "audit log leaked a password!"
            );
        }

        let events = mgr.read_audit_log().unwrap();
        assert!(events
            .iter()
            .any(|e| matches!(e, AuditEvent::LoginSuccess { login_name, .. } if login_name == "carol")));
        assert!(events
            .iter()
            .any(|e| matches!(e, AuditEvent::LoginFailure { login_name, .. } if login_name == "carol")));
        assert!(events
            .iter()
            .any(|e| matches!(e, AuditEvent::PermissionChange { grantee, .. } if grantee == "carol")));
        assert!(events
            .iter()
            .any(|e| matches!(e, AuditEvent::LoginChange { login_name, .. } if login_name == "carol")));
        assert!(events
            .iter()
            .any(|e| matches!(e, AuditEvent::AdminAction { .. })));

        // Also check tabular DMV helpers.
        let (sp_cols, sp_rows) = mgr.sys_server_principals_table();
        assert_eq!(sp_cols[0], "name");
        assert!(sp_rows.iter().any(|r| r[0] == "carol"));

        let (dp_cols, dp_rows) = mgr.sys_database_principals_table("hr");
        assert_eq!(dp_cols[0], "name");
        assert!(dp_rows.iter().any(|r| r[0] == "carol"));
    }

    fn spec(obj: &str, perm: Permission, cols: &[&str]) -> PermSpec {
        PermSpec {
            class: PermClass::Object,
            object: Some(obj.to_string()),
            columns: cols.iter().map(|s| s.to_string()).collect(),
            permission: perm,
        }
    }

    // SEC: GRANT/DENY por objeto, coluna, schema, banco e papel; DENY vence; sysadmin/dbo passam.
    #[test]
    fn sec_permissions_enforced() {
        let dir = temp_dir("secperm");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        m.create_login("tsec_a", "Abc12345", None).unwrap();
        m.create_login("tsec_b", "Abc12345", None).unwrap();
        m.set_database_owner("d1", "tsec_b").unwrap();
        m.create_user_ex("d1", "tsec_a", "tsec_a", None).unwrap();
        let a = Caller::login("tsec_a");
        let b = Caller::login("tsec_b");

        // sem GRANT: negado (229); sysadmin e dono (dbo) passam
        let e = m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &[]).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 229, .. }), "{e:?}");
        assert!(m.authorize_object(&sa, "d1", "dbo", "seg", Permission::Select, &[]).is_ok());
        assert!(m.authorize_object(&b, "d1", "dbo", "seg", Permission::Insert, &[]).is_ok());

        // GRANT SELECT: select passa, insert nao
        m.apply_permission(&sa, "d1", "tsec_a", &spec("dbo.seg", Permission::Select, &[]), PermVerb::Grant { with_grant_option: false }, None).unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &[]).is_ok());
        assert!(m.authorize_object(&a, "d1", "dbo", "seg", Permission::Insert, &[]).is_err());

        // DENY vence GRANT; REVOKE remove o DENY e o GRANT sobra? (REVOKE tira a entrada inteira)
        m.apply_permission(&sa, "d1", "tsec_a", &spec("dbo.seg", Permission::Select, &[]), PermVerb::Deny { cascade: false }, None).unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &[]).is_err());
        m.apply_permission(&sa, "d1", "tsec_a", &spec("dbo.seg", Permission::Select, &[]), PermVerb::Revoke { cascade: false, grant_option_for: false }, None).unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &[]).is_err());

        // por coluna: GRANT SELECT (id) -> 230 em outra coluna
        m.apply_permission(&sa, "d1", "tsec_a", &spec("dbo.seg", Permission::Select, &["id"]), PermVerb::Grant { with_grant_option: false }, None).unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &["id".into()]).is_ok());
        let e = m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &["id".into(), "nome".into()]).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 230, .. }), "{e:?}");

        // papel: db_datareader; db_denydatareader vence
        m.add_role_member_ex("d1", "db_datareader", "tsec_a").unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "qualquer", Permission::Select, &[]).is_ok());
        m.add_role_member_ex("d1", "db_denydatareader", "tsec_a").unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "qualquer", Permission::Select, &[]).is_err());
        m.drop_role_member_ex("d1", "db_denydatareader", "tsec_a").unwrap();

        // GRANT em nivel de banco (CREATE TABLE) e erro 262 sem ele
        let e = m.authorize_database(&a, "d1", Permission::CreateTable).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 262, .. }), "{e:?}");
        m.apply_permission(&sa, "d1", "tsec_a", &PermSpec { class: PermClass::Database, object: None, columns: vec![], permission: Permission::CreateTable }, PermVerb::Grant { with_grant_option: false }, None).unwrap();
        assert!(m.authorize_database(&a, "d1", Permission::CreateTable).is_ok());

        // sem usuario no banco => 916 (nao e banco de sistema)
        let e = m.authorize_object(&Caller::login("tsec_b"), "d2", "dbo", "x", Permission::Select, &[]).unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 916, .. }), "{e:?}");

        // usuario sem GRANT WITH GRANT OPTION nao concede (15247/15151)
        assert!(m.apply_permission(&a, "d1", "tsec_b", &spec("dbo.seg", Permission::Select, &[]), PermVerb::Grant { with_grant_option: false }, None).is_err());
    }

    #[test]
    fn revoke_grant_option_assembly_preserva_references() {
        let dir = temp_dir("revoke_assembly");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        let id = m.create_user_ex("master", "rev_user", "", None).unwrap();
        let spec = PermSpec { class: PermClass::Assembly, object: Some("rev_assembly".into()), columns: vec![], permission: Permission::References };
        m.apply_permission(&sa, "master", "rev_user", &spec, PermVerb::Grant { with_grant_option: true }, None).unwrap();
        m.apply_permission(&sa, "master", "rev_user", &spec, PermVerb::Revoke { cascade: true, grant_option_for: true }, None).unwrap();
        assert!(m.database_permission_rows("master").iter().any(|r| r.grantee_id == id && r.class == PermClass::Assembly
            && r.permission == Permission::References && r.state == PermissionState::Grant));
    }

    #[test]
    fn revoke_sem_as_alcanca_concessao_de_quem_virou_dono() {
        let dir = temp_dir("revoke_dono");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        let dono = m.create_user_ex("master", "dono", "", None).unwrap();
        let alvo = m.create_user_ex("master", "alvo", "", None).unwrap();
        let spec = PermSpec { class: PermClass::Object, object: Some("dbo.t".into()), columns: vec![], permission: Permission::Select };
        m.apply_permission(&sa, "master", "dono", &spec, PermVerb::Grant { with_grant_option: true }, None).unwrap();
        m.apply_permission(&sa, "master", "alvo", &spec, PermVerb::Grant { with_grant_option: false }, Some("dono")).unwrap();
        let revoke = PermVerb::Revoke { cascade: false, grant_option_for: false };
        let coluna = PermSpec { columns: vec!["a".into()], ..spec.clone() };
        m.apply_permissions_on(&sa, "master", &[("alvo".into(), coluna)], revoke, None, dono).unwrap();
        assert!(m.database_permission_rows("master").iter().any(|r| r.grantee_id == alvo
            && r.state == PermissionState::Revoke && r.grantor_id == dono));
        m.apply_permissions_on(&sa, "master", &[("alvo".into(), spec)], revoke, None, dono).unwrap();
        assert!(!m.database_permission_rows("master").iter().any(|r| r.grantee_id == alvo && r.permission == Permission::Select));
    }

    #[test]
    fn cascade_le_arquivo_de_seguranca_023() {
        let dir = temp_dir("cascade_023");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let id = m.create_user_ex("master", "filho", "", None).unwrap();
        m.create_user_ex("master", "pai", "", None).unwrap();
        drop(m);
        let path = dir.join(SECURITY_FILE_NAME);
        // Campos de AuthState em a68d64f: a 0.2.3 descarta os campos que não conhece ao regravar.
        #[derive(Serialize, Deserialize)]
        struct AuthState023 {
            version: u32,
            next_server_principal_id: i32,
            policy: PasswordPolicy,
            logins: BTreeMap<String, LoginRecord>,
            server_roles: BTreeMap<String, ServerRoleRecord>,
            databases: BTreeMap<String, DatabaseSecurity023>,
            #[serde(default)]
            server_permissions: Vec<ServerPermissionEntry>,
        }
        #[derive(Serialize, Deserialize)]
        struct DatabaseSecurity023 {
            next_principal_id: i32,
            users: BTreeMap<String, DatabaseUserRecord>,
            roles: BTreeMap<String, DatabaseRoleRecord>,
            permissions: Vec<PermissionEntry023>,
            owner_login: String,
        }
        #[derive(Serialize, Deserialize)]
        struct PermissionEntry023 {
            grantee: String,
            object: Option<String>,
            permission: Permission,
            state: PermissionState023,
            #[serde(default)]
            class: PermClass,
            #[serde(default)]
            columns: Vec<String>,
            #[serde(default)]
            col_scoped: bool,
            #[serde(default)]
            grantor: String,
        }
        #[derive(Serialize, Deserialize)]
        enum PermissionState023 { Grant, Deny, GrantWithGrantOption }

        let original = fs::read_to_string(&path).unwrap();
        let current: serde_json::Value = serde_json::from_str(&original).unwrap();
        assert_eq!(current["owner_grantors_normalized"], true);
        assert_eq!(current["version"], 1);
        let legacy: AuthState023 = serde_json::from_str(&original).unwrap();
        let mut old = serde_json::to_value(legacy).unwrap();
        assert!(old.get("owner_grantors_normalized").is_none());
        old["databases"]["master"]["permissions"] = serde_json::json!([
            {"grantee":"pai", "object":"dbo.seg", "permission":"Select", "state":"GrantWithGrantOption", "class":"Object", "grantor":""},
            {"grantee":"filho", "object":"dbo.seg", "permission":"Select", "state":"Grant", "class":"Object", "grantor":"pai"},
            {"grantee":"filho", "object":"dbo.seg", "permission":"Update", "state":"Deny", "class":"Object", "grantor":"pai"},
            {"grantee":"filho", "object":"dbo.seg", "permission":"Insert", "state":"Grant", "class":"Object", "grantor":"pai"}
        ]);
        let old_file: AuthState023 = serde_json::from_value(old).unwrap();
        fs::write(&path, serde_json::to_vec(&old_file).unwrap()).unwrap();
        let m = AuthManager::open(&dir).unwrap();
        assert!(m.database_permission_rows("master").iter().filter(|p| p.grantee_id == id && matches!(p.permission, Permission::Update | Permission::Insert))
            .all(|p| p.grantor_id == 1));
        let owner = m.create_user_ex("master", "titular", "", None).unwrap();
        let sa = Caller::login("sa");
        let apply = |grantee: &str, p, cols: &[&str], verb| m.apply_permissions_on(&sa, "master",
            &[(grantee.into(), spec("dbo.seg", p, cols))], verb, None, owner);
        let revoke = PermVerb::Revoke { cascade: false, grant_option_for: false };
        let grant = PermVerb::Grant { with_grant_option: false };
        apply("filho", Permission::Update, &[], grant).unwrap();
        apply("filho", Permission::Insert, &[], PermVerb::Deny { cascade: false }).unwrap();
        let rows = m.database_permission_rows("master");
        assert!(rows.iter().any(|r| r.grantee_id == id && r.permission == Permission::Update && r.state == PermissionState::Grant && r.grantor_is_owner));
        assert!(rows.iter().any(|r| r.grantee_id == id && r.permission == Permission::Insert && r.state == PermissionState::Deny && r.grantor_is_owner));
        apply("filho", Permission::Update, &["a"], revoke).unwrap();
        let err = serde_json::from_slice::<AuthState023>(&fs::read(&path).unwrap()).err().unwrap();
        assert!(err.to_string().contains("unknown variant `Revoke`"));
        apply("filho", Permission::Update, &[], revoke).unwrap();
        apply("filho", Permission::Insert, &[], revoke).unwrap();
        assert!(!m.database_permission_rows("master").iter().any(|r| r.grantee_id == id && matches!(r.permission, Permission::Update | Permission::Insert)));
        let spec = spec("dbo.seg", Permission::Select, &[]);
        assert!(m.database_permission_rows("master").iter().any(|r| r.grantee_id == id && r.permission == Permission::Select));
        m.apply_permissions_on(&sa, "master", &[("pai".into(), spec)],
            PermVerb::Revoke { cascade: true, grant_option_for: true }, None, owner).unwrap();
        drop(m);
        let saved: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["owner_grantors_normalized"], true);
        assert_eq!(saved["version"], 1);
        let m = AuthManager::open(&dir).unwrap();
        assert!(m.database_permission_rows("master").iter().all(|r| r.grantee_id != id || r.permission == Permission::Connect));
        drop(m);
        let legacy: AuthState023 = serde_json::from_value(saved).unwrap();
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let m = AuthManager::open(&dir).unwrap();
        assert!(m.database_permission_rows("master").iter().any(|r| r.permission == Permission::Select && r.grantor_is_owner));
    }

    #[test]
    fn revoke_v2_converge_quando_nos_abrem_antes_e_depois_do_grant_antigo() {
        let antes = TempGuard(temp_dir("grant_antigo_antes"));
        let depois = TempGuard(temp_dir("grant_antigo_depois"));
        let abrir = |dir: &Path| AuthManager::open_with_sa_password(dir, Some("SaPass!123")).unwrap();
        let atualizado = abrir(&antes.0);
        let legado = abrir(&depois.0);
        let sa = Caller::login("sa");
        let delegador = Caller::login("delegador");
        let entries = [("alvo".into(), spec("dbo.seg", Permission::Select, &[]))];
        let seed = det::DetSeed::fresh();
        for m in [&atualizado, &legado] {
            for name in ["delegador", "alvo"] {
                m.create_login(name, "Abc12345", None).unwrap();
                m.create_user_ex("master", name, name, None).unwrap();
            }
            m.add_role_member("master", "db_securityadmin", "delegador").unwrap();
            m.apply_permissions(&sa, "master", &[("delegador".into(), entries[0].1.clone())],
                PermVerb::Grant { with_grant_option: false }, None).unwrap();
            det::scope(seed, || m.apply_permissions(&delegador, "master", &entries,
                PermVerb::Grant { with_grant_option: false }, None)).unwrap();
            assert_eq!(m.rd().unwrap().databases["master"].permissions.iter()
                .find(|p| p.grantee == "alvo").unwrap().grantor, "delegador");
        }
        let path = legado.security_path.clone();
        drop(legado);
        // A 0.2.3 não grava a marca de normalização.
        let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        state.as_object_mut().unwrap().remove("owner_grantors_normalized");
        fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
        let replay = AuthManager::open_for_raft(&depois.0).unwrap();
        assert_eq!(replay.rd().unwrap().databases["master"].permissions.iter()
            .find(|p| p.grantee == "alvo").unwrap().grantor, "delegador");
        let reaberto = abrir(&depois.0);
        let seed = det::DetSeed::fresh();
        for m in [&atualizado, &reaberto, &replay] {
            det::scope(seed, || det::raft_sql_v2_scope(1, || m.apply_permissions(&sa, "master", &entries,
                PermVerb::Revoke { cascade: false, grant_option_for: false }, None))).unwrap();
        }
        let tem_grant = |m: &AuthManager| m.rd().unwrap().databases["master"].permissions.iter()
            .any(|p| p.grantee == "alvo");
        assert_eq!([tem_grant(&atualizado), tem_grant(&reaberto), tem_grant(&replay)], [false; 3]);
    }

    #[test]
    fn membro_de_papel_de_servidor_concede_so_com_as_e_opcao() {
        let dir = temp_dir("grant_as_papel_servidor");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        let role = m.create_server_role("delegador", None).unwrap();
        m.create_server_role("sem_opcao", None).unwrap();
        for name in ["membro", "outro", "alvo"] { m.create_login(name, "Abc12345", None).unwrap(); }
        for name in ["delegador", "sem_opcao"] { m.add_server_role_member_ex(&sa, name, "membro", true).unwrap(); }
        let permission = Permission::ViewServerState;
        for (name, with_grant_option) in [("delegador", true), ("sem_opcao", false)] {
            m.apply_server_permission(&sa, name, permission, None, PermVerb::Grant { with_grant_option }).unwrap();
        }
        let grant = |login, as_principal| m.apply_server_permissions(&Caller::login(login), &[("alvo".into(), permission)], None,
            PermVerb::Grant { with_grant_option: false }, as_principal);
        for (login, as_principal) in [("membro", None), ("membro", Some("membro")), ("membro", Some("sem_opcao")),
            ("outro", Some("delegador")), ("sa", Some("outro"))] {
            assert!(matches!(grant(login, as_principal), Err(CasError::Sql { number: 15247, .. })));
        }
        grant("membro", Some("delegador")).unwrap();
        let alvo = m.login_principal_id("alvo").unwrap();
        assert!(m.server_permission_rows().iter().any(|p| p.grantor_id == role && p.grantee_id == alvo && p.permission == permission));
        let delegate = PermVerb::Grant { with_grant_option: true };
        m.apply_server_permission(&sa, "membro", permission, None, delegate).unwrap();
        for (login, principal) in [("membro", None), ("membro", Some("membro")), ("sa", Some("membro")), ("sa", Some("delegador"))] {
            let r = m.apply_server_permissions(&Caller::login(login), &[("outro".into(), permission)], None, PermVerb::Deny { cascade: false }, principal);
            assert!(matches!(r, Err(CasError::Sql { number: 15247, .. })));
        }
        grant("membro", None).unwrap();
        m.apply_server_permission(&Caller::login("membro"), "alvo", permission, None,
            PermVerb::Revoke { cascade: false, grant_option_for: false }).unwrap();
        assert_eq!(m.server_permission_rows().iter().filter(|p| p.grantee_id == alvo && p.permission == permission).count(), 1);
    }

    #[test]
    fn cascade_servidor_usa_o_concedente_real() {
        let dir = temp_dir("cascade_servidor");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        for name in ["pai", "filho", "neto"] {
            m.create_login(name, "Abc12345", None).unwrap();
        }
        let perm = Permission::ViewServerState;
        for (from, to) in [("sa", "pai"), ("pai", "filho"), ("filho", "neto")] {
            m.apply_server_permission(&Caller::login(from), to, perm, None, PermVerb::Grant { with_grant_option: true }).unwrap();
        }
        let deny = |cascade| m.apply_server_permission(&sa, "pai", perm, None, PermVerb::Deny { cascade });
        assert!(matches!(deny(false), Err(CasError::Sql { number: 4611, .. })));
        assert!(m.has_server_permission(&Caller::login("neto"), perm));
        deny(true).unwrap();
        for name in ["pai", "filho", "neto"] {
            assert!(!m.has_server_permission(&Caller::login(name), perm));
        }
    }

    #[test]
    fn principal_concedente_nao_sai_e_renomeacao_preserva_os_tres_vinculos() {
        let dir = temp_dir("identidade_concedente");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        m.create_user_ex("master", "alvo", "", None).unwrap();
        m.create_role("master", "origem").unwrap();
        let grant = PermVerb::Grant { with_grant_option: false };
        let role = PermSpec { class: PermClass::Role, object: Some("origem".into()), columns: vec![], permission: Permission::Alter };
        let with_option = PermVerb::Grant { with_grant_option: true };
        m.apply_permission(&sa, "master", "origem", &role, with_option, None).unwrap();
        m.apply_permission(&sa, "master", "alvo", &role, grant, Some("origem")).unwrap();
        assert!(matches!(m.drop_role_ex("master", "origem"), Err(CasError::Sql { number: 15284, .. })));
        m.rename_role("master", "origem", "destino").unwrap();
        let guard = m.rd().unwrap();
        let db = guard.db_view("master");
        assert!(db.permissions.iter().any(|p| p.grantor == "destino" && p.object.as_deref() == Some("destino")));
        assert!(db.permissions.iter().any(|p| p.grantee == "destino" && p.object.as_deref() == Some("destino")));
        drop(db);
        drop(guard);

        for name in ["origem", "alvo"] { m.create_login(name, "Abc12345", None).unwrap(); }
        m.apply_server_permission(&sa, "origem", Permission::ViewDefinition, Some("origem"), with_option).unwrap();
        m.apply_server_permissions(&sa, &[("alvo".into(), Permission::ViewDefinition)], Some("origem"), grant, Some("origem")).unwrap();
        assert!(matches!(m.drop_login_ex("origem"), Err(CasError::Sql { number: 15173, .. })));
        m.alter_login("origem", &LoginOpts { new_name: Some("destino".into()), ..Default::default() }, false).unwrap();
        let guard = m.rd().unwrap();
        assert!(guard.server_permissions.iter().any(|p| p.grantor == "destino" && p.object.as_deref() == Some("destino")));
        assert!(guard.server_permissions.iter().any(|p| p.grantee == "destino" && p.object.as_deref() == Some("destino")));
    }

    // SEC: CREATE DATABASE exige dbcreator/sysadmin; papeis de servidor; EXECUTE AS/REVERT.
    #[test]
    fn sec_server_roles_and_execute_as() {
        let dir = temp_dir("secsrv");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        let sa = Caller::login("sa");
        m.create_login("tsec_a", "Abc12345", None).unwrap();
        let a = Caller::login("tsec_a");
        assert!(matches!(m.authorize_create_database(&a), Err(CasError::Sql { number: 262, .. })));
        m.add_server_role_member_ex(&sa, "dbcreator", "tsec_a", true).unwrap();
        assert!(m.authorize_create_database(&a).is_ok());
        assert_eq!(m.is_server_role_member("dbcreator", "tsec_a"), Some(true));
        assert_eq!(m.is_server_role_member("sysadmin", "tsec_a"), Some(false));
        assert_eq!(m.is_server_role_member("nada", "tsec_a"), None);
        // quem nao e sysadmin nao adiciona a sysadmin (15247)
        assert!(m.add_server_role_member_ex(&a, "sysadmin", "tsec_a", true).is_err());
        m.add_server_role_member_ex(&sa, "dbcreator", "tsec_a", false).unwrap();
        assert!(m.authorize_create_database(&a).is_err());

        // EXECUTE AS USER desliga o bypass de sysadmin; REVERT restaura
        m.create_user_ex("master", "tsec_a", "tsec_a", None).unwrap();
        let (_l, u) = m.exec_as(7, &sa, "master", true, "tsec_a", false).unwrap();
        assert_eq!(u.as_deref(), Some("tsec_a"));
        let imp = m.caller(7, "sa");
        assert!(!m.is_sysadmin_caller(&imp));
        assert!(m.authorize_object(&imp, "master", "dbo", "t", Permission::Select, &[]).is_err());
        assert!(m.revert(7).is_some());
        assert!(m.is_sysadmin_caller(&m.caller(7, "sa")));
        // WITH NO REVERT nao reverte
        m.exec_as(8, &sa, "master", true, "tsec_a", true).unwrap();
        assert!(m.revert(8).is_none());
        // usuario inexistente => 15517
        assert!(matches!(m.exec_as(9, &sa, "master", true, "zz", false), Err(CasError::Sql { number: 15517, .. })));
    }

    // SEC: lockout so com CHECK_POLICY=ON; 18486 e UNLOCK; 18470 desabilitado.
    #[test]
    fn sec_lockout_rules() {
        let dir = temp_dir("seclock");
        let _g = TempGuard(dir.clone());
        let m = AuthManager::open_with_sa_password(&dir, Some("SaPass!123")).unwrap();
        m.create_login_with_options("off", "Abc12345", None, false).unwrap();
        m.create_login_with_options("on", "Abc12345", None, true).unwrap();
        for _ in 0..8 {
            let e = m.authenticate("off", "x").unwrap_err();
            assert!(matches!(e, CasError::Sql { number: 18456, .. }));
        }
        assert!(m.authenticate("off", "Abc12345").is_ok());
        for _ in 0..5 {
            let _ = m.authenticate("on", "x");
        }
        let e = m.authenticate("on", "Abc12345").unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 18486, .. }), "{e:?}");
        m.alter_login("on", &LoginOpts { unlock: true, ..Default::default() }, false).unwrap();
        assert!(m.authenticate("on", "Abc12345").is_ok());
        m.set_login_disabled("on", true).unwrap();
        let e = m.authenticate("on", "Abc12345").unwrap_err();
        assert!(matches!(e, CasError::Sql { number: 18470, .. }), "{e:?}");
        assert_eq!(login_error_state(18456), 8);
    }

    #[test]
    fn test_lifecycle_drops_and_fixed_roles() {
        let dir = temp_dir("lifecycle");
        let _guard = TempGuard(dir.clone());

        let cfg = ServerConfig {
            data_dir: dir.clone(),
            ..ServerConfig::default()
        };
        let mgr = AuthManager::from_config_with_sa_password(&cfg, Some("CfgSa!123")).unwrap();
        assert!(mgr.authenticate("sa", "CfgSa!123").is_ok());

        // Cannot drop sa login.
        assert!(mgr.drop_login("sa").is_err());

        mgr.create_login("dave", "Dave!123", None).unwrap();
        mgr.create_user("inv", "dave_u", "dave").unwrap();
        mgr.create_role("inv", "r1").unwrap();
        mgr.create_role("inv", "r2").unwrap();
        mgr.add_role_member("inv", "r1", "dave_u").unwrap();
        mgr.add_role_member("inv", "r2", "r1").unwrap();
        // Circular membership rejected.
        assert!(mgr.add_role_member("inv", "r1", "r2").is_err());

        // Fixed role db_datawriter grants INSERT/UPDATE/DELETE, not SELECT.
        mgr.add_role_member("inv", "db_datawriter", "dave_u").unwrap();
        assert!(mgr
            .check_permission("dave", "inv", Some("dbo.items"), Permission::Insert)
            .is_ok());
        assert!(mgr
            .check_permission("dave", "inv", Some("dbo.items"), Permission::Select)
            .is_err());

        // Drop role member revokes inherited permission.
        mgr.drop_role_member("inv", "db_datawriter", "dave_u").unwrap();
        assert!(mgr
            .check_permission("dave", "inv", Some("dbo.items"), Permission::Insert)
            .is_err());

        // Cannot drop fixed role or dbo user.
        assert!(mgr.drop_role("inv", "db_owner").is_err());
        assert!(mgr.drop_user("inv", "dbo").is_err());

        // Drop custom role, user, login.
        mgr.drop_role("inv", "r2").unwrap();
        mgr.drop_user("inv", "dave_u").unwrap();
        mgr.drop_login("dave").unwrap();
        assert!(mgr.get_login("dave").is_none());

        // Permission parser round-trip.
        assert_eq!("CREATE TABLE".parse::<Permission>().unwrap(), Permission::CreateTable);
        assert_eq!("BACKUP DATABASE".parse::<Permission>().unwrap(), Permission::BackupDatabase);
        assert_eq!("VIEW DEFINITION".parse::<Permission>().unwrap(), Permission::ViewDefinition);
    }

    #[test]
    fn test_default_sa_password_detection_and_random_generator() {
        let pw1 = AuthManager::generate_random_sa_password();
        let pw2 = generate_random_sa_password();
        assert_ne!(pw1, pw2);
        assert!(pw1.len() >= 16);

        let strict_policy = PasswordPolicy {
            enforce_policy: true,
            min_length: 16,
            require_uppercase: true,
            require_lowercase: true,
            require_digit: true,
            require_symbol: true,
            ..PasswordPolicy::default()
        };
        assert!(strict_policy.validate(&pw1).is_ok());
        assert!(strict_policy.validate(&pw2).is_ok());

        let dir_def = temp_dir("default_sa");
        let _g1 = TempGuard(dir_def.clone());
        let mgr_def = AuthManager::open_with_sa_password(&dir_def, Some(DEFAULT_BOOTSTRAP_SA_PASSWORD)).unwrap();
        assert!(mgr_def.is_using_default_sa_password());
        drop(mgr_def);

        // Persists across restart until password is changed.
        let mgr_reopen = AuthManager::open(&dir_def).unwrap();
        assert!(mgr_reopen.is_using_default_sa_password());
        mgr_reopen.alter_login_password("sa", &pw1).unwrap();
        assert!(!mgr_reopen.is_using_default_sa_password());
        drop(mgr_reopen);

        let mgr_after = AuthManager::open(&dir_def).unwrap();
        assert!(!mgr_after.is_using_default_sa_password());

        let dir_explicit = temp_dir("explicit_sa");
        let _g2 = TempGuard(dir_explicit.clone());
        let mgr_explicit = AuthManager::open_with_sa_password(&dir_explicit, Some(&pw2)).unwrap();
        assert!(!mgr_explicit.is_using_default_sa_password());
    }

    #[test]
    fn test_custom_server_roles_lifecycle_membership_and_persistence() {
        let dir = temp_dir("custom_srv_roles");
        let _g = TempGuard(dir.clone());
        let mgr = AuthManager::open_with_sa_password(&dir, Some("SrvRole!123")).unwrap();
        let sa = Caller::login("sa");

        let bob_id = mgr.create_login("bob", "BobPass!123", None).unwrap();
        let bob = Caller::login("bob");
        assert!(mgr.can_manage_server_roles(&sa));
        assert!(!mgr.can_manage_server_roles(&bob));

        // Create custom server role with default owner (sa)
        let role_id = mgr.create_server_role("app_admins", None).unwrap();
        assert!(role_id >= 256);
        assert!(mgr.server_role_exists("app_admins"));
        assert!(mgr.server_role_exists("APP_ADMINS"));

        // Duplicate name against existing server role or login fails with 15025
        let dup_role = mgr.create_server_role("app_admins", None).unwrap_err();
        assert!(matches!(dup_role, CasError::Sql { number: 15025, .. }));
        let dup_login = mgr.create_server_role("bob", None).unwrap_err();
        assert!(matches!(dup_login, CasError::Sql { number: 15025, .. }));

        // Invalid AUTHORIZATION fails with 15151; valid AUTHORIZATION succeeds
        let bad_auth = mgr
            .create_server_role("bad_owner_role", Some("no_such_login"))
            .unwrap_err();
        assert!(matches!(bad_auth, CasError::Sql { number: 15151, .. }));
        let owned_id = mgr.create_server_role("bob_owned_role", Some("bob")).unwrap();
        assert!(owned_id > role_id);

        // Appears in sys_server_principals with type R / SERVER_ROLE / is_fixed_role = false
        let sp = mgr.sys_server_principals();
        let row = sp.iter().find(|r| r.name == "app_admins").expect("custom server role in sys.server_principals");
        assert_eq!(row.principal_id, role_id);
        assert_eq!(row.principal_type, "R");
        assert_eq!(row.type_desc, "SERVER_ROLE");
        assert!(!row.is_fixed_role);

        // Membership + server permission inheritance
        assert_eq!(mgr.is_server_role_member("app_admins", "bob"), Some(false));
        assert_eq!(mgr.is_server_role_member("app_admins", "sa"), Some(false));
        assert_eq!(mgr.is_server_role_member("dbcreator", "sa"), Some(true));

        mgr.add_server_role_member_ex(&sa, "app_admins", "bob", true).unwrap();
        assert_eq!(mgr.is_server_role_member("app_admins", "bob"), Some(true));
        assert!(mgr.server_role_member_rows().contains(&(role_id, bob_id)));

        mgr.apply_server_permission(
            &sa,
            "app_admins",
            Permission::ViewServerState,
            None,
            PermVerb::Grant { with_grant_option: false },
        )
        .unwrap();
        assert!(mgr.has_server_permission(&bob, Permission::ViewServerState));

        // Cannot drop fixed role (15150) or non-empty custom role (15144)
        let drop_fixed = mgr.drop_server_role("sysadmin").unwrap_err();
        assert!(matches!(drop_fixed, CasError::Sql { number: 15150, .. }));
        let drop_non_empty = mgr.drop_server_role("app_admins").unwrap_err();
        assert!(matches!(drop_non_empty, CasError::Sql { number: 15144, .. }));

        // Rename custom server role preserves membership and permissions
        mgr.rename_server_role("app_admins", "ops_admins").unwrap();
        assert!(!mgr.server_role_exists("app_admins"));
        assert!(mgr.server_role_exists("ops_admins"));
        assert_eq!(mgr.is_server_role_member("ops_admins", "bob"), Some(true));
        assert!(mgr.has_server_permission(&bob, Permission::ViewServerState));

        // Persistence across restart
        drop(mgr);
        let mgr2 = AuthManager::open(&dir).unwrap();
        assert!(mgr2.server_role_exists("ops_admins"));
        assert_eq!(mgr2.is_server_role_member("ops_admins", "bob"), Some(true));
        assert!(mgr2.has_server_permission(&bob, Permission::ViewServerState));
        assert!(mgr2.sys_server_principals().iter().any(|r| r.name == "ops_admins" && !r.is_fixed_role));

        // Owner of bob_owned_role can add/drop members on that role
        mgr2.add_server_role_member_ex(&bob, "bob_owned_role", "bob", true).unwrap();
        mgr2.add_server_role_member_ex(&bob, "bob_owned_role", "bob", false).unwrap();
        mgr2.drop_server_role("bob_owned_role").unwrap();

        // Remove bob from ops_admins, then drop succeeds and cleans up permissions
        mgr2.add_server_role_member_ex(&sa, "ops_admins", "bob", false).unwrap();
        assert!(!mgr2.has_server_permission(&bob, Permission::ViewServerState));
        mgr2.drop_server_role("ops_admins").unwrap();
        assert!(!mgr2.server_role_exists("ops_admins"));
        assert_eq!(mgr2.is_server_role_member("ops_admins", "bob"), None);

        let drop_missing = mgr2.drop_server_role("ops_admins").unwrap_err();
        assert!(matches!(drop_missing, CasError::Sql { number: 15151, .. }));
    }

    #[test]
    fn hierarquia_de_permissoes_do_service_broker() {
        use Permission::*;
        for (cobre, coberta) in [(AlterAnyContract, CreateContract), (AlterAnyMessageType, CreateMessageType), (AlterAnyService, CreateService),
            (Alter, CreateQueue), (Alter, CreateService), (Alter, AlterAnyContract), (AlterAnyEndpoint, CreateEndpoint)] {
            assert!(cobre.covers(coberta), "{cobre} deveria cobrir {coberta}");
        }
        assert!(!Alter.covers(CreateEndpoint));
        assert!(!AlterAnyService.covers(CreateQueue));

        let dir = temp_dir("broker_perm");
        let _guard = TempGuard(dir.clone());
        let mgr = AuthManager::open_with_sa_password(&dir, Some("Senha!Forte2026")).unwrap();
        for name in ["ddl", "obj"] {
            mgr.create_login(name, "Senha!Forte2026", None).unwrap();
            mgr.create_user("master", name, name).unwrap();
        }
        mgr.add_role_member_ex("master", "db_ddladmin", "ddl").unwrap();
        let spec = PermSpec { class: PermClass::Schema, object: Some("dbo".into()), columns: Vec::new(), permission: Alter };
        mgr.apply_permission(&Caller::login("sa"), "master", "obj", &spec, PermVerb::Grant { with_grant_option: false }, None).unwrap();
        for perm in [AlterAnyContract, AlterAnyMessageType, AlterAnyService, CreateService] {
            mgr.authorize_database(&Caller::login("ddl"), "master", perm).unwrap();
        }
        // ALTER no schema não é permissão de banco.
        assert!(mgr.authorize_database(&Caller::login("obj"), "master", CreateService).is_err());
    }

    #[test]
    fn alterar_qualquer_assembly_cobre_criacao_e_alteracao() {
        use Permission::*;
        let dir = temp_dir("alter_any_assembly");
        let _guard = TempGuard(dir.clone());
        let mgr = AuthManager::open_with_sa_password(&dir, Some("Senha!Forte2026")).unwrap();
        mgr.create_login("autor", "Senha!Forte2026", None).unwrap();
        mgr.create_user("master", "autor", "autor").unwrap();
        let spec = PermSpec { class: PermClass::Database, object: None, columns: Vec::new(), permission: AlterAnyAssembly };
        mgr.apply_permission(&Caller::login("sa"), "master", "autor", &spec, PermVerb::Grant { with_grant_option: false }, None).unwrap();
        let caller = Caller::login("autor");
        assert_eq!("ALTER ANY ASSEMBLY".parse::<Permission>().unwrap(), AlterAnyAssembly);
        assert_eq!(AlterAnyAssembly.type_code(false), "ALAS");
        assert!(Alter.covers(AlterAnyAssembly));
        assert!(mgr.authorize_database(&caller, "master", CreateAssembly).is_ok());
        assert!(mgr.authorize_securable(&caller, "master", PermClass::Assembly, "outro", Alter).is_ok());
        assert!(mgr.authorize_securable(&caller, "master", PermClass::Assembly, "outro", Control).is_err());
    }

    #[test]
    fn permissao_no_schema_vale_para_o_tipo() {
        use Permission::*;
        use PermClass::{Database, Schema, Type};
        let dir = temp_dir("tipo_schema");
        let _guard = TempGuard(dir.clone());
        let mgr = AuthManager::open_with_sa_password(&dir, Some("Senha!Forte2026")).unwrap();
        let grant = PermVerb::Grant { with_grant_option: false };
        let deny = PermVerb::Deny { cascade: false };
        let spec = |class, permission| {
            let object = match class { Schema => Some("vendas".into()), Type => Some("vendas.ponto".into()), _ => None };
            PermSpec { class, object, columns: Vec::new(), permission }
        };
        let user = |name: &str, entries: &[(PermClass, Permission, PermVerb)]| {
            mgr.create_login(name, "Senha!Forte2026", None).unwrap();
            let id = mgr.create_user("master", name, name).unwrap();
            for &(class, permission, verb) in entries {
                mgr.apply_permission(&Caller::login("sa"), "master", name, &spec(class, permission), verb, None).unwrap();
            }
            (Caller::login(name), id)
        };
        type Caso<'a> = (&'a [(PermClass, Permission, PermVerb)], bool);
        let casos: [Caso; 11] = [
            (&[(Schema, Execute, grant)], true),
            (&[(Schema, Control, grant)], true),
            (&[(Database, Execute, grant)], true),
            (&[(Type, Execute, grant)], true),
            (&[], false),
            (&[(Schema, Alter, grant)], false),
            (&[(Schema, References, grant)], false),
            (&[(Type, Execute, grant), (Schema, Execute, deny)], false),
            (&[(Type, Execute, grant), (Schema, Control, deny)], false),
            (&[(Schema, Execute, grant), (Type, Execute, deny)], false),
            (&[(Database, Execute, grant), (Schema, Execute, deny)], false),
        ];
        for (i, (entries, aceito)) in casos.into_iter().enumerate() {
            let (caller, _) = user(&format!("u{i}"), entries);
            assert_eq!(mgr.authorize_securable(&caller, "master", Type, "vendas.ponto", Execute).is_ok(), aceito, "caso {i}");
        }

        let (opcao, _) = user("opcao", &[(Schema, Execute, PermVerb::Grant { with_grant_option: true })]);
        assert!(mgr.may_grant(&opcao, "master", &spec(Type, Execute)));

        let (dono, id) = user("dono", &[]);
        let usa = || mgr.authorize_owned(&dono, "master", Type, "vendas.ponto", Execute, Some(id));
        usa().unwrap();
        mgr.apply_permission(&Caller::login("sa"), "master", "public", &spec(Type, Execute), deny, None).unwrap();
        assert!(usa().is_err());
    }

    #[test]
    fn hierarquia_de_permissoes_de_banco() {
        use Permission::*;
        for coberta in [CreateTable, CreateView, CreateProcedure, CreateFunction, CreateSchema, CreateRole, CreateAggregate,
            CreateAssembly, AlterAnyUser, AlterAnyRole, AlterAnySchema] {
            assert!(Alter.covers(coberta), "ALTER deveria cobrir {coberta}");
        }
        assert!(AlterAnySchema.covers(CreateSchema) && AlterAnyRole.covers(CreateRole));
        assert!(!Alter.covers(BackupDatabase) && !Alter.covers(AlterLedger) && !Alter.covers(Select));

        let dir = temp_dir("banco_perm");
        let _guard = TempGuard(dir.clone());
        let mgr = AuthManager::open_with_sa_password(&dir, Some("Senha!Forte2026")).unwrap();
        for name in ["banco", "esquema", "todos", "dono"] {
            mgr.create_login(name, "Senha!Forte2026", None).unwrap();
            mgr.create_user("master", name, name).unwrap();
        }
        mgr.add_role_member_ex("master", "db_owner", "dono").unwrap();
        let apply = |user: &str, class, object: Option<&str>, permission, verb| {
            let spec = PermSpec { class, object: object.map(Into::into), columns: Vec::new(), permission };
            mgr.apply_permission(&Caller::login("sa"), "master", user, &spec, verb, None).unwrap();
        };
        let grant = PermVerb::Grant { with_grant_option: false };
        apply("banco", PermClass::Database, None, Alter, grant);
        apply("esquema", PermClass::Schema, Some("dbo"), Alter, grant);
        apply("todos", PermClass::Database, None, AlterAnySchema, grant);

        let banco = Caller::login("banco");
        mgr.authorize_database(&banco, "master", CreateTable).unwrap();
        assert!(mgr.can_manage_principals(&banco, "master", true));
        mgr.authorize_schema_alter(&Caller::login("todos"), "master", "outro").unwrap();

        // ALTER no schema não é permissão de banco (erro 262).
        let esquema = Caller::login("esquema");
        let erro = mgr.authorize_database(&esquema, "master", CreateTable).unwrap_err();
        assert!(matches!(erro, CasError::Sql { number: 262, .. }));
        assert_eq!(mgr.can(&esquema, "master", None, None, AlterAnySchema, &[]), Verdict::Denied);

        for user in ["banco", "dono"] {
            apply(user, PermClass::Database, None, Alter, PermVerb::Deny { cascade: false });
        }
        assert!(mgr.authorize_database(&banco, "master", CreateTable).is_err());
        assert!(!mgr.can_manage_principals(&banco, "master", true));
        for login in ["dono", "sa"] {
            mgr.authorize_database(&Caller::login(login), "master", CreateTable).unwrap();
        }
    }
}
