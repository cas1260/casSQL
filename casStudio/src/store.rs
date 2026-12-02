//! Configuracao, segredos cifrados e sistema de arquivos do casStudio.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub fn home_dir() -> PathBuf {
    let v = if cfg!(windows) { std::env::var_os("USERPROFILE") } else { std::env::var_os("HOME") };
    v.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

/// Windows `%APPDATA%\casStudio`, macOS `~/Library/Application Support/casStudio`, Linux `$XDG_CONFIG_HOME/casstudio`.
pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("CASSTUDIO_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home_dir().join("AppData").join("Roaming")).join("casStudio")
    } else if cfg!(target_os = "macos") {
        home_dir().join("Library").join("Application Support").join("casStudio")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".config"))
            .join("casstudio")
    }
}

/// Grava de forma atomica: arquivo temporario ao lado + rename.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("nao foi possivel criar '{}'", parent.display()))?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, data).with_context(|| format!("falha ao gravar '{}'", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("falha ao gravar '{}': {e}", path.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn restrict(_path: &Path) {}

// ---------------------------------------------------------------- configuracoes

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Store { dir }
    }

    pub fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    pub fn get_settings(&self) -> Result<Value> {
        match std::fs::read(self.settings_path()) {
            Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or_else(|_| json!({}))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(e) => Err(e.into()),
        }
    }

    pub fn put_settings(&self, v: &Value) -> Result<()> {
        if !v.is_object() {
            bail!("as configuracoes devem ser um objeto JSON");
        }
        write_atomic(&self.settings_path(), &serde_json::to_vec_pretty(v)?)
    }

    // ------------------------------------------------------------ segredos

    fn cipher(&self) -> Result<cassql_crypto::Aes256GcmCipher> {
        let kp = self.dir.join("secret.key");
        match std::fs::read(&kp) {
            Ok(b) if b.len() == 32 => return cassql_crypto::Aes256GcmCipher::from_slice(&b).map_err(|e| anyhow!("{e}")),
            Ok(_) => bail!("'{}' esta corrompido; apague-o (as senhas lembradas serao perdidas)", kp.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        use rand::RngCore;
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        write_atomic(&kp, &key)?;
        restrict(&kp);
        cassql_crypto::Aes256GcmCipher::from_slice(&key).map_err(|e| anyhow!("{e}"))
    }

    fn read_secrets(&self) -> Result<serde_json::Map<String, Value>> {
        let p = self.dir.join("secrets.json");
        let b = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(e) => return Err(e.into()),
        };
        let cipher = self.cipher()?;
        let plain = cipher.decrypt(&b, Some(b"casstudio-secrets")).map_err(|_| anyhow!("nao foi possivel decifrar secrets.json (chave diferente ou arquivo alterado)"))?;
        match serde_json::from_slice(&plain)? {
            Value::Object(m) => Ok(m),
            _ => Ok(Default::default()),
        }
    }

    pub fn secret_get(&self, key: &str) -> Result<Value> {
        Ok(self.read_secrets()?.get(key).cloned().unwrap_or(Value::Null))
    }

    pub fn secret_put(&self, key: &str, value: &Value) -> Result<()> {
        let mut m = self.read_secrets()?;
        if value.is_null() {
            m.remove(key);
        } else {
            m.insert(key.to_string(), value.clone());
        }
        let cipher = self.cipher()?;
        let enc = cipher.encrypt(&serde_json::to_vec(&Value::Object(m))?, Some(b"casstudio-secrets")).map_err(|e| anyhow!("{e}"))?;
        let p = self.dir.join("secrets.json");
        write_atomic(&p, &enc)?;
        restrict(&p);
        Ok(())
    }
}

// ---------------------------------------------------------------- arquivos

const MAX_READ: u64 = 64 * 1024 * 1024;

fn abs(path: &str) -> Result<PathBuf> {
    let p = PathBuf::from(path);
    if !p.is_absolute() {
        bail!("o caminho deve ser absoluto: '{path}'");
    }
    // normaliza . e .. sem exigir que o caminho exista
    let mut out = PathBuf::new();
    for c in p.components() {
        use std::path::Component::*;
        match c {
            ParentDir => {
                out.pop();
            }
            CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn s(p: &Path) -> String {
    let t = p.to_string_lossy().into_owned();
    // remove o prefixo \\?\ do Windows
    t.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(t)
}

fn roots() -> Vec<String> {
    let mut r = Vec::new();
    if cfg!(windows) {
        for l in b'A'..=b'Z' {
            let p = format!("{}:\\", l as char);
            if Path::new(&p).exists() {
                r.push(p);
            }
        }
    } else {
        r.push("/".to_string());
    }
    let h = s(&home_dir());
    if !r.contains(&h) {
        r.push(h);
    }
    r
}

pub fn fs_list(path: &str) -> Result<Value> {
    let dir = if path.trim().is_empty() { home_dir() } else { abs(path)? };
    let rd = std::fs::read_dir(&dir).with_context(|| format!("nao foi possivel abrir a pasta '{}'", dir.display()))?;
    let mut entries: Vec<(bool, String, Value)> = Vec::new();
    for e in rd.flatten() {
        let md = match e.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        // links quebrados/sem permissao: usa o que o metadata do proprio link diz
        let is_dir = std::fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(md.is_dir());
        let name = e.file_name().to_string_lossy().into_owned();
        let modified = md
            .modified()
            .ok()
            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .map(Value::String)
            .unwrap_or(Value::Null);
        entries.push((
            is_dir,
            name.to_lowercase(),
            json!({"name": name, "path": s(&e.path()), "dir": is_dir, "size": if is_dir { 0 } else { md.len() }, "modified": modified}),
        ));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(json!({
        "path": s(&dir),
        "parent": dir.parent().map(s),
        "sep": std::path::MAIN_SEPARATOR.to_string(),
        "home": s(&home_dir()),
        "roots": roots(),
        "entries": entries.into_iter().map(|e| e.2).collect::<Vec<_>>(),
    }))
}

/// Decodifica texto: BOM UTF-8/UTF-16LE/BE; sem BOM, UTF-8 com substituicao.
pub fn decode_text(b: &[u8]) -> String {
    if let Some(r) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(r).into_owned();
    }
    let utf16 = |r: &[u8], le: bool| {
        let u: Vec<u16> = r.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&u)
    };
    if let Some(r) = b.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(r, true);
    }
    if let Some(r) = b.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(r, false);
    }
    String::from_utf8_lossy(b).into_owned()
}

