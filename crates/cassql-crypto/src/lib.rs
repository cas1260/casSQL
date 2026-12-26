use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine as _;
use cassql_core::{CasError, CasResult, det};
use pbkdf2::pbkdf2_hmac;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_rustls::TlsAcceptor;

/// AES-256 key size in bytes.
pub const AES_KEY_LEN: usize = 32;
/// AES-GCM standard 96-bit nonce size in bytes.
pub const NONCE_LEN: usize = 12;
/// AES-GCM authentication tag size in bytes.
pub const TAG_LEN: usize = 16;
/// PBKDF2-HMAC-SHA256 salt length in bytes.
pub const KDF_SALT_LEN: usize = 16;
/// PBKDF2-HMAC-SHA256 default iteration count.
pub const KDF_ITERATIONS: u32 = 100_000;

const SMK_FILE_NAME: &str = "smk.json";
const SMK_KEK_FILE_NAME: &str = "smk.kek";
const KEYSTORE_FILE_NAME: &str = "keystore.json";
/// Cópia que `move_database_keys` guarda antes do primeiro rename.
const KEYSTORE_COPY_NAME: &str = "keystore.antes-de-renomear.json";

const BACKUP_MAGIC: &[u8; 8] = b"CSBKENC1";
const BACKUP_MODE_PASSPHRASE: u8 = 1;
const BACKUP_MODE_RAW_KEY: u8 = 2;
const BACKUP_MODE_CERT_KEY: u8 = 3;
const BACKUP_HEADER_LEN: usize = 8 + 1 + 4 + KDF_SALT_LEN; // 29 bytes

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn unix_now_secs() -> u64 {
    det::now_utc().timestamp().max(0) as u64
}

fn to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn normalize_ident(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

fn derive_pbkdf2_key(password: &str, salt: &[u8], iterations: u32) -> [u8; AES_KEY_LEN] {
    let mut key = [0u8; AES_KEY_LEN];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations.max(1), &mut key);
    key
}

fn derive_cert_backup_key(cert_key_material: &[u8], salt: &[u8]) -> [u8; AES_KEY_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(b"casSQL-backup-cert-kdf-v1");
    hasher.update(salt);
    hasher.update(cert_key_material);
    let digest = hasher.finalize();
    let mut key = [0u8; AES_KEY_LEN];
    key.copy_from_slice(&digest);
    key
}

fn atomic_write_secret_file(path: &Path, data: &[u8]) -> CasResult<()> {
    det::ensure_writable()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut rnd = [0u8; 8];
    det::fill_bytes(&mut rnd);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let tmp_path = path.with_file_name(format!(
        "{}.tmp.{}.{}",
        file_name,
        std::process::id(),
        to_hex_lower(&rnd)
    ));

    {
        let mut f = cassql_core::private_fs::create_secret(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    cassql_core::replace::replace_file(&tmp_path, path).inspect_err(|_| { let _ = fs::remove_file(&tmp_path); })?;
    Ok(())
}

// ============================================================================
// 1. Aes256GcmCipher
// ============================================================================

/// Authenticated AES-256-GCM cipher with random 96-bit nonces and optional AAD.
/// Output wire format: `nonce (12 bytes) || ciphertext || auth_tag (16 bytes)`.
pub struct Aes256GcmCipher {
    key: [u8; AES_KEY_LEN],
}

impl fmt::Debug for Aes256GcmCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Aes256GcmCipher")
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl Drop for Aes256GcmCipher {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.key);
    }
}

impl Aes256GcmCipher {
    /// Construct a cipher from a 32-byte AES-256 key.
    pub fn new(key: [u8; AES_KEY_LEN]) -> Self {
        Self { key }
    }

    /// Construct a cipher from a byte slice (must be exactly 32 bytes).
    pub fn from_slice(key: &[u8]) -> CasResult<Self> {
        if key.len() != AES_KEY_LEN {
            return Err(CasError::Invalid(format!(
                "AES-256 key must be {} bytes, got {}",
                AES_KEY_LEN,
                key.len()
            )));
        }
        let mut arr = [0u8; AES_KEY_LEN];
        arr.copy_from_slice(key);
        Ok(Self { key: arr })
    }

    /// Generate a fresh random 256-bit key using OS CSPRNG.
    pub fn generate() -> Self {
        let mut key = [0u8; AES_KEY_LEN];
        det::fill_bytes(&mut key);
        Self { key }
    }

    /// Encrypt `plaintext` with a fresh random 96-bit nonce and optional `aad`.
    /// Returns `nonce (12 bytes) || ciphertext || tag (16 bytes)`.
    pub fn encrypt(&self, plaintext: &[u8], aad: Option<&[u8]>) -> CasResult<Vec<u8>> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        // ponytail: contador avança a cada nonce; a semente muda por lote.
        det::fill_bytes(&mut nonce_bytes);

        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| CasError::Invalid("invalid AES-256 key length".to_string()))?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let payload = Payload {
            msg: plaintext,
            aad: aad.unwrap_or(&[]),
        };
        let ct = cipher
            .encrypt(nonce, payload)
            .map_err(|_| CasError::Storage("AES-256-GCM encryption failed".to_string()))?;

        let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt `nonce || ciphertext || tag` with optional `aad`.
    /// Returns `CasError::Permission` on authentication failure, wrong key, wrong AAD, or tampering.
    pub fn decrypt(&self, data: &[u8], aad: Option<&[u8]>) -> CasResult<Vec<u8>> {
        if data.len() < NONCE_LEN + TAG_LEN {
            return Err(CasError::Permission(
                "AES-256-GCM decryption failed: ciphertext truncated".to_string(),
            ));
        }
        let (nonce_bytes, ct_and_tag) = data.split_at(NONCE_LEN);
        let cipher = Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| CasError::Invalid("invalid AES-256 key length".to_string()))?;
        let nonce = Nonce::from_slice(nonce_bytes);
        let payload = Payload {
            msg: ct_and_tag,
            aad: aad.unwrap_or(&[]),
        };
        cipher.decrypt(nonce, payload).map_err(|_| {
            CasError::Permission(
                "AES-256-GCM decryption failed: invalid key, AAD, or tampered data".to_string(),
            )
        })
    }
}

// ============================================================================
// 2. KeyHierarchy (SMK -> DMK -> Symmetric Keys & Certificates)
// ============================================================================

/// How a certificate's private key material is encrypted at rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyProtectionScope {
    ServiceMasterKey,
    DatabaseMasterKey,
}

/// Public metadata for a stored database certificate (never includes private key bytes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CertificateMetadata {
    pub name: String,
    pub database: String,
    pub subject: String,
    pub serial_hex: String,
    pub thumbprint_sha256: String,
    pub created_at_unix: u64,
    pub valid_until_unix: u64,
    pub public_cert_der_b64: String,
    pub protection_scope: KeyProtectionScope,
}

