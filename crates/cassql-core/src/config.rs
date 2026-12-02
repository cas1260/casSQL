use crate::{CasError, CasResult};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub data_dir: PathBuf,
    pub log_dir: PathBuf,
    pub listen_addr: String,
    pub port: u16,
    pub max_connections: usize,
    pub buffer_pool_pages: usize,
    pub page_size: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./data"),
            log_dir: PathBuf::from("./logs"),
            listen_addr: "127.0.0.1".to_string(),
            port: 1433,
            max_connections: 100,
            buffer_pool_pages: 1024,
            page_size: 8192,
        }
    }
}

impl ServerConfig {
    pub fn load(path: &std::path::Path) -> CasResult<Self> {
        let s = std::fs::read_to_string(path)?;
        serde_json::from_str(&s).map_err(|e| {
            CasError::Invalid(format!(
                "invalid server configuration JSON in '{}': {}",
                path.display(),
                e
            ))
        })
    }

    pub fn load_or_default(path: &std::path::Path) -> Self {
        if let Ok(s) = std::fs::read_to_string(path) {
            serde_json::from_str(&s).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(p) = path.parent() {
            if !p.as_os_str().is_empty() {
                std::fs::create_dir_all(p)?;
            }
        }
        let s = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_config_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("cassql_core_cfg_{}_{}", tag, Uuid::new_v4()))
            .join("server_config.json")
    }

    #[test]
    fn test_server_config_defaults() {
        let cfg = ServerConfig::default();
        assert_eq!(cfg.data_dir, PathBuf::from("./data"));
        assert_eq!(cfg.log_dir, PathBuf::from("./logs"));
        assert_eq!(cfg.listen_addr, "127.0.0.1");
        assert_eq!(cfg.port, 1433);
        assert_eq!(cfg.max_connections, 100);
        assert_eq!(cfg.buffer_pool_pages, 1024);
        assert_eq!(cfg.page_size, 8192);
    }

    #[test]
    fn test_server_config_save_and_load_roundtrip() {
        let path = temp_config_path("roundtrip");
        let cfg = ServerConfig {
            data_dir: PathBuf::from("/var/lib/cassql"),
            log_dir: PathBuf::from("/var/log/cassql"),
            listen_addr: "127.0.0.1".to_string(),
            port: 14330,
            max_connections: 250,
            buffer_pool_pages: 2048,
            page_size: 8192,
        };

        cfg.save(&path).unwrap();
        let loaded = ServerConfig::load(&path).unwrap();
        assert_eq!(loaded, cfg);

        let loaded_or_def = ServerConfig::load_or_default(&path);
        assert_eq!(loaded_or_def, cfg);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn test_server_config_load_invalid_json_and_missing_file() {
        let path = temp_config_path("invalid");
        let missing = ServerConfig::load(&path).unwrap_err();
        assert!(matches!(missing, CasError::Io(_)));
        assert_eq!(ServerConfig::load_or_default(&path), ServerConfig::default());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not valid json").unwrap();

        let err = ServerConfig::load(&path).unwrap_err();
        assert!(matches!(err, CasError::Invalid(ref msg) if msg.contains("invalid server configuration JSON")));
        assert_eq!(ServerConfig::load_or_default(&path), ServerConfig::default());

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
