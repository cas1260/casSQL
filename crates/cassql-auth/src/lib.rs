use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, RwLock};

use cassql_core::{CasError, CasResult, ServerConfig};
use chrono::{DateTime, Duration, Utc};
use pbkdf2::pbkdf2_hmac;
use rand::rngs::OsRng;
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
        OsRng.fill_bytes(&mut salt);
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

/// Generate a cryptographically random strong password for `sa` via `OsRng`
/// that satisfies `PasswordPolicy` (uppercase, lowercase, digit, symbol, 24 chars).
pub fn generate_random_sa_password() -> String {
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const DIGIT: &[u8] = b"23456789";
    const SYMBOL: &[u8] = b"!@#$%^&*-_=+";
    const ALL: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%^&*-_=+";
    const LEN: usize = 24;

    let mut rng = OsRng;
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
    // NOTE: gravadas/listadas/negadas como as outras; o motor nao tem os recursos que elas protegem.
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
    /// SEC: todas as permissoes de servidor (para `sys.fn_builtin_permissions('SERVER')`).
    pub fn server_permissions() -> impl Iterator<Item = (Permission, &'static str, &'static str)> {
        SERVER_PERMS.iter().copied()
    }

    /// Returns true if `self` encompasses `requested` (e.g. `All` or `Control` covers everything).
    pub fn covers(self, requested: Permission) -> bool {
        self == requested
            || self == Permission::All
            || self == Permission::Control
            || (self == Permission::ControlServer && requested.is_server_level())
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
            Permission::CreateSchema => "CRSC",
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
}

impl Caller {
    pub fn login(login: &str) -> Self {
        Self {
            login: login.to_string(),
            as_user: None,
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
        15247 => Some((1, 16)),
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
            other => SERVER_PERMS
                .iter()
                .find(|(_, name, _)| *name == other)
                .map(|(p, _, _)| *p)
                .ok_or_else(|| CasError::Invalid(format!("unknown permission: '{}'", s))),
        }
    }
}

/// Grant/Deny state of a permission entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PermissionState {
    Grant,
    Deny,
    GrantWithGrantOption,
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
    password_hash: PasswordHash,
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
    default_schema: String,
    created_at: DateTime<Utc>,
    modified_at: DateTime<Utc>,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PermClass {
    #[default]
    Database,
    Object,
    Schema,
    User,
    Role,
}

impl PermClass {
    pub fn code(self) -> u8 {
        match self {
            PermClass::Database => 0,
            PermClass::Object => 1,
            PermClass::Schema => 3,
            PermClass::User | PermClass::Role => 4,
        }
    }
    pub fn desc(self) -> &'static str {
        match self {
            PermClass::Database => "DATABASE",
            PermClass::Object => "OBJECT_OR_COLUMN",
            PermClass::Schema => "SCHEMA",
            PermClass::User | PermClass::Role => "DATABASE_PRINCIPAL",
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
    /// SEC: quem concedeu (vazio = dbo).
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

fn default_owner() -> String {
    "sa".to_string()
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
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(user_key.to_string());
        visited.insert("public".to_string());
        queue.push_back(user_key.to_string());
        queue.push_back("public".to_string());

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
        self.users.contains_key(key) || self.roles.contains_key(key)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AuthState {
    version: u32,
    next_server_principal_id: i32,
    policy: PasswordPolicy,
    logins: BTreeMap<String, LoginRecord>,
    server_roles: BTreeMap<String, ServerRoleRecord>,
    databases: BTreeMap<String, DatabaseSecurity>,
    /// SEC: GRANT/DENY de escopo de servidor.
    #[serde(default)]
    server_permissions: Vec<ServerPermissionEntry>,
}

impl AuthState {
    fn bootstrap(sa_password: &str) -> Self {
        let now = Utc::now();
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
                password_hash: PasswordHash::from_password(sa_password),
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
            next_server_principal_id: 256,
            policy: PasswordPolicy::default(),
            logins,
            server_roles,
            databases,
            server_permissions: Vec::new(),
        }
    }
}

/// Persistent SQL Server-compatible Authentication, Authorization, and Audit Manager.
pub struct AuthManager {
    data_dir: PathBuf,
    security_path: PathBuf,
    audit_path: PathBuf,
    state: RwLock<AuthState>,
    /// SEC: contexto de seguranca por sessao (pilha de EXECUTE AS, SQL dinamico). Chave = spid.
    sessions: Mutex<HashMap<u16, SessionSec>>,
}

/// SEC: um nivel de `EXECUTE AS` (a pilha permite REVERT).
#[derive(Debug, Clone)]
struct ExecCtx {
    saved_login: String,
    saved_user: Option<String>,
    no_revert: bool,
}

#[derive(Debug, Clone, Default)]
struct SessionSec {
    stack: Vec<ExecCtx>,
    /// Usuario de banco impersonado (EXECUTE AS USER) — desliga o bypass de sysadmin.
    as_user: Option<String>,
    /// SQL dinamico dentro de procedure: quebra a cadeia de propriedade.
    dynamic: bool,
    /// Login original da conexao (ORIGINAL_LOGIN()).
    original_login: Option<String>,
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
        let data_dir = data_dir.as_ref().to_path_buf();
        fs::create_dir_all(&data_dir)?;
        let security_path = data_dir.join(SECURITY_FILE_NAME);
        let audit_path = data_dir.join(AUDIT_LOG_FILE_NAME);

        let (state, bootstrapped) = if security_path.exists() {
            let content = fs::read_to_string(&security_path)?;
            let mut loaded: AuthState = serde_json::from_str(&content)?;
            let now = Utc::now();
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
            state: RwLock::new(state),
            sessions: Mutex::new(HashMap::new()),
        };

        if bootstrapped {
            let guard = mgr
                .state
                .read()
                .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;
            mgr.persist_state_locked(&guard)?;
            drop(guard);
            mgr.append_audit(&AuditEvent::AdminAction {
                timestamp: Utc::now(),
                actor: "system".to_string(),
                action: "BOOTSTRAP_SECURITY".to_string(),
                target: Some("sa".to_string()),
                database: Some("master".to_string()),
            })?;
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

    /// Generate a cryptographically random strong password for `sa` via `OsRng`
    /// that satisfies `PasswordPolicy`.
    pub fn generate_random_sa_password() -> String {
        generate_random_sa_password()
    }

    /// Returns `true` if the built-in `sa` login currently uses the default bootstrap password.
    pub fn is_using_default_sa_password(&self) -> bool {
        self.rd().is_ok_and(|g| {
            g.logins
                .get("sa")
                .is_some_and(|l| l.password_hash.verify(DEFAULT_BOOTSTRAP_SA_PASSWORD))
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
        self.persist_state_locked(&guard)?;
        drop(guard);
        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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
        let trimmed = name.trim();
        let key = normalize_ident(trimmed);
        if key.is_empty() {
            return Err(CasError::Invalid("login name cannot be empty".to_string()));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        if guard.logins.contains_key(&key) {
            return Err(CasError::Sql {
                number: 15025,
                message: format!("The server principal '{}' already exists.", trimmed),
            });
        }

        if check_policy || guard.policy.enforce_policy {
            guard.policy.validate(password)?;
        }

        let now = Utc::now();
        let principal_id = guard.next_server_principal_id;
        guard.next_server_principal_id += 1;

        let mut roles = BTreeSet::new();
        roles.insert("public".to_string());

        guard.logins.insert(
            key,
            LoginRecord {
                principal_id,
                name: trimmed.to_string(),
                password_hash: PasswordHash::from_password(password),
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
                check_expiration: false,
                must_change: false,
                sid_hex: hex::encode(derive_sid(&normalize_ident(trimmed))),
            },
        );

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: Utc::now(),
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
            login.password_hash = PasswordHash::from_password(new_password);
            login.modified_at = Utc::now();
            login.name.clone()
        };

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: Utc::now(),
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
        login.modified_at = Utc::now();
        let login_display = login.name.clone();

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: Utc::now(),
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
        login.modified_at = Utc::now();
        let login_display = login.name.clone();

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: Utc::now(),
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

        let removed = guard
            .logins
            .remove(&key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", name)))?;

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::LoginChange {
            timestamp: Utc::now(),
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

        let now = Utc::now();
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

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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

        let removed = guard.server_roles.remove(&role_key).expect("checked above");
        guard
            .server_permissions
            .retain(|e| e.grantee != role_key && e.object.as_deref() != Some(role_key.as_str()));

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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
                rec.modified_at = Utc::now();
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
                if perm.object.as_deref() == Some(old_key.as_str()) {
                    perm.object = Some(new_key.clone());
                }
            }
        }

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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
        let role_key = normalize_ident(role_name);
        let login_key = normalize_ident(login_name);
        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        if !guard.server_roles.contains_key(&role_key) {
            return Err(CasError::NotFound(format!("server role '{}'", role_name)));
        }
        let login = guard
            .logins
            .get_mut(&login_key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", login_name)))?;
        login.server_roles.insert(role_key.clone());
        login.modified_at = Utc::now();
        let login_display = login.name.clone();

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
            actor: "sa".to_string(),
            action: format!("ADD_SERVER_ROLE_MEMBER:{}", role_key),
            target: Some(login_display),
            database: None,
        })
    }

    /// Remove a login from a server-level role (cannot remove `public`, nor `sysadmin` from `sa`).
    pub fn drop_server_role_member(&self, role_name: &str, login_name: &str) -> CasResult<()> {
        let role_key = normalize_ident(role_name);
        let login_key = normalize_ident(login_name);
        if role_key == "public" {
            return Err(CasError::Permission(
                "Cannot remove a login from the 'public' server role.".to_string(),
            ));
        }
        if login_key == "sa" && role_key == "sysadmin" {
            return Err(CasError::Permission(
                "Cannot remove 'sa' from the 'sysadmin' server role.".to_string(),
            ));
        }

        let mut guard = self
            .state
            .write()
            .map_err(|_| CasError::Storage("auth lock poisoned".to_string()))?;

        if !guard.server_roles.contains_key(&role_key) {
            return Err(CasError::NotFound(format!("server role '{}'", role_name)));
        }
        let login = guard
            .logins
            .get_mut(&login_key)
            .ok_or_else(|| CasError::NotFound(format!("login '{}'", login_name)))?;
        login.server_roles.remove(&role_key);
        login.modified_at = Utc::now();
        let login_display = login.name.clone();

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
            actor: "sa".to_string(),
            action: format!("DROP_SERVER_ROLE_MEMBER:{}", role_key),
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
        let now = Utc::now();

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

        // SEC: 18470 = conta desabilitada (o SQL Server so informa depois de validar a senha).
        if login.is_disabled && login.password_hash.verify(password) {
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

        if !login.password_hash.verify(password) {
            let mut reason = "invalid_credentials".to_string();
            if login.check_policy {
                login.failed_attempts = login.failed_attempts.saturating_add(1);
                if max_attempts > 0 && login.failed_attempts >= max_attempts {
                    login.locked_until = Some(now + Duration::seconds(lockout_secs.max(1)));
                    reason = "invalid_credentials_account_locked".to_string();
                }
                login.modified_at = now;
                self.persist_state_locked(&guard)?;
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
            self.persist_state_locked(&guard)?;
        }
        drop(guard);

        self.append_audit(&AuditEvent::LoginSuccess {
            timestamp: now,
            login_name: session.login_name.clone(),
            principal_id: session.principal_id,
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

        if !guard.logins.contains_key(&login_key) {
            return Err(CasError::NotFound(format!("login '{}'", login_name)));
        }

        let now = Utc::now();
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
                default_schema: default_schema
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "dbo".to_string()),
                created_at: now,
                modified_at: now,
            },
        );

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
            actor: "sa".to_string(),
            action: "CREATE_USER".to_string(),
            target: Some(user_name.trim().to_string()),
            database: Some(db_key),
        })?;

        Ok(principal_id)
    }

    /// Drop a database user (cannot drop `dbo`).
    pub fn drop_user(&self, db: &str, user_name: &str) -> CasResult<()> {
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
        let removed = db_sec
            .users
            .remove(&user_key)
            .ok_or_else(|| CasError::NotFound(format!("user '{}' in database '{}'", user_name, db)))?;

        for role in db_sec.roles.values_mut() {
            role.members.remove(&user_key);
        }
        db_sec.permissions.retain(|p| p.grantee != user_key);

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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

        let now = Utc::now();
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

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
            actor: "sa".to_string(),
            action: "CREATE_ROLE".to_string(),
            target: Some(role_name.trim().to_string()),
            database: Some(db_key),
        })?;

        Ok(principal_id)
    }

    /// Drop a user-defined database role (cannot drop fixed database roles).
    pub fn drop_role(&self, db: &str, role_name: &str) -> CasResult<()> {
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

        let removed = db_sec
            .roles
            .remove(&role_key)
            .ok_or_else(|| CasError::NotFound(format!("role '{}' in database '{}'", role_name, db)))?;

        for role in db_sec.roles.values_mut() {
            role.members.remove(&role_key);
        }
        db_sec.permissions.retain(|p| p.grantee != role_key);

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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

        let now = Utc::now();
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

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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
        role.modified_at = Utc::now();

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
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

        let now = Utc::now();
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

        // Replace any existing identical (grantee, object, permission) rule.
        if let Some(existing) = db_sec.permissions.iter_mut().find(|p| {
            p.grantee == grantee_key && p.object == obj_norm && p.permission == perm
        }) {
            existing.state = perm_state;
        } else {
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
        }

        self.persist_state_locked(&guard)?;
        drop(guard);

        let action = match perm_state {
            PermissionState::Grant => "GRANT",
            PermissionState::Deny => "DENY",
            PermissionState::GrantWithGrantOption => "GRANT_WITH_GRANT_OPTION",
        };
        self.append_audit(&AuditEvent::PermissionChange {
            timestamp: Utc::now(),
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

        self.persist_state_locked(&guard)?;
        drop(guard);

        self.append_audit(&AuditEvent::PermissionChange {
            timestamp: Utc::now(),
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
            .find(|(_, u)| u.login_name == login_key)
        else {
            return Err(permission_denied_error(login, db, object, perm));
        };

        let effective = db_sec.effective_principals(user_key);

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
                principal_type: "S".to_string(),
                type_desc: "SQL_LOGIN".to_string(),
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
                principal_type: "S".to_string(),
                type_desc: "SQL_USER".to_string(),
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
            timestamp: Utc::now(),
            actor: actor.to_string(),
            action: action.to_string(),
            target: target.map(str::to_string),
            database: database.map(str::to_string),
        })
    }

    /// Read all recorded audit events from `<data_dir>/security_audit.log`.
    pub fn read_audit_log(&self) -> CasResult<Vec<AuditEvent>> {
        if !self.audit_path.exists() {
            return Ok(Vec::new());
        }
        let file = fs::File::open(&self.audit_path)?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let event: AuditEvent = serde_json::from_str(&line)?;
            events.push(event);
        }
        Ok(events)
    }

    fn append_audit(&self, event: &AuditEvent) -> CasResult<()> {
        let mut line = serde_json::to_string(event)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.audit_path)?;
        file.write_all(line.as_bytes())?;
        file.sync_data()?;
        Ok(())
    }

    fn persist_state_locked(&self, state: &AuthState) -> CasResult<()> {
        fs::create_dir_all(&self.data_dir)?;
        let json = serde_json::to_string_pretty(state)?;

        let mut rand_suffix = [0u8; 8];
        OsRng.fill_bytes(&mut rand_suffix);
        let tmp_name = format!(
            "{}.tmp.{}.{}",
            SECURITY_FILE_NAME,
            std::process::id(),
            hex::encode(rand_suffix)
        );
        let tmp_path = self.data_dir.join(tmp_name);

        {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
        }

        fs::rename(&tmp_path, &self.security_path)?;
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
    user: String,
    effective: BTreeSet<String>,
}

fn implied_perm(effective: &BTreeSet<String>, perm: Permission) -> (bool, bool) {
    let has = |r: &str| effective.contains(r);
    let deny = (has("db_denydatareader") && perm == Permission::Select)
        || (has("db_denydatawriter")
            && matches!(perm, Permission::Insert | Permission::Update | Permission::Delete));
    let grant = (has("db_datareader") && perm == Permission::Select)
        || (has("db_datawriter")
            && matches!(perm, Permission::Insert | Permission::Update | Permission::Delete))
        || (has("db_ddladmin")
            && matches!(
                perm,
                Permission::CreateTable
                    | Permission::CreateView
                    | Permission::CreateProcedure
                    | Permission::CreateFunction
                    | Permission::CreateSchema
                    | Permission::Alter
                    | Permission::References
                    | Permission::ViewDefinition
            ))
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
    fn db_view(&self, db_key: &str) -> std::borrow::Cow<'_, DatabaseSecurity> {
        match self.databases.get(db_key) {
            Some(d) => std::borrow::Cow::Borrowed(d),
            None => std::borrow::Cow::Owned(DatabaseSecurity::new_bootstrapped(Utc::now())),
        }
    }

    fn login_is_sysadmin(&self, login_key: &str) -> bool {
        self.logins
            .get(login_key)
            .is_some_and(|l| l.server_roles.contains("sysadmin"))
    }

    /// Contexto de seguranca do chamador no banco; `None` = sem acesso ao banco (erro 916).
    fn resolve_ctx(&self, login_key: &str, as_user: Option<&str>, db_key: &str) -> Option<Ctx> {
        if as_user.is_none() && self.login_is_sysadmin(login_key) {
            return Some(Ctx {
                sysadmin: true,
                dbo: true,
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
                        .find(|(k, u)| {
                            k.as_str() != "dbo" && !u.login_name.is_empty() && u.login_name == login_key
                        })
                        .map(|(k, _)| k.clone())
                }
            }
        };
        let user_key = match user_key {
            Some(k) => k,
            None => {
                if GUEST_DATABASES.contains(&db_key) || db.users.contains_key("guest") {
                    let mut effective = db.effective_principals("guest");
                    effective.insert("guest".to_string());
                    return Some(Ctx {
                        sysadmin: false,
                        dbo: false,
                        user: "guest".to_string(),
                        effective,
                    });
                }
                return None;
            }
        };
        let mut effective = db.effective_principals(&user_key);
        if user_key == "dbo" {
            effective.insert("db_owner".to_string());
        }
        let dbo = user_key == "dbo" || effective.contains("db_owner");
        if !dbo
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
        let (imp_grant, imp_deny) = implied_perm(&ctx.effective, perm);
        let mut table_grant = imp_grant;
        let mut table_deny_hard = imp_deny;
        let mut obj_deny = false;
        let mut col_grant: BTreeSet<String> = BTreeSet::new();
        let mut col_deny: BTreeSet<String> = BTreeSet::new();
        for p in &db.permissions {
            if !ctx.effective.contains(&p.grantee) || !p.permission.covers(perm) {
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
            let is_grant = matches!(
                p.state,
                PermissionState::Grant | PermissionState::GrantWithGrantOption
            );
            if p.columns.is_empty() {
                if is_grant {
                    table_grant = true;
                } else if p.class == PermClass::Object {
                    obj_deny = true;
                } else {
                    table_deny_hard = true;
                }
            } else {
                for c in &p.columns {
                    if is_grant {
                        col_grant.insert(c.clone());
                    } else {
                        col_deny.insert(c.clone());
                    }
                }
            }
        }
        if cols.is_empty() {
            return if table_deny_hard || obj_deny || !table_grant {
                Verdict::Denied
            } else {
                Verdict::Allowed
            };
        }
        let any_col_entry = !col_grant.is_empty() || !col_deny.is_empty();
        for c in cols {
            let c = c.to_ascii_lowercase();
            let blocked = col_deny.contains(&c)
                || table_deny_hard
                || (obj_deny && !col_grant.contains(&c))
                || !(table_grant || col_grant.contains(&c));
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

    /// Permissao de escopo de servidor (sysadmin, papeis fixos e GRANT/DENY de servidor).
    fn server_perm(&self, login_key: &str, perm: Permission, object: Option<&str>) -> bool {
        let Some(login) = self.logins.get(login_key) else {
            return false;
        };
        if login.server_roles.contains("sysadmin") {
            return true;
        }
        let mut principals: BTreeSet<String> = login.server_roles.clone();
        principals.insert(login_key.to_string());
        principals.insert("public".to_string());
        let mut granted = matches!(
            (perm, ()),
            (Permission::ConnectSql, _) | (Permission::ViewAnyDatabase, _)
        );
        let has = |r: &str| login.server_roles.contains(r);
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
            if !principals.contains(&e.grantee) || !e.permission.covers(perm) {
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
                _ => granted = true,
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
    Deny,
    Revoke { cascade: bool },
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

    /// Usuario de banco impersonado (`EXECUTE AS USER`) na sessao, se houver.
    pub fn session_as_user(&self, spid: u16) -> Option<String> {
        self.sess().get(&spid).and_then(|s| s.as_user.clone())
    }

    pub fn caller(&self, spid: u16, login: &str) -> Caller {
        Caller {
            login: login.to_string(),
            as_user: self.session_as_user(spid),
        }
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

    /// SQL dinamico dentro de procedure quebra a cadeia de propriedade; devolve o valor anterior.
    pub fn set_dynamic(&self, spid: u16, on: bool) -> bool {
        let mut s = self.sess();
        if !on && !s.contains_key(&spid) {
            return false;
        }
        let e = s.entry(spid).or_default();
        std::mem::replace(&mut e.dynamic, on)
    }

    pub fn is_dynamic(&self, spid: u16) -> bool {
        self.sess().get(&spid).is_some_and(|s| s.dynamic)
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
        let login_key = normalize_ident(&caller.login);
        let target_key = normalize_ident(target);
        let guard = self.rd()?;
        let (new_login, new_user) = if user_target {
            let db_key = normalize_ident(db);
            let ctx = guard
                .resolve_ctx(&login_key, caller.as_user.as_deref(), &db_key)
                .ok_or_else(|| exec_as_user_error(target))?;
            let dbs = guard.db_view(&db_key);
            let Some(urec) = dbs.users.get(&target_key) else {
                return Err(exec_as_user_error(target));
            };
            let allowed = ctx.sysadmin
                || ctx.dbo
                || ctx.user == target_key
                || dbs.permissions.iter().any(|p| {
                    p.class == PermClass::User
                        && p.object.as_deref() == Some(target_key.as_str())
                        && matches!(p.permission, Permission::Impersonate | Permission::Control)
                        && matches!(p.state, PermissionState::Grant | PermissionState::GrantWithGrantOption)
                        && ctx.effective.contains(&p.grantee)
                });
            if !allowed {
                return Err(exec_as_user_error(target));
            }
            let mapped = if target_key == "dbo" {
                normalize_ident(&dbs.owner_login)
            } else {
                urec.login_name.clone()
            };
            let login_disp = guard
                .logins
                .get(&mapped)
                .map(|l| l.name.clone())
                .unwrap_or_else(|| caller.login.clone());
            (login_disp, Some(urec.name.clone()))
        } else {
            let Some(trec) = guard.logins.get(&target_key) else {
                return Err(exec_as_login_error(target));
            };
            let caller_sys = caller.as_user.is_none() && guard.login_is_sysadmin(&login_key);
            let allowed = caller_sys
                || login_key == target_key
                || guard.server_perm(&login_key, Permission::ControlServer, None)
                || guard.server_perm(&login_key, Permission::Impersonate, Some(&target_key));
            if !allowed {
                return Err(exec_as_login_error(target));
            }
            (trec.name.clone(), None)
        };
        drop(guard);
        let mut sessions = self.sess();
        let s = sessions.entry(spid).or_default();
        if s.original_login.is_none() {
            s.original_login = Some(caller.login.clone());
        }
        s.stack.push(ExecCtx {
            saved_login: caller.login.clone(),
            saved_user: s.as_user.clone(),
            no_revert,
        });
        s.as_user = new_user.clone();
        Ok((new_login, new_user))
    }

    /// Desempilha um EXECUTE AS. `None` = nada a reverter (ou WITH NO REVERT).
    pub fn revert(&self, spid: u16) -> Option<(String, Option<String>)> {
        let mut sessions = self.sess();
        let s = sessions.get_mut(&spid)?;
        if s.stack.last().is_none_or(|c| c.no_revert) {
            return None;
        }
        let ctx = s.stack.pop()?;
        s.as_user = ctx.saved_user.clone();
        if s.stack.is_empty() {
            s.original_login = None;
        }
        Some((ctx.saved_login, ctx.saved_user))
    }

    // -------------------------------------------------------------- autorizacao

    /// Usuario de banco do chamador em `db` (`dbo`, o usuario mapeado, `guest`), ou `None` sem acesso.
    pub fn current_db_user(&self, caller: &Caller, db: &str) -> Option<String> {
        let guard = self.rd().ok()?;
        let key = normalize_ident(&caller.login);
        let ctx = guard.resolve_ctx(&key, caller.as_user.as_deref(), &normalize_ident(db))?;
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
        let key = normalize_ident(&caller.login);
        if guard
            .resolve_ctx(&key, caller.as_user.as_deref(), &normalize_ident(db))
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
            .resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &normalize_ident(db))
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
        let Some(ctx) = guard.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key) else {
            return Verdict::Denied;
        };
        let dbs = guard.db_view(&db_key);
        let schema = schema.map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| "dbo".to_string());
        let name = name.map(|s| s.to_ascii_lowercase()).unwrap_or_default();
        AuthState::verdict(&dbs, &ctx, &schema, &name, perm, cols)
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
        let Some(ctx) = guard.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key) else {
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
        let Some(ctx) = guard.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key) else {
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
        let Some(ctx) = guard.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key) else {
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

    /// TDE basico: registra `ALTER DATABASE x SET ENCRYPTION ON|OFF` (estado apenas; o motor nao cifra paginas).
    pub fn set_database_encryption(&self, db: &str, on: bool) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let mut guard = self.wr()?;
        let now = Utc::now();
        let dbs = guard
            .databases
            .entry(db_key)
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.encrypted = on;
        dbs.encryption_changed = Some(now);
        self.persist_state_locked(&guard)
    }

    /// Bancos com TDE ligado: `(nome, ultima_alteracao)`.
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
        let now = Utc::now();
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
        self.persist_state_locked(&guard)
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
            self.persist_state_locked(&guard)?;
        }
        Ok(())
    }

    /// Renomeia a seguranca de um banco (ALTER DATABASE ... MODIFY NAME).
    pub fn rename_database_security(&self, old: &str, new: &str) -> CasResult<()> {
        let mut guard = self.wr()?;
        if let Some(d) = guard.databases.remove(&normalize_ident(old)) {
            guard.databases.insert(normalize_ident(new), d);
            self.persist_state_locked(&guard)?;
        }
        Ok(())
    }

    // ---------------------------------------------------- GRANT / DENY / REVOKE

    /// Existe `perm` (WITH GRANT OPTION ou CONTROL) para o chamador poder conceder? dbo/db_owner/sysadmin/securityadmin sempre.
    fn can_grant(
        &self,
        guard: &AuthState,
        caller: &Caller,
        db_key: &str,
        spec: &PermSpec,
    ) -> bool {
        let login_key = normalize_ident(&caller.login);
        let Some(ctx) = guard.resolve_ctx(&login_key, caller.as_user.as_deref(), db_key) else {
            return false;
        };
        if ctx.sysadmin || ctx.dbo || ctx.effective.contains("db_securityadmin") {
            return true;
        }
        let dbs = guard.db_view(db_key);
        let target = spec.object.clone();
        dbs.permissions.iter().any(|p| {
            p.state == PermissionState::GrantWithGrantOption
                && ctx.effective.contains(&p.grantee)
                && p.permission.covers(spec.permission)
                && p.class == spec.class
                && (p.object == target
                    || (p.class == PermClass::Object && object_matches(&p.object, &target))
                    || (p.class == PermClass::Database))
        })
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
        let db_key = normalize_ident(db);
        let grantee_key = normalize_ident(grantee);
        let mut guard = self.wr()?;
        // quem pode conceder?
        if !self.can_grant(&guard, caller, &db_key, spec) {
            let what = spec.object.clone().unwrap_or_else(|| db.to_string());
            return Err(if spec.class == PermClass::Database {
                sql_err(15247, "User does not have permission to perform this action.")
            } else {
                sql_err(
                    15151,
                    format!(
                        "Cannot find the object '{}', because it does not exist or you do not have permission.",
                        what
                    ),
                )
            });
        }
        let grantor = grantor_as
            .map(normalize_ident)
            .unwrap_or_else(|| normalize_ident(&caller.as_user.clone().unwrap_or_else(|| {
                guard
                    .db_view(&db_key)
                    .users
                    .iter()
                    .find(|(_, u)| u.login_name == normalize_ident(&caller.login))
                    .map(|(k, _)| k.clone())
                    .unwrap_or_default()
            })));
        let now = Utc::now();
        let dbs = guard
            .databases
            .entry(db_key.clone())
            .or_insert_with(|| DatabaseSecurity::new_bootstrapped(now));
        dbs.ensure_builtin_roles(now);
        if !dbs.has_principal(&grantee_key) && grantee_key != "guest" {
            return Err(sql_err(
                15151,
                format!(
                    "Cannot find the user '{}', because it does not exist or you do not have permission.",
                    grantee
                ),
            ));
        }
        let cols: Vec<String> = spec.columns.iter().map(|c| c.to_ascii_lowercase()).collect();
        let same = |p: &PermissionEntry| {
            p.grantee == grantee_key
                && p.class == spec.class
                && p.object == spec.object
                && p.permission == spec.permission
        };
        match verb {
            PermVerb::Grant { .. } | PermVerb::Deny => {
                let st = match verb {
                    PermVerb::Grant { with_grant_option: true } => PermissionState::GrantWithGrantOption,
                    PermVerb::Grant { .. } => PermissionState::Grant,
                    _ => PermissionState::Deny,
                };
                // Escopo "objeto inteiro" e escopo por coluna sao entradas distintas.
                if cols.is_empty() {
                    dbs.permissions.retain(|p| !(same(p) && !p.col_scoped));
                } else {
                    // GRANT/DENY de uma coluna tira a coluna de entradas do estado oposto.
                    for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped && p.state != st) {
                        p.columns.retain(|c| !cols.contains(c));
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
            PermVerb::Revoke { cascade } => {
                if cols.is_empty() {
                    dbs.permissions.retain(|p| !(same(p) && !p.col_scoped));
                } else {
                    for p in dbs.permissions.iter_mut().filter(|p| same(p) && p.col_scoped) {
                        p.columns.retain(|c| !cols.contains(c));
                    }
                }
                if cascade {
                    dbs.permissions.retain(|p| {
                        !(p.grantor == grantee_key
                            && p.class == spec.class
                            && p.object == spec.object
                            && p.permission == spec.permission)
                    });
                }
            }
        }
        // entradas por coluna que ficaram sem nenhuma coluna somem
        dbs.permissions.retain(|p| !(p.col_scoped && p.columns.is_empty()));
        self.persist_state_locked(&guard)?;
        drop(guard);
        let _ = self.append_audit(&AuditEvent::PermissionChange {
            timestamp: Utc::now(),
            database: db_key,
            grantee: grantee_key,
            object: spec.object.clone(),
            permission: spec.permission,
            action: match verb {
                PermVerb::Grant { .. } => "GRANT",
                PermVerb::Deny => "DENY",
                PermVerb::Revoke { .. } => "REVOKE",
            }
            .to_string(),
        });
        Ok(())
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
        if !self.has_server_permission(caller, Permission::ControlServer) {
            return Err(sql_err(15247, "User does not have permission to perform this action."));
        }
        let grantee_key = normalize_ident(grantee);
        let mut guard = self.wr()?;
        if !guard.logins.contains_key(&grantee_key) && !guard.server_roles.contains_key(&grantee_key) {
            return Err(sql_err(
                15151,
                format!(
                    "Cannot find the server principal '{}', because it does not exist or you do not have permission.",
                    grantee
                ),
            ));
        }
        let obj = object_login.map(normalize_ident);
        guard
            .server_permissions
            .retain(|e| !(e.grantee == grantee_key && e.permission == perm && e.object == obj));
        match verb {
            PermVerb::Grant { with_grant_option } => guard.server_permissions.push(ServerPermissionEntry {
                grantee: grantee_key,
                permission: perm,
                state: if with_grant_option {
                    PermissionState::GrantWithGrantOption
                } else {
                    PermissionState::Grant
                },
                grantor: "sa".to_string(),
                object: obj,
            }),
            PermVerb::Deny => guard.server_permissions.push(ServerPermissionEntry {
                grantee: grantee_key,
                permission: perm,
                state: PermissionState::Deny,
                grantor: "sa".to_string(),
                object: obj,
            }),
            PermVerb::Revoke { .. } => {}
        }
        self.persist_state_locked(&guard)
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
        let now = Utc::now();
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
        if !login_key.is_empty()
            && (dbs.users.iter().any(|(k, u)| k != "dbo" && u.login_name == login_key)
                || normalize_ident(&dbs.owner_login) == login_key)
        {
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
                default_schema: default_schema
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "dbo".to_string()),
                created_at: now,
                modified_at: now,
            },
        );
        self.persist_state_locked(&guard)?;
        drop(guard);
        let _ = self.append_audit(&AuditEvent::AdminAction {
            timestamp: Utc::now(),
            actor: "sa".to_string(),
            action: "CREATE_USER".to_string(),
            target: Some(user_name.trim().to_string()),
            database: Some(db_key),
        });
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
                if !guard.logins.contains_key(&k) {
                    return Err(sql_err(15007, format!("'{}' is not a valid login or you do not have permission.", l)));
                }
                Some(k)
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
            if let Some(lk) = login_checked {
                rec.login_name = lk;
            }
            rec.modified_at = Utc::now();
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
                }
            }
        }
        self.persist_state_locked(&guard)
    }

    /// DROP USER com erros do SQL Server (15151).
    pub fn drop_user_ex(&self, db: &str, user_name: &str) -> CasResult<()> {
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
        self.drop_user(db, user_name)
    }

    /// DROP ROLE com erros do SQL Server (15151 / 15144 / 15150).
    pub fn drop_role_ex(&self, db: &str, role_name: &str) -> CasResult<()> {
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
        self.drop_role(db, role_name)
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
        }
        self.persist_state_locked(&guard)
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

    /// Pode alterar o papel/usuario? dbo/db_owner/sysadmin, db_securityadmin (papeis), db_accessadmin (usuarios), ALTER ANY *.
    pub fn can_manage_principals(&self, caller: &Caller, db: &str, users: bool) -> bool {
        let Ok(guard) = self.rd() else { return false };
        let db_key = normalize_ident(db);
        let Some(ctx) = guard.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key) else {
            return false;
        };
        if ctx.sysadmin || ctx.dbo {
            return true;
        }
        let dbs = guard.db_view(&db_key);
        let need = if users { Permission::AlterAnyUser } else { Permission::AlterAnyRole };
        let role = if users { "db_accessadmin" } else { "db_securityadmin" };
        ctx.effective.contains(role)
            || ctx.effective.contains("db_securityadmin")
            || dbs.permissions.iter().any(|p| {
                ctx.effective.contains(&p.grantee)
                    && p.class == PermClass::Database
                    && matches!(p.state, PermissionState::Grant | PermissionState::GrantWithGrantOption)
                    && (p.permission == need || p.permission == Permission::Control)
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
        let id = self.create_login_with_options(name, password, default_db, check_policy)?;
        if check_expiration || must_change {
            let mut guard = self.wr()?;
            if let Some(l) = guard.logins.get_mut(&normalize_ident(name)) {
                l.check_expiration = check_expiration;
                l.must_change = must_change;
            }
            self.persist_state_locked(&guard)?;
        }
        Ok(id)
    }

    /// ALTER LOGIN (senha, banco default, politica, expiracao, MUST_CHANGE, ENABLE/DISABLE, UNLOCK, NAME).
    pub fn alter_login(&self, name: &str, o: &LoginOpts, self_service: bool) -> CasResult<()> {
        let key = normalize_ident(name);
        let mut guard = self.wr()?;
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
                        Some(old) if login.password_hash.verify(old) => {}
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
                login.password_hash = PasswordHash::from_password(pw);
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
            login.modified_at = Utc::now();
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
                if guard.logins.contains_key(&nk) {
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
                    if e.object.as_deref() == Some(key.as_str()) {
                        e.object = Some(nk.clone());
                    }
                }
            }
        }
        self.persist_state_locked(&guard)
    }

    /// DROP LOGIN com erros SQL (15151 / 15405).
    pub fn drop_login_ex(&self, name: &str) -> CasResult<()> {
        let key = normalize_ident(name);
        if key == "sa" {
            return Err(sql_err(15405, "Cannot use the special principal 'sa'."));
        }
        if !self.rd()?.logins.contains_key(&key) {
            return Err(sql_err(
                15151,
                format!("Cannot drop the login '{}', because it does not exist or you do not have permission.", name),
            ));
        }
        self.drop_login(name)?;
        let mut guard = self.wr()?;
        guard.server_permissions.retain(|e| e.grantee != key && e.object.as_deref() != Some(key.as_str()));
        self.persist_state_locked(&guard)
    }

    /// Adicionar a papel de servidor (erro 15014 papel / 15007 login) com checagem do chamador (15247).
    pub fn add_server_role_member_ex(&self, caller: &Caller, role: &str, login: &str, add: bool) -> CasResult<()> {
        let role_key = normalize_ident(role);
        let login_key = normalize_ident(login);
        {
            let guard = self.rd()?;
            if !guard.server_roles.contains_key(&role_key) {
                return Err(sql_err(15014, format!("'{}' is not a known fixed role.", role)));
            }
            if !guard.logins.contains_key(&login_key) {
                return Err(sql_err(15007, format!("'{}' is not a valid login or you do not have permission.", login)));
            }
            let ckey = normalize_ident(&caller.login);
            let sys = caller.as_user.is_none() && guard.login_is_sysadmin(&ckey);
            let member = guard.logins.get(&ckey).is_some_and(|l| l.server_roles.contains(&role_key));
            let secadmin = guard.logins.get(&ckey).is_some_and(|l| l.server_roles.contains("securityadmin"));
            let owner = caller.as_user.is_none()
                && guard
                    .server_roles
                    .get(&role_key)
                    .is_some_and(|r| !r.is_fixed_role && normalize_ident(&r.owner_login) == ckey);
            let allowed = sys
                || owner
                || (role_key != "sysadmin" && (member || secadmin))
                || (caller.as_user.is_none() && guard.server_perm(&ckey, Permission::AlterAnyServerRole, None));
            if !allowed {
                return Err(sql_err(15247, "User does not have permission to perform this action."));
            }
        }
        if add {
            self.add_server_role_member(role, login)
        } else {
            self.drop_server_role_member(role, login)
        }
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
                let ctx = g.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key)?;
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
        ];
        let list = if name.is_some() { OBJ } else { DBP };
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
        let now = Utc::now();
        let mut rows = Vec::new();
        let owner_key = normalize_ident(&dbs.owner_login);
        for (key, u) in &dbs.users {
            let lk = if key == "dbo" { owner_key.clone() } else { u.login_name.clone() };
            let sid = if lk.is_empty() {
                None
            } else {
                g.logins.get(&lk).map(|l| l.sid()).or_else(|| Some(derive_sid(&lk)))
            };
            rows.push(DbPrincipalFull {
                name: u.name.clone(),
                principal_id: u.principal_id,
                type_code: "S",
                type_desc: "SQL_USER",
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
        dbs.users
            .get(&k)
            .map(|u| u.principal_id)
            .or_else(|| dbs.roles.get(&k).map(|r| r.principal_id))
            .or(match k.as_str() {
                "guest" => Some(2),
                "dbo" => Some(1),
                _ => None,
            })
    }

    pub fn database_permission_rows(&self, db: &str) -> Vec<PermRow> {
        let Ok(g) = self.rd() else { return Vec::new() };
        let dbs = g.db_view(&normalize_ident(db));
        let id_of = |k: &str| -> i32 {
            dbs.users
                .get(k)
                .map(|u| u.principal_id)
                .or_else(|| dbs.roles.get(k).map(|r| r.principal_id))
                .unwrap_or(1)
        };
        let mut rows = Vec::new();
        for u in dbs.users.values() {
            rows.push(PermRow {
                class: PermClass::Database,
                server_scope: false,
                object: None,
                column: None,
                grantee_id: u.principal_id,
                grantor_id: 1,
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
                grantor_id: 1,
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
        let Some(ctx) = g.resolve_ctx(&normalize_ident(&caller.login), caller.as_user.as_deref(), &db_key) else {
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

    fn temp_dir(label: &str) -> PathBuf {
        let mut r = [0u8; 8];
        OsRng.fill_bytes(&mut r);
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
        m.apply_permission(&sa, "d1", "tsec_a", &spec("dbo.seg", Permission::Select, &[]), PermVerb::Deny, None).unwrap();
        assert!(m.authorize_object(&a, "d1", "dbo", "seg", Permission::Select, &[]).is_err());
        m.apply_permission(&sa, "d1", "tsec_a", &spec("dbo.seg", Permission::Select, &[]), PermVerb::Revoke { cascade: false }, None).unwrap();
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
}