#[derive(Clone, Serialize, Deserialize)]
struct SmkEnvelope {
    version: u32,
    passphrase_protected: bool,
    iterations: u32,
    salt_b64: String,
    encrypted_smk_b64: String,
    created_at_unix: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct DmkEntry {
    iterations: u32,
    salt_b64: String,
    encrypted_by_password_b64: String,
    encrypted_by_smk_b64: Option<String>,
    created_at_unix: u64,
    modified_at_unix: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct SymmetricKeyEntry {
    name: String,
    algorithm: String,
    encrypted_key_b64: String,
    created_at_unix: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct CertificateEntry {
    metadata: CertificateMetadata,
    encrypted_private_key_b64: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct DatabaseKeyStore {
    /// Nome do banco quando as chaves foram criadas, se ele foi renomeado depois. Entra na autenticação da cifra, que não
    /// pode ser refeita sem a senha da master key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_as: Option<String>,
    dmk: Option<DmkEntry>,
    symmetric_keys: BTreeMap<String, SymmetricKeyEntry>,
    certificates: BTreeMap<String, CertificateEntry>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct KeyStoreFile {
    version: u32,
    databases: BTreeMap<String, DatabaseKeyStore>,
}

impl KeyStoreFile {
    fn has_keys(&self) -> bool {
        self.databases.values().any(|d| d.dmk.is_some() || !d.symmetric_keys.is_empty() || !d.certificates.is_empty())
    }
}

/// `None`: o arquivo não existe. Ilegível é erro, nunca vazio.
fn read_keystore(path: &Path) -> CasResult<Option<KeyStoreFile>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    serde_json::from_slice(&fs::read(path)?).map(Some).map_err(|e| CasError::Storage(format!(
        "{} ilegível (linha {}, coluna {}). Nada foi alterado; restaure o arquivo de uma cópia da pasta de dados.",
        path.file_name().unwrap_or_default().to_string_lossy(), e.line(), e.column()
    )))
}

/// 33094: falha na chave mestra do serviço, como no SQL Server.
fn missing_key_files(names: &[&str]) -> CasError {
    CasError::Sql {
        number: 33094,
        message: format!("Falta na pasta de dados: {}. Sem isso as chaves e os certificados existentes não abrem. Nada foi alterado; \
            restaure de uma cópia da pasta de dados e repita o comando. Não é preciso reiniciar o servidor.", names.join(", ")),
    }
}

struct SecretKeyBytes([u8; AES_KEY_LEN]);

impl Drop for SecretKeyBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// SQL Server-compatible Encryption Key Hierarchy:
/// - Service Master Key (SMK)
/// - Per-database Database Master Key (DMK, password-protected via PBKDF2-SHA256 + AES-256-GCM)
/// - Database Symmetric Keys (encrypted at rest by DMK)
/// - Database Certificates (metadata + encrypted private key material)
pub struct KeyHierarchy {
    data_dir: PathBuf,
    keystore_path: PathBuf,
    smk: SecretKeyBytes,
    store: RwLock<KeyStoreFile>,
    /// Último `keystore.json` gravado. Chave que não chegou ao disco não pode valer.
    saved: RwLock<KeyStoreFile>,
    open_dmks: RwLock<BTreeMap<String, SecretKeyBytes>>,
}

impl fmt::Debug for KeyHierarchy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyHierarchy")
            .field("data_dir", &self.data_dir)
            .field("keystore_path", &self.keystore_path)
            .field("smk", &"[REDACTED]")
            .finish()
    }
}

impl KeyHierarchy {
    /// Open or initialize the key hierarchy in `data_dir`.
    /// When `smk_passphrase` is `Some`, the SMK is wrapped/unwrapped using PBKDF2-HMAC-SHA256 + AES-256-GCM.
    /// When `None`, the SMK is wrapped using a local key-encryption key stored with `0o600` permissions.
    pub fn open(data_dir: impl AsRef<Path>, smk_passphrase: Option<&str>) -> CasResult<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        fs::create_dir_all(&data_dir)?;
        let smk_path = data_dir.join(SMK_FILE_NAME);
        let kek_path = data_dir.join(SMK_KEK_FILE_NAME);
        let keystore_path = data_dir.join(KEYSTORE_FILE_NAME);
        let (has_smk, has_kek) = (smk_path.try_exists()?, kek_path.try_exists()?);
        let stored = read_keystore(&keystore_path)?;
        let copy = if stored.is_none() { read_keystore(&data_dir.join(KEYSTORE_COPY_NAME))? } else { None };
        // Uma chave nova no lugar da perdida tornaria ilegível tudo o que a antiga cifrou.
        if stored.as_ref().or(copy.as_ref()).is_some_and(KeyStoreFile::has_keys) && (!has_smk || stored.is_none()) {
            let lost = [(!has_smk, SMK_FILE_NAME), (!has_smk && !has_kek && smk_passphrase.is_none(), SMK_KEK_FILE_NAME), (stored.is_none(), KEYSTORE_FILE_NAME)];
            return Err(missing_key_files(&lost.iter().filter(|(lost, _)| *lost).map(|(_, name)| *name).collect::<Vec<_>>()));
        }
        // Daqui não dá para saber qual dos dois casos é: os arquivos restantes são os mesmos.
        if stored.is_none() && (has_smk || has_kek) {
            tracing::warn!(path = %keystore_path.display(), "keystore.json não existe e será criado vazio. É normal se a primeira criação das chaves foi \
                interrompida. Se já havia chaves ou certificados, pare o servidor e restaure o arquivo de uma cópia da pasta de dados");
        }
        // Inclui chaves gravadas por versões que não restringiam a DACL no Windows.
        for path in [&smk_path, &kek_path, &keystore_path] {
            if path.try_exists()? { cassql_core::private_fs::protect(path); }
        }
        let read_kek = || -> CasResult<[u8; AES_KEY_LEN]> {
            if !has_kek {
                return Err(missing_key_files(&[SMK_KEK_FILE_NAME]));
            }
            fs::read(&kek_path)?.try_into()
                .map_err(|_| CasError::Permission("Service Master Key wrapping key is corrupted".to_string()))
        };

        let smk = if has_smk {
            let text = fs::read_to_string(&smk_path)?;
            let env: SmkEnvelope = serde_json::from_str(&text)?;
            let salt = BASE64_STD
                .decode(&env.salt_b64)
                .map_err(|e| CasError::Serde(e.to_string()))?;
            let enc = BASE64_STD
                .decode(&env.encrypted_smk_b64)
                .map_err(|e| CasError::Serde(e.to_string()))?;

            let mut wrapping_key = if env.passphrase_protected {
                let pass = smk_passphrase.ok_or_else(|| {
                    CasError::Permission(
                        "Service Master Key requires a passphrase to unlock".to_string(),
                    )
                })?;
                derive_pbkdf2_key(pass, &salt, env.iterations)
            } else {
                read_kek()?
            };

            let cipher = Aes256GcmCipher::new(wrapping_key);
            zeroize_bytes(&mut wrapping_key);
            let mut plain = cipher.decrypt(&enc, Some(b"casSQL-SMK-v1"))?;
            if plain.len() != AES_KEY_LEN {
                zeroize_bytes(&mut plain);
                return Err(CasError::Storage("corrupted SMK length".to_string()));
            }
            let mut arr = [0u8; AES_KEY_LEN];
            arr.copy_from_slice(&plain);
            zeroize_bytes(&mut plain);
            SecretKeyBytes(arr)
        } else {
            let mut smk_bytes = [0u8; AES_KEY_LEN];
            det::fill_bytes(&mut smk_bytes);

            let mut salt = [0u8; KDF_SALT_LEN];
            det::fill_bytes(&mut salt);

            let (passphrase_protected, iterations, mut wrapping_key) = match smk_passphrase {
                Some(pass) => (true, KDF_ITERATIONS, derive_pbkdf2_key(pass, &salt, KDF_ITERATIONS)),
                None => {
                    let mut kek = [0u8; AES_KEY_LEN];
                    det::fill_bytes(&mut kek);
                    // Criação interrompida: a que já existe fica. Se era perda dos outros dois arquivos, eles ainda abrem quando voltarem.
                    if has_kek { kek = read_kek()?; } else { atomic_write_secret_file(&kek_path, &kek)?; }
                    (false, 0, kek)
                }
            };

            let cipher = Aes256GcmCipher::new(wrapping_key);
            zeroize_bytes(&mut wrapping_key);
            let enc_smk = cipher.encrypt(&smk_bytes, Some(b"casSQL-SMK-v1"))?;

            let env = SmkEnvelope {
                version: 1,
                passphrase_protected,
                iterations,
                salt_b64: BASE64_STD.encode(salt),
                encrypted_smk_b64: BASE64_STD.encode(enc_smk),
                created_at_unix: unix_now_secs(),
            };
            let json = serde_json::to_vec_pretty(&env)?;
            atomic_write_secret_file(&smk_path, &json)?;
            SecretKeyBytes(smk_bytes)
        };

        let store = if let Some(stored) = stored {
            stored
        } else {
            let init = KeyStoreFile {
                version: 1,
                databases: BTreeMap::new(),
            };
            let json = serde_json::to_vec_pretty(&init)?;
            atomic_write_secret_file(&keystore_path, &json)?;
            init
        };

        Ok(Self {
            data_dir,
            keystore_path,
            smk,
            store: RwLock::new(store.clone()),
            saved: RwLock::new(store),
            open_dmks: RwLock::new(BTreeMap::new()),
        })
    }

    /// Há algo guardado em `keystore.json` em algum destes nomes de banco? Não usa a chave do serviço.
    pub fn has_database_keys(data_dir: &Path, names: &[&str]) -> CasResult<bool> {
        Ok(read_keystore(&data_dir.join(KEYSTORE_FILE_NAME))?
            .is_some_and(|file| names.iter().any(|name| file.databases.contains_key(&normalize_ident(name)))))
    }

    /// Return the path to `keystore.json`.
    pub fn keystore_path(&self) -> &Path {
        &self.keystore_path
    }

    /// Encrypt arbitrary service-level secret bytes directly under the Service Master Key.
    pub fn encrypt_with_smk(&self, plaintext: &[u8], aad: Option<&[u8]>) -> CasResult<Vec<u8>> {
        let cipher = Aes256GcmCipher::new(self.smk.0);
        cipher.encrypt(plaintext, aad)
    }

    /// Decrypt arbitrary service-level secret bytes under the Service Master Key.
    pub fn decrypt_with_smk(&self, ciphertext: &[u8], aad: Option<&[u8]>) -> CasResult<Vec<u8>> {
        let cipher = Aes256GcmCipher::new(self.smk.0);
        cipher.decrypt(ciphertext, aad)
    }

    /// Create a new Database Master Key (DMK) for `db`, protected by `password`
    /// via PBKDF2-HMAC-SHA256 + AES-256-GCM, and leave it open in memory.
    pub fn create_database_master_key(&self, db: &str, password: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        if db_key.is_empty() {
            return Err(CasError::Invalid("database name cannot be empty".to_string()));
        }
        if password.is_empty() {
            return Err(CasError::Invalid("DMK password cannot be empty".to_string()));
        }

        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;

        let db_store = store_guard.databases.entry(db_key.clone()).or_default();
        let bound_to = db_store.created_as.clone().unwrap_or_else(|| db_key.clone());
        if db_store.dmk.is_some() {
            return Err(CasError::Invalid(format!(
                "Database Master Key already exists for database '{}'",
                db
            )));
        }

        let mut dmk_bytes = [0u8; AES_KEY_LEN];
        det::fill_bytes(&mut dmk_bytes);

        let mut salt = [0u8; KDF_SALT_LEN];
        det::fill_bytes(&mut salt);

        let aad = format!("casSQL-DMK-v1:{}", bound_to);
        let mut pw_key = derive_pbkdf2_key(password, &salt, KDF_ITERATIONS);
        let pw_cipher = Aes256GcmCipher::new(pw_key);
        zeroize_bytes(&mut pw_key);
        let enc_by_pw = pw_cipher.encrypt(&dmk_bytes, Some(aad.as_bytes()))?;

        let now = unix_now_secs();
        db_store.dmk = Some(DmkEntry {
            iterations: KDF_ITERATIONS,
            salt_b64: BASE64_STD.encode(salt),
            encrypted_by_password_b64: BASE64_STD.encode(enc_by_pw),
            encrypted_by_smk_b64: None,
            created_at_unix: now,
            modified_at_unix: now,
        });

        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })?;
        drop(store_guard);