pub fn fs_read(path: &str) -> Result<Value> {
    let p = abs(path)?;
    let md = std::fs::metadata(&p).with_context(|| format!("nao foi possivel abrir '{}'", p.display()))?;
    if md.is_dir() {
        bail!("'{}' e uma pasta", p.display());
    }
    if md.len() > MAX_READ {
        bail!("o arquivo excede o limite de 64 MiB");
    }
    let b = std::fs::read(&p).with_context(|| format!("falha ao ler '{}'", p.display()))?;
    Ok(json!({"path": s(&p), "text": decode_text(&b)}))
}

pub fn fs_write(path: &str, text: &str) -> Result<Value> {
    let p = abs(path)?;
    if p.is_dir() {
        bail!("'{}' e uma pasta", p.display());
    }
    write_atomic(&p, text.as_bytes())?;
    Ok(json!({"path": s(&p)}))
}

pub fn fs_mkdir(path: &str) -> Result<Value> {
    let p = abs(path)?;
    std::fs::create_dir_all(&p).with_context(|| format!("nao foi possivel criar '{}'", p.display()))?;
    Ok(json!({"path": s(&p)}))
}

pub fn fs_rename(from: &str, to: &str) -> Result<Value> {
    let (f, t) = (abs(from)?, abs(to)?);
    if t.exists() {
        bail!("'{}' ja existe", t.display());
    }
    std::fs::rename(&f, &t).with_context(|| format!("nao foi possivel renomear '{}'", f.display()))?;
    Ok(json!({"path": s(&t)}))
}

pub fn fs_delete(path: &str) -> Result<()> {
    let p = abs(path)?;
    let md = std::fs::symlink_metadata(&p).with_context(|| format!("'{}' nao existe", p.display()))?;
    if md.is_dir() {
        std::fs::remove_dir(&p).with_context(|| format!("a pasta '{}' nao esta vazia ou nao pode ser removida", p.display()))
    } else {
        std::fs::remove_file(&p).with_context(|| format!("nao foi possivel excluir '{}'", p.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("casstudio_test_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn bom_e_decodificacao() {
        assert_eq!(decode_text(&[0xEF, 0xBB, 0xBF, b'a']), "a");
        assert_eq!(decode_text(&[0xFF, 0xFE, b'a', 0, 0xE9, 0]), "a\u{e9}");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0, b'a']), "a");
        assert_eq!(decode_text("olá".as_bytes()), "olá");
        assert_eq!(decode_text(&[b'a', 0xFF]), "a\u{FFFD}");
    }

    #[test]
    fn arquivos_ida_e_volta() {
        let d = tmp("fs");
        let f = d.join("sub").join("a.sql");
        assert!(fs_write(f.to_str().unwrap(), "x").is_ok());
        assert_eq!(fs_read(f.to_str().unwrap()).unwrap()["text"], "x");
        let l = fs_list(d.to_str().unwrap()).unwrap();
        assert_eq!(l["entries"][0]["name"], "sub");
        assert_eq!(l["entries"][0]["dir"], true);
        let g = d.join("sub").join("b.sql");
        fs_rename(f.to_str().unwrap(), g.to_str().unwrap()).unwrap();
        assert!(fs_rename(g.to_str().unwrap(), g.to_str().unwrap()).is_err());
        assert!(fs_delete(d.join("sub").to_str().unwrap()).is_err(), "pasta nao vazia");
        fs_delete(g.to_str().unwrap()).unwrap();
        fs_delete(d.join("sub").to_str().unwrap()).unwrap();
        assert!(fs_read("relativo.sql").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn segredos_cifrados() {
        let d = tmp("sec");
        let st = Store::new(d.clone());
        assert_eq!(st.secret_get("k").unwrap(), Value::Null);
        st.secret_put("k", &json!("S3nha!")).unwrap();
        assert_eq!(st.secret_get("k").unwrap(), json!("S3nha!"));
        let raw = std::fs::read(d.join("secrets.json")).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("S3nha"));
        st.secret_put("k", &Value::Null).unwrap();
        assert_eq!(st.secret_get("k").unwrap(), Value::Null);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn configuracoes() {
        let d = tmp("cfg");
        let st = Store::new(d.clone());
        assert_eq!(st.get_settings().unwrap(), json!({}));
        st.put_settings(&json!({"general": {"theme": "dark"}})).unwrap();
        assert_eq!(st.get_settings().unwrap()["general"]["theme"], "dark");
        assert!(st.put_settings(&json!([1])).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