        let mut open_guard = self
            .open_dmks
            .write()
            .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open_guard.insert(db_key, SecretKeyBytes(dmk_bytes));
        Ok(())
    }

    /// Enable automatic Service Master Key protection for an already-open DMK
    /// (`ALTER MASTER KEY ADD ENCRYPTION BY SERVICE MASTER KEY`).
    pub fn add_smk_encryption_to_dmk(&self, db: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let dmk_copy = {
            let open_guard = self
                .open_dmks
                .read()
                .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
            let open = open_guard.get(&db_key).ok_or_else(|| {
                CasError::Permission(format!(
                    "Database Master Key for '{}' is not open",
                    db
                ))
            })?;
            open.0
        };

        let aad = format!("casSQL-DMK-SMK-v1:{}", self.bound_name(&db_key));
        let smk_cipher = Aes256GcmCipher::new(self.smk.0);
        let enc_by_smk = smk_cipher.encrypt(&dmk_copy, Some(aad.as_bytes()))?;
        let mut dmk_tmp = dmk_copy;
        zeroize_bytes(&mut dmk_tmp);

        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let entry = store_guard
            .databases
            .get_mut(&db_key)
            .and_then(|d| d.dmk.as_mut())
            .ok_or_else(|| CasError::NotFound(format!("DMK for database '{}'", db)))?;
        entry.encrypted_by_smk_b64 = Some(BASE64_STD.encode(enc_by_smk));
        entry.modified_at_unix = unix_now_secs();
        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })
    }

    /// Open a Database Master Key into memory by decrypting it with `password`.
    /// Wrong password cleanly returns `CasError::Permission`.
    pub fn open_database_master_key(&self, db: &str, password: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let store_guard = self
            .store
            .read()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let entry = store_guard
            .databases
            .get(&db_key)
            .and_then(|d| d.dmk.as_ref())
            .ok_or_else(|| CasError::NotFound(format!("DMK for database '{}'", db)))?;

        let salt = BASE64_STD
            .decode(&entry.salt_b64)
            .map_err(|e| CasError::Serde(e.to_string()))?;
        let enc = BASE64_STD
            .decode(&entry.encrypted_by_password_b64)
            .map_err(|e| CasError::Serde(e.to_string()))?;
        let iterations = entry.iterations;
        drop(store_guard);

        let aad = format!("casSQL-DMK-v1:{}", self.bound_name(&db_key));
        let mut pw_key = derive_pbkdf2_key(password, &salt, iterations);
        let pw_cipher = Aes256GcmCipher::new(pw_key);
        zeroize_bytes(&mut pw_key);

        let mut plain = pw_cipher.decrypt(&enc, Some(aad.as_bytes()))?;
        if plain.len() != AES_KEY_LEN {
            zeroize_bytes(&mut plain);
            return Err(CasError::Storage("corrupted DMK key material".to_string()));
        }
        let mut arr = [0u8; AES_KEY_LEN];
        arr.copy_from_slice(&plain);
        zeroize_bytes(&mut plain);

        let mut open_guard = self
            .open_dmks
            .write()
            .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open_guard.insert(db_key, SecretKeyBytes(arr));
        Ok(())
    }

    /// Open a Database Master Key using the Service Master Key (if SMK encryption was added).
    pub fn open_database_master_key_by_smk(&self, db: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let store_guard = self
            .store
            .read()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let enc_b64 = store_guard
            .databases
            .get(&db_key)
            .and_then(|d| d.dmk.as_ref())
            .and_then(|e| e.encrypted_by_smk_b64.clone())
            .ok_or_else(|| {
                CasError::Permission(format!(
                    "DMK for database '{}' is not protected by Service Master Key",
                    db
                ))
            })?;
        drop(store_guard);

        let enc = BASE64_STD
            .decode(&enc_b64)
            .map_err(|e| CasError::Serde(e.to_string()))?;
        let aad = format!("casSQL-DMK-SMK-v1:{}", self.bound_name(&db_key));
        let smk_cipher = Aes256GcmCipher::new(self.smk.0);
        let mut plain = smk_cipher.decrypt(&enc, Some(aad.as_bytes()))?;
        if plain.len() != AES_KEY_LEN {
            zeroize_bytes(&mut plain);
            return Err(CasError::Storage("corrupted DMK key material".to_string()));
        }
        let mut arr = [0u8; AES_KEY_LEN];
        arr.copy_from_slice(&plain);
        zeroize_bytes(&mut plain);

        let mut open_guard = self
            .open_dmks
            .write()
            .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open_guard.insert(db_key, SecretKeyBytes(arr));
        Ok(())
    }

    /// Close (evict and zeroize from memory) a Database Master Key.
    pub fn close_database_master_key(&self, db: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let mut open_guard = self
            .open_dmks
            .write()
            .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open_guard.remove(&db_key);
        Ok(())
    }

    /// Returns whether the Database Master Key for `db` is currently open in memory.
    pub fn is_database_master_key_open(&self, db: &str) -> bool {
        let db_key = normalize_ident(db);
        self.open_dmks
            .read()
            .map(|g| g.contains_key(&db_key))
            .unwrap_or(false)
    }

    /// Returns whether a Database Master Key exists for `db` in the keystore.
    pub fn has_database_master_key(&self, db: &str) -> bool {
        let db_key = normalize_ident(db);
        self.store
            .read()
            .map(|g| g.databases.get(&db_key).and_then(|d| d.dmk.as_ref()).is_some())
            .unwrap_or(false)
    }

    /// Drop the Database Master Key for `db` (`DROP MASTER KEY`), persisting the change
    /// and evicting/zeroizing any open in-memory copy.
    ///
    /// Returns `CasError::NotFound` if `db` has no DMK, and `CasError::Invalid` if any
    /// symmetric key or DMK-protected certificate still depends on it.
    pub fn drop_database_master_key(&self, db: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        if db_key.is_empty() {
            return Err(CasError::Invalid("database name cannot be empty".to_string()));
        }

        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let db_store = store_guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("DMK for database '{}'", db)))?;
        if db_store.dmk.is_none() {
            return Err(CasError::NotFound(format!("DMK for database '{}'", db)));
        }

        if let Some(sym) = db_store.symmetric_keys.values().next() {
            return Err(CasError::Invalid(format!(
                "The master key cannot be dropped because symmetric key '{}' is encrypted by it.",
                sym.name
            )));
        }
        if let Some(cert) = db_store
            .certificates
            .values()
            .find(|c| c.metadata.protection_scope == KeyProtectionScope::DatabaseMasterKey)
        {
            return Err(CasError::Invalid(format!(
                "The master key cannot be dropped because certificate '{}' is encrypted by it.",
                cert.metadata.name
            )));
        }

        db_store.dmk = None;
        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })?;
        drop(store_guard);

        let mut open_guard = self
            .open_dmks
            .write()
            .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open_guard.remove(&db_key);
        Ok(())
    }

    /// Create a named AES-256 symmetric key in `db`, encrypted on disk by the database's open DMK.
    pub fn create_symmetric_key(&self, db: &str, key_name: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let sym_key_id = normalize_ident(key_name);
        if db_key.is_empty() || sym_key_id.is_empty() {
            return Err(CasError::Invalid(
                "database and symmetric key name cannot be empty".to_string(),
            ));
        }

        let dmk_bytes = self.require_open_dmk(&db_key)?;
        let dmk_cipher = Aes256GcmCipher::new(dmk_bytes);

        let mut raw_sym = [0u8; AES_KEY_LEN];
        det::fill_bytes(&mut raw_sym);
        let aad = format!("casSQL-SYM-v1:{}:{}", self.bound_name(&db_key), sym_key_id);
        let enc_sym = dmk_cipher.encrypt(&raw_sym, Some(aad.as_bytes()))?;
        zeroize_bytes(&mut raw_sym);

        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let db_store = store_guard.databases.entry(db_key).or_default();
        if db_store.symmetric_keys.contains_key(&sym_key_id) {
            return Err(CasError::Invalid(format!(
                "symmetric key '{}' already exists in database '{}'",
                key_name, db
            )));
        }

        db_store.symmetric_keys.insert(
            sym_key_id,
            SymmetricKeyEntry {
                name: key_name.trim().to_string(),
                algorithm: "AES_256".to_string(),
                encrypted_key_b64: BASE64_STD.encode(enc_sym),
                created_at_unix: unix_now_secs(),
            },
        );
        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })
    }

    /// List symmetric key names defined in `db`.
    pub fn list_symmetric_keys(&self, db: &str) -> Vec<String> {
        let db_key = normalize_ident(db);
        let Ok(store_guard) = self.store.read() else {
            return Vec::new();
        };
        store_guard
            .databases
            .get(&db_key)
            .map(|d| d.symmetric_keys.values().map(|k| k.name.clone()).collect())
            .unwrap_or_default()
    }

    /// Drop a named symmetric key in `db`.
    pub fn drop_symmetric_key(&self, db: &str, key_name: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let sym_key_id = normalize_ident(key_name);
        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let db_store = store_guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", db)))?;
        db_store.symmetric_keys.remove(&sym_key_id).ok_or_else(|| {
            CasError::NotFound(format!("symmetric key '{}' in database '{}'", key_name, db))
        })?;
        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })
    }

    /// Encrypt payload bytes using a database symmetric key (requires DMK to be open).
    pub fn encrypt_with_symmetric_key(
        &self,
        db: &str,
        key_name: &str,
        plaintext: &[u8],
        aad: Option<&[u8]>,
    ) -> CasResult<Vec<u8>> {
        let mut raw = self.unwrap_symmetric_key(db, key_name)?;
        let cipher = Aes256GcmCipher::new(raw);
        zeroize_bytes(&mut raw);
        cipher.encrypt(plaintext, aad)
    }

    /// Decrypt payload bytes using a database symmetric key (requires DMK to be open).
    pub fn decrypt_with_symmetric_key(
        &self,
        db: &str,
        key_name: &str,
        ciphertext: &[u8],
        aad: Option<&[u8]>,
    ) -> CasResult<Vec<u8>> {
        let mut raw = self.unwrap_symmetric_key(db, key_name)?;
        let cipher = Aes256GcmCipher::new(raw);
        zeroize_bytes(&mut raw);
        cipher.decrypt(ciphertext, aad)
    }

    /// Store a certificate (metadata + encrypted private key material) in `db`.
    /// Private key material is encrypted by the database's open DMK when a DMK exists for `db`,
    /// or by the Service Master Key if `db` does not have a DMK.
    pub fn create_certificate(
        &self,
        db: &str,
        name: &str,
        subject: &str,
        public_cert_der: &[u8],
        private_key_der: &[u8],
        valid_days: u64,
    ) -> CasResult<CertificateMetadata> {
        let db_key = normalize_ident(db);
        let cert_key = normalize_ident(name);
        if db_key.is_empty() || cert_key.is_empty() {
            return Err(CasError::Invalid(
                "database and certificate name cannot be empty".to_string(),
            ));
        }

        let has_dmk = {
            let store_guard = self
                .store
                .read()
                .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
            store_guard
                .databases
                .get(&db_key)
                .and_then(|d| d.dmk.as_ref())
                .is_some()
        };

        let (scope, wrapping_cipher) = if has_dmk {
            let mut dmk = self.require_open_dmk(&db_key)?;
            let c = Aes256GcmCipher::new(dmk);
            zeroize_bytes(&mut dmk);
            (KeyProtectionScope::DatabaseMasterKey, c)
        } else {
            (
                KeyProtectionScope::ServiceMasterKey,
                Aes256GcmCipher::new(self.smk.0),
            )
        };

        let aad = format!("casSQL-CERT-v1:{}:{}", self.bound_name(&db_key), cert_key);
        let enc_priv = wrapping_cipher.encrypt(private_key_der, Some(aad.as_bytes()))?;

        let mut serial = [0u8; 16];
        det::fill_bytes(&mut serial);
        let thumbprint = Sha256::digest(public_cert_der);
        let now = unix_now_secs();
        let metadata = CertificateMetadata {
            name: name.trim().to_string(),
            database: db_key.clone(),
            subject: subject.to_string(),
            serial_hex: to_hex_lower(&serial),
            thumbprint_sha256: to_hex_lower(&thumbprint),
            created_at_unix: now,
            valid_until_unix: now.saturating_add(valid_days.saturating_mul(86_400)),
            public_cert_der_b64: BASE64_STD.encode(public_cert_der),
            protection_scope: scope,
        };

        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let db_store = store_guard.databases.entry(db_key).or_default();
        if db_store.certificates.contains_key(&cert_key) {
            return Err(CasError::Invalid(format!(
                "certificate '{}' already exists in database '{}'",
                name, db
            )));
        }
        db_store.certificates.insert(
            cert_key,
            CertificateEntry {
                metadata: metadata.clone(),
                encrypted_private_key_b64: BASE64_STD.encode(enc_priv),
            },
        );
        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })?;
        Ok(metadata)
    }

    /// Retrieve public metadata for a certificate in `db`.
    pub fn get_certificate_metadata(
        &self,
        db: &str,
        name: &str,
    ) -> CasResult<CertificateMetadata> {
        let db_key = normalize_ident(db);
        let cert_key = normalize_ident(name);
        let store_guard = self
            .store
            .read()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        store_guard
            .databases
            .get(&db_key)
            .and_then(|d| d.certificates.get(&cert_key))
            .map(|c| c.metadata.clone())
            .ok_or_else(|| CasError::NotFound(format!("certificate '{}' in database '{}'", name, db)))
    }

    /// List all certificate metadata records in `db`.
    pub fn list_certificates(&self, db: &str) -> Vec<CertificateMetadata> {
        let db_key = normalize_ident(db);
        let Ok(store_guard) = self.store.read() else {
            return Vec::new();
        };
        store_guard
            .databases
            .get(&db_key)
            .map(|d| d.certificates.values().map(|c| c.metadata.clone()).collect())
            .unwrap_or_default()
    }

    /// Decrypt and return the private key material of a stored certificate.
    pub fn decrypt_certificate_private_key(&self, db: &str, name: &str) -> CasResult<Vec<u8>> {
        let db_key = normalize_ident(db);
        let cert_key = normalize_ident(name);
        let (scope, enc_b64) = {
            let store_guard = self
                .store
                .read()
                .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
            let cert = store_guard
                .databases
                .get(&db_key)
                .and_then(|d| d.certificates.get(&cert_key))
                .ok_or_else(|| {
                    CasError::NotFound(format!("certificate '{}' in database '{}'", name, db))
                })?;
            (
                cert.metadata.protection_scope,
                cert.encrypted_private_key_b64.clone(),
            )
        };

        let enc = BASE64_STD
            .decode(&enc_b64)
            .map_err(|e| CasError::Serde(e.to_string()))?;
        let aad = format!("casSQL-CERT-v1:{}:{}", self.bound_name(&db_key), cert_key);

        let cipher = match scope {
            KeyProtectionScope::DatabaseMasterKey => {
                let mut dmk = self.require_open_dmk(&db_key)?;
                let c = Aes256GcmCipher::new(dmk);
                zeroize_bytes(&mut dmk);
                c
            }
            KeyProtectionScope::ServiceMasterKey => Aes256GcmCipher::new(self.smk.0),
        };

        cipher.decrypt(&enc, Some(aad.as_bytes()))
    }

    /// Drop a stored certificate in `db`.
    pub fn drop_certificate(&self, db: &str, name: &str) -> CasResult<()> {
        let db_key = normalize_ident(db);
        let cert_key = normalize_ident(name);
        let mut store_guard = self
            .store
            .write()
            .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        let db_store = store_guard
            .databases
            .get_mut(&db_key)
            .ok_or_else(|| CasError::NotFound(format!("database '{}'", db)))?;
        db_store.certificates.remove(&cert_key).ok_or_else(|| {
            CasError::NotFound(format!("certificate '{}' in database '{}'", name, db))
        })?;
        self.persist_store_locked(&store_guard).inspect_err(|_| {
            *store_guard = self.saved.read().unwrap_or_else(|e| e.into_inner()).clone();
        })
    }

    /// Nome de banco autenticado junto com as chaves cifradas de `db_key`.
    fn bound_name(&self, db_key: &str) -> String {
        self.store.read().ok().and_then(|store| store.databases.get(db_key)?.created_as.clone()).unwrap_or_else(|| db_key.to_string())
    }

    /// As chaves de `old` passam para `new` (banco renomeado). As que houver em `new` são sobra de um banco que não existe
    /// mais e ficam guardadas no arquivo com um nome que nenhum banco usa: apagá-las tornaria ilegível o que elas cifraram.
    /// `adopt`: sem chaves em `old`, as de `new` são do próprio banco, renomeado por versão anterior, e ficam.
    /// `original`: as de `new`, se houver, são comprovadamente do próprio banco e ficam mesmo que `old` tenha outras.
    pub fn move_database_keys(&self, old: &str, new: &str, adopt: bool, original: bool) -> CasResult<()> {
        let (old, new) = (normalize_ident(old), normalize_ident(new));
        let mut store = self.store.write().map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
        if (adopt && !store.databases.contains_key(&old)) || (original && store.databases.contains_key(&new)) {
            return Ok(());
        }
        let mut next = store.clone();
        for (from, to) in [(&new, format!("{new}\u{1}{}", det::uuid_v4().simple())), (&old, new.clone())] {
            if let Some(mut keys) = next.databases.remove(from) {
                let born = keys.created_as.take().unwrap_or_else(|| from.clone());
                keys.created_as = (born != to).then_some(born);
                keys.certificates.values_mut().for_each(|c| c.metadata.database = to.clone());
                next.databases.insert(to, keys);
            }
        }
        // A 0.2.0 descarta `created_as` ao regravar o arquivo, e sem ele as chaves não abrem mais: fica a cópia de antes.
        if store.databases.get(&old).is_some_and(|d| d.created_as.is_none()) {
            let path = self.keystore_path.with_file_name(KEYSTORE_COPY_NAME);
            // As de bancos renomeados antes só existem na cópia anterior.
            let previous: KeyStoreFile = fs::read(&path).ok().and_then(|json| serde_json::from_slice(&json).ok()).unwrap_or_default();
            let mut copy = KeyStoreFile { version: store.version, ..previous };
            copy.databases.extend(store.databases.iter().filter(|(_, d)| d.created_as.is_none()).map(|(name, d)| (name.clone(), d.clone())));
            atomic_write_secret_file(&path, &serde_json::to_vec_pretty(&copy)?)?;
        }
        self.persist_store_locked(&next)?;
        *store = next;
        drop(store);
        let mut open = self.open_dmks.write().map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open.remove(&new);
        if let Some(key) = open.remove(&old) {
            open.insert(new, key);
        }
        Ok(())
    }

    fn require_open_dmk(&self, db_key: &str) -> CasResult<[u8; AES_KEY_LEN]> {
        let open_guard = self
            .open_dmks
            .read()
            .map_err(|_| CasError::Storage("open DMK lock poisoned".to_string()))?;
        open_guard
            .get(db_key)
            .map(|k| k.0)
            .ok_or_else(|| {
                CasError::Permission(format!(
                    "Database Master Key for '{}' is closed; open it before accessing encrypted keys",
                    db_key
                ))
            })
    }

    fn unwrap_symmetric_key(&self, db: &str, key_name: &str) -> CasResult<[u8; AES_KEY_LEN]> {
        let db_key = normalize_ident(db);
        let sym_key_id = normalize_ident(key_name);
        let mut dmk = self.require_open_dmk(&db_key)?;
        let dmk_cipher = Aes256GcmCipher::new(dmk);
        zeroize_bytes(&mut dmk);

        let enc_b64 = {
            let store_guard = self
                .store
                .read()
                .map_err(|_| CasError::Storage("keystore lock poisoned".to_string()))?;
            store_guard
                .databases
                .get(&db_key)
                .and_then(|d| d.symmetric_keys.get(&sym_key_id))
                .map(|k| k.encrypted_key_b64.clone())
                .ok_or_else(|| {
                    CasError::NotFound(format!(
                        "symmetric key '{}' in database '{}'",
                        key_name, db
                    ))
                })?
        };

        let enc = BASE64_STD
            .decode(&enc_b64)
            .map_err(|e| CasError::Serde(e.to_string()))?;
        let aad = format!("casSQL-SYM-v1:{}:{}", self.bound_name(&db_key), sym_key_id);
        let mut plain = dmk_cipher.decrypt(&enc, Some(aad.as_bytes()))?;
        if plain.len() != AES_KEY_LEN {
            zeroize_bytes(&mut plain);
            return Err(CasError::Storage("corrupted symmetric key length".to_string()));
        }
        let mut out = [0u8; AES_KEY_LEN];
        out.copy_from_slice(&plain);
        zeroize_bytes(&mut plain);
        Ok(out)
    }

    fn persist_store_locked(&self, store: &KeyStoreFile) -> CasResult<()> {
        let json = serde_json::to_vec_pretty(store)?;
        atomic_write_secret_file(&self.keystore_path, &json)?;
        *self.saved.write().unwrap_or_else(|e| e.into_inner()) = store.clone();
        Ok(())
    }
}

// ============================================================================
// 3. BackupCrypto
// ============================================================================

/// Authenticated backup payload encryption and decryption using user-supplied
/// passphrases, certificate key material, or raw 256-bit keys.
pub struct BackupCrypto;

impl BackupCrypto {
    /// Encrypt backup payload bytes using a passphrase (PBKDF2-HMAC-SHA256 + AES-256-GCM).
    pub fn encrypt_with_passphrase(plaintext: &[u8], passphrase: &str) -> CasResult<Vec<u8>> {
        if passphrase.is_empty() {
            return Err(CasError::Invalid(
                "backup encryption passphrase cannot be empty".to_string(),
            ));
        }
        let mut salt = [0u8; KDF_SALT_LEN];
        det::fill_bytes(&mut salt);

        let header = build_backup_header(BACKUP_MODE_PASSPHRASE, KDF_ITERATIONS, &salt);
        let mut key = derive_pbkdf2_key(passphrase, &salt, KDF_ITERATIONS);
        let cipher = Aes256GcmCipher::new(key);
        zeroize_bytes(&mut key);

        let body = cipher.encrypt(plaintext, Some(&header))?;
        let mut out = Vec::with_capacity(header.len() + body.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decrypt passphrase-encrypted backup payload bytes.
    /// Wrong passphrase or tampered payload returns `CasError::Permission`.
    pub fn decrypt_with_passphrase(encrypted: &[u8], passphrase: &str) -> CasResult<Vec<u8>> {
        let (header, mode, iterations, salt, body) = parse_backup_envelope(encrypted)?;
        if mode != BACKUP_MODE_PASSPHRASE {
            return Err(CasError::Permission(
                "backup payload was not encrypted with a passphrase".to_string(),
            ));
        }
        let mut key = derive_pbkdf2_key(passphrase, &salt, iterations);
        let cipher = Aes256GcmCipher::new(key);
        zeroize_bytes(&mut key);
        cipher.decrypt(body, Some(header))
    }

    /// Encrypt backup payload bytes using a 256-bit key directly.
    pub fn encrypt_with_key(plaintext: &[u8], key: &[u8; AES_KEY_LEN]) -> CasResult<Vec<u8>> {
        let mut salt = [0u8; KDF_SALT_LEN];
        det::fill_bytes(&mut salt);

        let header = build_backup_header(BACKUP_MODE_RAW_KEY, 0, &salt);
        let cipher = Aes256GcmCipher::new(*key);
        let body = cipher.encrypt(plaintext, Some(&header))?;
        let mut out = Vec::with_capacity(header.len() + body.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decrypt backup payload bytes using a 256-bit key.
    /// Wrong key or tampered payload returns `CasError::Permission`.
    pub fn decrypt_with_key(encrypted: &[u8], key: &[u8; AES_KEY_LEN]) -> CasResult<Vec<u8>> {
        let (header, mode, _iterations, _salt, body) = parse_backup_envelope(encrypted)?;
        if mode != BACKUP_MODE_RAW_KEY {
            return Err(CasError::Permission(
                "backup payload was not encrypted with a direct key".to_string(),
            ));
        }
        let cipher = Aes256GcmCipher::new(*key);
        cipher.decrypt(body, Some(header))
    }

    /// Encrypt backup payload bytes using certificate key material (domain-separated SHA-256 KDF + AES-256-GCM).
    pub fn encrypt_with_certificate_key(
        plaintext: &[u8],
        cert_key_material: &[u8],
    ) -> CasResult<Vec<u8>> {
        if cert_key_material.is_empty() {
            return Err(CasError::Invalid(
                "certificate key material cannot be empty".to_string(),
            ));
        }
        let mut salt = [0u8; KDF_SALT_LEN];
        det::fill_bytes(&mut salt);

        let header = build_backup_header(BACKUP_MODE_CERT_KEY, 0, &salt);
        let mut key = derive_cert_backup_key(cert_key_material, &salt);
        let cipher = Aes256GcmCipher::new(key);
        zeroize_bytes(&mut key);

        let body = cipher.encrypt(plaintext, Some(&header))?;
        let mut out = Vec::with_capacity(header.len() + body.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// Decrypt backup payload bytes encrypted with certificate key material.
    /// Wrong certificate key or tampered payload returns `CasError::Permission`.
    pub fn decrypt_with_certificate_key(
        encrypted: &[u8],
        cert_key_material: &[u8],
    ) -> CasResult<Vec<u8>> {
        let (header, mode, _iterations, salt, body) = parse_backup_envelope(encrypted)?;
        if mode != BACKUP_MODE_CERT_KEY {
            return Err(CasError::Permission(
                "backup payload was not encrypted with a certificate key".to_string(),
            ));
        }
        let mut key = derive_cert_backup_key(cert_key_material, &salt);
        let cipher = Aes256GcmCipher::new(key);
        zeroize_bytes(&mut key);
        cipher.decrypt(body, Some(header))
    }
}

fn build_backup_header(mode: u8, iterations: u32, salt: &[u8; KDF_SALT_LEN]) -> [u8; BACKUP_HEADER_LEN] {
    let mut header = [0u8; BACKUP_HEADER_LEN];
    header[0..8].copy_from_slice(BACKUP_MAGIC);
    header[8] = mode;
    header[9..13].copy_from_slice(&iterations.to_le_bytes());
    header[13..29].copy_from_slice(salt);
    header
}

type BackupEnvelope<'a> = (&'a [u8], u8, u32, [u8; KDF_SALT_LEN], &'a [u8]);

fn parse_backup_envelope(data: &[u8]) -> CasResult<BackupEnvelope<'_>> {
    if data.len() < BACKUP_HEADER_LEN + NONCE_LEN + TAG_LEN {
        return Err(CasError::Permission(
            "encrypted backup payload is truncated or invalid".to_string(),
        ));
    }
    let (header, body) = data.split_at(BACKUP_HEADER_LEN);
    if &header[0..8] != BACKUP_MAGIC {
        return Err(CasError::Permission(
            "invalid encrypted backup header magic".to_string(),
        ));
    }
    let mode = header[8];
    let iterations = u32::from_le_bytes([header[9], header[10], header[11], header[12]]);
    let mut salt = [0u8; KDF_SALT_LEN];
    salt.copy_from_slice(&header[13..29]);
    Ok((header, mode, iterations, salt, body))
}

// ============================================================================
// 4. Lightweight PEM Decoder & TlsConfigBuilder (rustls 0.23 / tokio-rustls 0.26)
// ============================================================================

/// A single decoded PEM block (`-----BEGIN <LABEL>-----` ... `-----END <LABEL>-----`).
#[derive(Clone)]
pub struct PemBlock {
    pub label: String,
    pub der: Vec<u8>,
}

impl fmt::Debug for PemBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PemBlock")
            .field("label", &self.label)
            .field("der_len", &self.der.len())
            .finish()
    }
}

/// Parse one or more PEM blocks using the workspace `base64` crate (no external PEM crate required).
pub fn parse_pem(pem_text: &str) -> CasResult<Vec<PemBlock>> {
    let mut blocks = Vec::new();
    let mut current_label: Option<String> = None;
    let mut b64_buf = String::new();

    for raw_line in pem_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("-----BEGIN ") {
            if current_label.is_some() {
                return Err(CasError::Invalid(
                    "nested BEGIN marker in PEM input".to_string(),
                ));
            }
            let Some(label) = rest.strip_suffix("-----") else {
                return Err(CasError::Invalid("malformed PEM BEGIN header".to_string()));
            };
            let label = label.trim();
            if label.is_empty() {
                return Err(CasError::Invalid("empty PEM label".to_string()));
            }
            current_label = Some(label.to_string());
            b64_buf.clear();
        } else if let Some(rest) = line.strip_prefix("-----END ") {
            let Some(expected_label) = current_label.take() else {
                return Err(CasError::Invalid(
                    "unexpected END marker without matching BEGIN in PEM input".to_string(),
                ));
            };
            let Some(end_label) = rest.strip_suffix("-----") else {
                return Err(CasError::Invalid("malformed PEM END footer".to_string()));
            };
            if end_label.trim() != expected_label {
                return Err(CasError::Invalid(format!(
                    "mismatched PEM END label: expected '{}', got '{}'",
                    expected_label,
                    end_label.trim()
                )));
            }
            if b64_buf.is_empty() {
                return Err(CasError::Invalid(format!(
                    "empty PEM body for '{}'",
                    expected_label
                )));
            }
            let der = BASE64_STD.decode(&b64_buf).map_err(|e| {
                CasError::Invalid(format!(
                    "invalid base64 in PEM block '{}': {}",
                    expected_label, e
                ))
            })?;
            blocks.push(PemBlock {
                label: expected_label,
                der,
            });
            b64_buf.clear();
        } else if current_label.is_some() {
            for ch in line.chars() {
                if !ch.is_ascii_whitespace() {
                    b64_buf.push(ch);
                }
            }
        }
    }

    if let Some(unclosed) = current_label {
        return Err(CasError::Invalid(format!(
            "unclosed PEM block '{}'",
            unclosed
        )));
    }
    if blocks.is_empty() {
        return Err(CasError::Invalid("no PEM blocks found in input".to_string()));
    }
    Ok(blocks)
}

/// Decode all X.509 `CERTIFICATE` blocks from a PEM string into `rustls::pki_types::CertificateDer`.
pub fn load_certs_from_pem(pem_text: &str) -> CasResult<Vec<CertificateDer<'static>>> {
    let blocks = parse_pem(pem_text)?;
    let certs: Vec<CertificateDer<'static>> = blocks
        .into_iter()
        .filter(|b| b.label == "CERTIFICATE")
        .map(|b| CertificateDer::from(b.der))
        .collect();
    if certs.is_empty() {
        return Err(CasError::Invalid(
            "no CERTIFICATE block found in PEM input".to_string(),
        ));
    }
    Ok(certs)
}

/// Load a certificate chain from a PEM file on disk.
pub fn load_certs_from_file(path: impl AsRef<Path>) -> CasResult<Vec<CertificateDer<'static>>> {
    let text = fs::read_to_string(path)?;
    load_certs_from_pem(&text)
}

/// Decode the first supported private key (`PRIVATE KEY`, `RSA PRIVATE KEY`, or `EC PRIVATE KEY`) from PEM.
pub fn load_private_key_from_pem(pem_text: &str) -> CasResult<PrivateKeyDer<'static>> {
    let blocks = parse_pem(pem_text)?;
    for block in blocks {
        match block.label.as_str() {
            "PRIVATE KEY" => {
                return Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(block.der)));
            }
            "RSA PRIVATE KEY" => {
                return Ok(PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(block.der)));
            }
            "EC PRIVATE KEY" => {
                return Ok(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(block.der)));
            }
            _ => continue,
        }
    }
    Err(CasError::Invalid(
        "no supported private key block (PRIVATE KEY, RSA PRIVATE KEY, EC PRIVATE KEY) found"
            .to_string(),
    ))
}

/// Load a private key from a PEM file on disk.
pub fn load_private_key_from_file(path: impl AsRef<Path>) -> CasResult<PrivateKeyDer<'static>> {
    let text = fs::read_to_string(path)?;
    load_private_key_from_pem(&text)
}

/// Builder for `rustls::ServerConfig` and `tokio_rustls::TlsAcceptor` from PEM/DER certificates and keys.
pub struct TlsConfigBuilder {
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    alpn_protocols: Vec<Vec<u8>>,
    tls12_only: bool,
}

impl fmt::Debug for TlsConfigBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfigBuilder")
            .field("cert_count", &self.certs.len())
            .field("key", &"[REDACTED]")
            .field("alpn_count", &self.alpn_protocols.len())
            .finish()
    }
}

impl TlsConfigBuilder {
    /// Create a TLS builder from PEM-encoded certificate chain and private key strings.
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> CasResult<Self> {
        let certs = load_certs_from_pem(cert_pem)?;
        let key = load_private_key_from_pem(key_pem)?;
        Ok(Self {
            certs,
            key,
            alpn_protocols: Vec::new(),
            tls12_only: false,
        })
    }

    /// Create a TLS builder by loading PEM certificate chain and private key files from disk.
    pub fn from_files(
        cert_path: impl AsRef<Path>,
        key_path: impl AsRef<Path>,
    ) -> CasResult<Self> {
        let certs = load_certs_from_file(cert_path)?;
        let key = load_private_key_from_file(key_path)?;
        Ok(Self {
            certs,
            key,
            alpn_protocols: Vec::new(),
            tls12_only: false,
        })
    }

    /// Create a TLS builder directly from DER certificates and private key.
    pub fn from_der(
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> CasResult<Self> {
        if certs.is_empty() {
            return Err(CasError::Invalid(
                "certificate chain cannot be empty".to_string(),
            ));
        }
        Ok(Self {
            certs,
            key,
            alpn_protocols: Vec::new(),
            tls12_only: false,
        })
    }

    /// Configure optional ALPN protocols on the resulting TLS server config.
    pub fn with_alpn_protocols(mut self, protocols: Vec<Vec<u8>>) -> Self {
        self.alpn_protocols = protocols;
        self
    }

    /// P3: limita a TLS 1.2 (TLS dentro do PRELOGIN do TDS 7.x; o SQL Server so usa TLS 1.3 no TDS 8.0 strict).
    pub fn with_tls12_only(mut self) -> Self {
        self.tls12_only = true;
        self
    }

    /// Build a `rustls::ServerConfig` using the rustls 0.23 default crypto provider (`aws-lc-rs`).
    pub fn build_server_config(self) -> CasResult<Arc<rustls::ServerConfig>> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let versions: &[&'static rustls::SupportedProtocolVersion] = if self.tls12_only {
            &[&rustls::version::TLS12]
        } else {
            rustls::DEFAULT_VERSIONS
        };
        let mut config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .map_err(|e| CasError::Protocol(format!("TLS protocol version error: {}", e)))?
            .with_no_client_auth()
            .with_single_cert(self.certs, self.key)
            .map_err(|e| CasError::Protocol(format!("TLS certificate/key error: {}", e)))?;

        // TYP: sem retomada de sessao TLS (cache de IDs/tickets): o schannel do SqlClient/SSMS falha
        // com "O token fornecido para a funcao e invalido" na 2a conexao quando tenta retomar.
        config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        config.send_tls13_tickets = 0;

        if !self.alpn_protocols.is_empty() {
            config.alpn_protocols = self.alpn_protocols;
        }
        Ok(Arc::new(config))
    }

    /// Build a `tokio_rustls::TlsAcceptor` ready for async TDS/TLS connections.
    pub fn build_acceptor(self) -> CasResult<TlsAcceptor> {
        let cfg = self.build_server_config()?;
        Ok(TlsAcceptor::from(cfg))
    }
}

#[cfg(test)]
mod tests {
    use rand::{RngCore, rngs::OsRng};
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let mut r = [0u8; 8];
        OsRng.fill_bytes(&mut r);
        let p = std::env::temp_dir().join(format!(
            "cassql_crypto_test_{}_{}_{}",
            label,
            std::process::id(),
            to_hex_lower(&r)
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

    /// Resumo de cada arquivo da pasta.
    fn hashes(dir: &Path) -> BTreeMap<String, String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_file())
            .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), to_hex_lower(&Sha256::digest(fs::read(&p).unwrap())))).collect()
    }

    /// Pasta com um certificado protegido pela chave do serviço.
    fn with_certificate(label: &str) -> TempGuard {
        let dir = TempGuard(temp_dir(label));
        KeyHierarchy::open(&dir.0, None).unwrap().create_certificate("master", "c", "CN=c", b"pub", b"priv", 30).unwrap();
        dir
    }

    fn opens_certificate(dir: &Path) -> bool {
        KeyHierarchy::open(dir, None).unwrap().decrypt_certificate_private_key("master", "c").is_ok_and(|key| key == b"priv")
    }

    #[cfg(windows)]
    #[test]
    fn keystore_preso_nao_publica_chave_na_memoria() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TempGuard(temp_dir("keystore_preso"));
        let keys = KeyHierarchy::open(&dir.0, None).unwrap();
        keys.create_database_master_key("gravado", "Mestra!2026").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(keys.keystore_path()).unwrap();
        assert!(keys.create_database_master_key("fantasma", "Mestra!2026").is_err());
        assert!(!keys.has_database_master_key("fantasma"));
        assert!(keys.create_symmetric_key("gravado", "fantasma").is_err());
        assert!(keys.list_symmetric_keys("gravado").is_empty());
        drop(held);
        assert!(fs::read_dir(&dir.0).unwrap().all(|file| !file.unwrap().file_name().to_string_lossy().contains(".tmp.")), "sobrou temporário");

    }

    #[test]
    fn arquivo_de_chave_perdido_e_erro_e_nada_muda() {
        for (lost, named) in [(vec!["smk.json"], "smk.json"), (vec!["smk.json", "smk.kek"], "smk.json"), (vec!["smk.kek"], "smk.kek")] {
            let dir = with_certificate("perdido");
            let saved: Vec<_> = lost.iter().map(|name| (dir.0.join(name), fs::read(dir.0.join(name)).unwrap())).collect();
            for (path, _) in &saved { fs::remove_file(path).unwrap(); }
            let before = hashes(&dir.0);
            for _ in 0..2 {
                let error = KeyHierarchy::open(&dir.0, None).map(|_| ()).expect_err("abriu sem o arquivo").to_string();
                assert!(error.contains(named) && error.contains("Nada foi alterado"), "{lost:?}: {error}");
                assert!(hashes(&dir.0) == before, "{lost:?}: arquivos alterados");
            }
            for (path, data) in &saved { fs::write(path, data).unwrap(); }
            assert!(opens_certificate(&dir.0), "{lost:?}");
        }

        // Ilegível não é vazio.
        let dir = with_certificate("ilegivel");
        fs::remove_file(dir.0.join("smk.json")).unwrap();
        for bad in ["", "{", r#"{"version":1}"#] {
            fs::write(dir.0.join("keystore.json"), bad).unwrap();
            let before = hashes(&dir.0);
            assert!(KeyHierarchy::open(&dir.0, None).is_err());
            assert!(hashes(&dir.0) == before, "{bad:?}: arquivos alterados");
        }
    }

    /// Só a cópia que o rename guarda prova que o arquivo já teve chaves.
    #[test]
    fn keystore_perdido_depois_de_renomear_banco_e_erro() {
        let dir = with_certificate("copia");
        {
            let keys = KeyHierarchy::open(&dir.0, None).unwrap();
            keys.create_database_master_key("k1", "Mestra#2026").unwrap();
            keys.move_database_keys("k1", "k2", false, false).unwrap();
        }
        fs::remove_file(dir.0.join("keystore.json")).unwrap();
        for named in ["keystore.json", "smk.json"] {
            let before = hashes(&dir.0);
            let error = KeyHierarchy::open(&dir.0, None).map(|_| ()).expect_err("abriu sem o arquivo").to_string();
            assert!(error.contains(named), "{error}");
            assert!(hashes(&dir.0) == before, "arquivos alterados");
            let _ = fs::remove_file(dir.0.join("smk.json"));
        }
    }

    /// A criação grava `smk.kek`, `smk.json` e `keystore.json`, nesta ordem. Nada depende deles antes do fim.
    #[test]
    fn primeira_criacao_interrompida_continua_sem_trocar_a_chave_local() {
        for left in [&["smk.kek"][..], &["smk.kek", "smk.json"], &["smk.kek", "keystore.json"], &["keystore.json"], &[]] {
            let dir = TempGuard(temp_dir("interrompida"));
            drop(KeyHierarchy::open(&dir.0, None).unwrap());
            for name in ["smk.kek", "smk.json", "keystore.json"] {
                if !left.contains(&name) { fs::remove_file(dir.0.join(name)).unwrap(); }
            }
            let before = hashes(&dir.0);
            KeyHierarchy::open(&dir.0, None).unwrap().create_certificate("master", "c", "CN=c", b"pub", b"priv", 30).unwrap();
            assert!(opens_certificate(&dir.0), "{left:?}");
            let after = hashes(&dir.0);
            assert_eq!(after.len(), 3, "{left:?}");
            for name in ["smk.kek", "smk.json"] {
                if left.contains(&name) { assert!(before[name] == after[name], "{left:?}: {name} foi trocado"); }
            }
        }
    }

    /// Atalho que aponta para si mesmo: existe, mas o sistema não consegue consultá-lo, como num acesso negado.
    #[test]
    fn arquivo_que_nao_pode_ser_consultado_nao_e_primeira_instalacao() {
        for name in ["smk.json", "smk.kek", "keystore.json"] {
            let dir = with_certificate("negado");
            let path = dir.0.join(name);
            fs::remove_file(&path).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&path, &path).unwrap();
            #[cfg(windows)]
            assert!(std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([&path, &path]).output().unwrap().status.success());
            assert!(path.try_exists().is_err() && !path.exists());
            let before = hashes(&dir.0);
            assert!(KeyHierarchy::open(&dir.0, None).is_err(), "{name}");
            assert!(hashes(&dir.0) == before, "{name}: arquivos alterados");
        }
    }

    #[test]
    fn test_aes256_gcm_encrypt_decrypt_and_tamper_detection() {
        let cipher = Aes256GcmCipher::generate();
        let plaintext = b"Sensitive SQL page data 1234567890";
        let aad = b"db:sales:page:42";

        let ct1 = cipher.encrypt(plaintext, Some(aad)).unwrap();
        let ct2 = cipher.encrypt(plaintext, Some(aad)).unwrap();

        // Random nonces must make repeated encryptions distinct.
        assert_ne!(ct1, ct2);
        assert_eq!(ct1.len(), NONCE_LEN + plaintext.len() + TAG_LEN);

        // Valid decrypt.
        let pt = cipher.decrypt(&ct1, Some(aad)).unwrap();
        assert_eq!(pt, plaintext);

        // Wrong AAD must fail cleanly with CasError::Permission.
        let err = cipher.decrypt(&ct1, Some(b"wrong-aad")).unwrap_err();
        assert!(matches!(err, CasError::Permission(_)));

        // Missing AAD must fail.
        assert!(matches!(
            cipher.decrypt(&ct1, None),
            Err(CasError::Permission(_))
        ));

        // Flip a bit in ciphertext -> tamper detection must fail.
        let mut tampered_ct = ct1.clone();
        tampered_ct[NONCE_LEN + 2] ^= 0x01;
        assert!(matches!(
            cipher.decrypt(&tampered_ct, Some(aad)),
            Err(CasError::Permission(_))
        ));

        // Flip a bit in nonce -> tamper detection must fail.
        let mut tampered_nonce = ct1.clone();
        tampered_nonce[0] ^= 0x80;
        assert!(matches!(
            cipher.decrypt(&tampered_nonce, Some(aad)),
            Err(CasError::Permission(_))
        ));

        // Flip a bit in tag -> tamper detection must fail.
        let mut tampered_tag = ct1.clone();
        let last = tampered_tag.len() - 1;
        tampered_tag[last] ^= 0x04;
        assert!(matches!(
            cipher.decrypt(&tampered_tag, Some(aad)),
            Err(CasError::Permission(_))
        ));

        // Wrong key must fail.
        let other_cipher = Aes256GcmCipher::generate();
        assert!(matches!(
            other_cipher.decrypt(&ct1, Some(aad)),
            Err(CasError::Permission(_))
        ));

        // Debug must redact key bytes.
        let dbg = format!("{:?}", cipher);
        assert!(dbg.contains("REDACTED"));
    }

    #[test]
    fn test_key_hierarchy_persistence_and_encryption() {
        let dir = temp_dir("hierarchy");
        let _guard = TempGuard(dir.clone());

        let smk_pass = "ServiceMasterPass#2026";
        let dmk_pass = "DbMasterPass#999";
        let private_key_secret = b"SUPER_SECRET_PRIVATE_KEY_MATERIAL_BYTES_XYZ";
        let public_cert_der = b"DER_PUBLIC_CERT_PLACEHOLDER_BYTES";

        {
            let kh = KeyHierarchy::open(&dir, Some(smk_pass)).unwrap();
            kh.create_database_master_key("finance", dmk_pass).unwrap();
            assert!(kh.is_database_master_key_open("finance"));

            // Create symmetric key and encrypt data.
            kh.create_symmetric_key("finance", "ssn_key").unwrap();
            let enc = kh
                .encrypt_with_symmetric_key("finance", "ssn_key", b"123-45-6789", Some(b"col:ssn"))
                .unwrap();
            let dec = kh
                .decrypt_with_symmetric_key("finance", "ssn_key", &enc, Some(b"col:ssn"))
                .unwrap();
            assert_eq!(dec, b"123-45-6789");

            // Create certificate with private key encrypted by DMK.
            let meta = kh
                .create_certificate(
                    "finance",
                    "tde_cert",
                    "CN=casSQL Finance TDE",
                    public_cert_der,
                    private_key_secret,
                    365,
                )
                .unwrap();
            assert_eq!(meta.protection_scope, KeyProtectionScope::DatabaseMasterKey);
            assert_eq!(meta.subject, "CN=casSQL Finance TDE");

            // Also enable SMK auto-open on DMK.
            kh.add_smk_encryption_to_dmk("finance").unwrap();

            // Verify raw private key material never appears in keystore.json on disk!
            let raw_keystore = fs::read_to_string(kh.keystore_path()).unwrap();
            assert!(!raw_keystore.contains("SUPER_SECRET_PRIVATE_KEY_MATERIAL_BYTES_XYZ"));
            assert!(!raw_keystore.contains(&BASE64_STD.encode(private_key_secret)));
        }

        // Wrong SMK passphrase must fail on reload.
        assert!(matches!(
            KeyHierarchy::open(&dir, Some("WrongSmkPass")),
            Err(CasError::Permission(_))
        ));

        // Reload with correct SMK passphrase.
        let reloaded = KeyHierarchy::open(&dir, Some(smk_pass)).unwrap();
        assert!(!reloaded.is_database_master_key_open("finance"));

        // Accessing symmetric key or cert private key while DMK is closed must fail.
        assert!(matches!(
            reloaded.decrypt_certificate_private_key("finance", "tde_cert"),
            Err(CasError::Permission(_))
        ));

        // Wrong DMK password must fail cleanly.
        assert!(matches!(
            reloaded.open_database_master_key("finance", "WrongDmkPass"),
            Err(CasError::Permission(_))
        ));

        // Open DMK with correct password and decrypt private key & symmetric key.
        reloaded
            .open_database_master_key("finance", dmk_pass)
            .unwrap();
        let recovered_priv = reloaded
            .decrypt_certificate_private_key("finance", "tde_cert")
            .unwrap();
        assert_eq!(recovered_priv, private_key_secret);

        assert_eq!(reloaded.list_symmetric_keys("finance"), vec!["ssn_key"]);
        assert_eq!(reloaded.list_certificates("finance").len(), 1);

        // Close DMK and re-open via SMK protection.
        reloaded.close_database_master_key("finance").unwrap();
        assert!(!reloaded.is_database_master_key_open("finance"));
        reloaded.open_database_master_key_by_smk("finance").unwrap();
        assert!(reloaded.is_database_master_key_open("finance"));
        let recovered_again = reloaded
            .decrypt_certificate_private_key("finance", "tde_cert")
            .unwrap();
        assert_eq!(recovered_again, private_key_secret);
    }

    #[test]
    fn test_backup_crypto_passphrase_key_and_wrong_key_rejection() {
        let payload = b"FULL DATABASE BACKUP PAYLOAD WITH PAGES AND LOGS";

        // 1. Passphrase mode
        let enc_pw = BackupCrypto::encrypt_with_passphrase(payload, "BackupPass!2026").unwrap();
        let dec_pw = BackupCrypto::decrypt_with_passphrase(&enc_pw, "BackupPass!2026").unwrap();
        assert_eq!(dec_pw, payload);

        // Wrong passphrase must fail with CasError::Permission
        assert!(matches!(
            BackupCrypto::decrypt_with_passphrase(&enc_pw, "WrongPass!2026"),
            Err(CasError::Permission(_))
        ));

        // Tampering with header byte (AAD) must fail
        let mut tampered_header = enc_pw.clone();
        tampered_header[14] ^= 0x01;
        assert!(matches!(
            BackupCrypto::decrypt_with_passphrase(&tampered_header, "BackupPass!2026"),
            Err(CasError::Permission(_))
        ));

        // 2. Certificate key mode
        let cert_key = b"certificate-private-key-bytes-for-backup";
        let enc_cert = BackupCrypto::encrypt_with_certificate_key(payload, cert_key).unwrap();
        let dec_cert = BackupCrypto::decrypt_with_certificate_key(&enc_cert, cert_key).unwrap();
        assert_eq!(dec_cert, payload);

        // Wrong certificate key must fail with CasError::Permission
        assert!(matches!(
            BackupCrypto::decrypt_with_certificate_key(&enc_cert, b"different-cert-key"),
            Err(CasError::Permission(_))
        ));

        // Cross-mode misuse must fail
        assert!(matches!(
            BackupCrypto::decrypt_with_passphrase(&enc_cert, "BackupPass!2026"),
            Err(CasError::Permission(_))
        ));

        // 3. Direct 256-bit key mode
        let mut key = [0u8; AES_KEY_LEN];
        OsRng.fill_bytes(&mut key);
        let mut wrong_key = key;
        wrong_key[0] ^= 0xFF;

        let enc_key = BackupCrypto::encrypt_with_key(payload, &key).unwrap();
        let dec_key = BackupCrypto::decrypt_with_key(&enc_key, &key).unwrap();
        assert_eq!(dec_key, payload);
        assert!(matches!(
            BackupCrypto::decrypt_with_key(&enc_key, &wrong_key),
            Err(CasError::Permission(_))
        ));
    }

    #[test]
    fn test_pem_decoder_and_tls_config_builder() {
        // Test PEM parsing edge cases.
        let sample_pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n\
             -----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            BASE64_STD.encode(b"cert-bytes-1"),
            BASE64_STD.encode(b"key-bytes-1")
        );
        let blocks = parse_pem(&sample_pem).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].label, "CERTIFICATE");
        assert_eq!(blocks[0].der, b"cert-bytes-1");
        assert_eq!(blocks[1].label, "PRIVATE KEY");
        assert_eq!(blocks[1].der, b"key-bytes-1");

        // Mismatched END footer must fail.
        assert!(parse_pem("-----BEGIN CERTIFICATE-----\nAAAA\n-----END PRIVATE KEY-----").is_err());
        // Empty input must fail.
        assert!(parse_pem("not a pem file").is_err());

        // Test full rustls::ServerConfig + tokio_rustls::TlsAcceptor construction using
        // a freshly generated ephemeral self-signed certificate if openssl is available.
        let dir = temp_dir("tls");
        let _guard = TempGuard(dir.clone());
        let cert_path = dir.join("server.crt");
        let key_path = dir.join("server.key");

        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-keyout",
                key_path.to_str().unwrap(),
                "-out",
                cert_path.to_str().unwrap(),
                "-days",
                "1",
                "-nodes",
                "-subj",
                "/CN=localhost",
            ])
            .output();

        if let Ok(out) = status {
            if out.status.success() {
                let builder = TlsConfigBuilder::from_files(&cert_path, &key_path)
                    .unwrap()
                    .with_alpn_protocols(vec![b"tds/8.0".to_vec()]);
                let cfg = builder.build_server_config().unwrap();
                assert_eq!(cfg.alpn_protocols, vec![b"tds/8.0".to_vec()]);
                // P3: acceptor do TLS-dentro-do-PRELOGIN fica em TLS 1.2.
                assert!(TlsConfigBuilder::from_files(&cert_path, &key_path)
                    .unwrap()
                    .with_tls12_only()
                    .build_server_config()
                    .is_ok());

                let acceptor = TlsConfigBuilder::from_files(&cert_path, &key_path)
                    .unwrap()
                    .build_acceptor()
                    .unwrap();
                assert_eq!(acceptor.config().alpn_protocols.len(), 0);
            }
        }

        // Verify RSA and EC PEM private key parsers decode cleanly to their DER variants.
        let rsa_pem = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\n",
            BASE64_STD.encode(b"rsa-key-der")
        );
        assert!(matches!(
            load_private_key_from_pem(&rsa_pem).unwrap(),
            PrivateKeyDer::Pkcs1(_)
        ));
        let ec_pem = format!(
            "-----BEGIN EC PRIVATE KEY-----\n{}\n-----END EC PRIVATE KEY-----\n",
            BASE64_STD.encode(b"ec-key-der")
        );
        assert!(matches!(
            load_private_key_from_pem(&ec_pem).unwrap(),
            PrivateKeyDer::Sec1(_)
        ));
    }

    #[test]
    fn test_key_hierarchy_local_smk_and_cert_lifecycle() {
        let dir = temp_dir("local_smk");
        let _guard = TempGuard(dir.clone());

        let cert_priv = b"SMK_PROTECTED_CERT_PRIVATE_KEY";
        let smk_ct = {
            let kh = KeyHierarchy::open(&dir, None).unwrap();
            let ct = kh.encrypt_with_smk(b"service-secret", Some(b"aad")).unwrap();
            let meta = kh
                .create_certificate("master", "backup_cert", "CN=Backup", b"pub", cert_priv, 30)
                .unwrap();
            assert_eq!(meta.protection_scope, KeyProtectionScope::ServiceMasterKey);
            ct
        };

        // Reload using persisted local KEK and verify SMK + certificate decryption.
        let reloaded = KeyHierarchy::open(&dir, None).unwrap();
        assert_eq!(
            reloaded.decrypt_with_smk(&smk_ct, Some(b"aad")).unwrap(),
            b"service-secret"
        );
        assert_eq!(
            reloaded
                .decrypt_certificate_private_key("master", "backup_cert")
                .unwrap(),
            cert_priv
        );
        reloaded.drop_certificate("master", "backup_cert").unwrap();
        assert!(reloaded.get_certificate_metadata("master", "backup_cert").is_err());
    }

    #[test]
    fn test_drop_database_master_key_lifecycle_and_dependency_checks() {
        let dir = temp_dir("drop_dmk");
        let _guard = TempGuard(dir.clone());

        let kh = KeyHierarchy::open(&dir, None).unwrap();
        assert!(!kh.has_database_master_key("AppDB"));
        assert!(matches!(
            kh.drop_database_master_key("AppDB"),
            Err(CasError::NotFound(_))
        ));

        // SMK-protected certificate created before DMK must not block DMK drop
        kh.create_certificate("AppDB", "smk_cert", "CN=SMK", b"pub0", b"priv0", 30)
            .unwrap();

        kh.create_database_master_key("AppDB", "InitPass!2026")
            .unwrap();
        assert!(kh.has_database_master_key("AppDB"));
        assert!(kh.is_database_master_key_open("AppDB"));

        // Dependent symmetric key blocks DROP MASTER KEY
        kh.create_symmetric_key("AppDB", "sym1").unwrap();
        assert!(matches!(
            kh.drop_database_master_key("AppDB"),
            Err(CasError::Invalid(_))
        ));
        kh.drop_symmetric_key("AppDB", "sym1").unwrap();

        // Dependent DMK-protected certificate blocks DROP MASTER KEY
        kh.create_certificate("AppDB", "dmk_cert", "CN=DMK", b"pub1", b"priv1", 30)
            .unwrap();
        assert!(matches!(
            kh.drop_database_master_key("AppDB"),
            Err(CasError::Invalid(_))
        ));
        kh.drop_certificate("AppDB", "dmk_cert").unwrap();

        // Now DROP MASTER KEY succeeds and persists across reload
        kh.drop_database_master_key("AppDB").unwrap();
        assert!(!kh.has_database_master_key("AppDB"));
        assert!(!kh.is_database_master_key_open("AppDB"));
        assert!(matches!(
            kh.drop_database_master_key("AppDB"),
            Err(CasError::NotFound(_))
        ));

        drop(kh);
        let reloaded = KeyHierarchy::open(&dir, None).unwrap();
        assert!(!reloaded.has_database_master_key("AppDB"));
        assert!(matches!(
            reloaded.open_database_master_key("AppDB", "InitPass!2026"),
            Err(CasError::NotFound(_))
        ));
        // Recreating DMK with a new password succeeds
        reloaded
            .create_database_master_key("AppDB", "NewPass!2026")
            .unwrap();
        assert!(reloaded.has_database_master_key("AppDB"));
        assert!(reloaded.is_database_master_key_open("AppDB"));
    }
}
