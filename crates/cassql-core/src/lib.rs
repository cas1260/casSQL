pub mod config;
pub mod det;
pub mod error;
pub mod ids;
pub mod private_fs;
pub mod replace;
pub mod version;

pub use config::{ClusterConfig, ClusterMode, ClusterPeer, ServerConfig};
pub use error::{CasError, CasResult};
pub use ids::{DatabaseId, ObjectId, PageId, SessionId, TxnId, Lsn};

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
    Snapshot,
    ReadCommittedSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlState {
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct SqlError {
    pub number: i32,
    pub severity: u8,
    pub state: u8,
    pub message: String,
    pub sqlstate: Option<String>,
}

impl SqlError {
    pub fn new(number: i32, severity: u8, state: u8, message: impl Into<String>) -> Self {
        Self { number, severity, state, message: message.into(), sqlstate: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io;

    #[test]
    fn test_isolation_levels_and_sql_state() {
        let levels = [
            IsolationLevel::ReadUncommitted,
            IsolationLevel::ReadCommitted,
            IsolationLevel::RepeatableRead,
            IsolationLevel::Serializable,
            IsolationLevel::Snapshot,
            IsolationLevel::ReadCommittedSnapshot,
        ];
        for (i, a) in levels.iter().enumerate() {
            for (j, b) in levels.iter().enumerate() {
                assert_eq!(a == b, i == j);
            }
        }
        assert_ne!(SqlState::Success, SqlState::Error);
        assert_eq!(SqlState::Success, SqlState::Success);
    }

    #[test]
    fn test_sql_error_and_cas_error_conversions() {
        let sql_err = SqlError::new(18456, 14, 8, "Login failed for user 'sa'.");
        assert_eq!(sql_err.number, 18456);
        assert_eq!(sql_err.severity, 14);
        assert_eq!(sql_err.state, 8);
        assert_eq!(sql_err.message, "Login failed for user 'sa'.");
        assert!(sql_err.sqlstate.is_none());

        let io_err: CasError = io::Error::new(io::ErrorKind::NotFound, "missing").into();
        assert!(matches!(io_err, CasError::Io(_)));
        assert!(io_err.to_string().contains("io error:"));

        let serde_err: CasError = serde_json::from_str::<ServerConfig>("bad").unwrap_err().into();
        assert!(matches!(serde_err, CasError::Serde(_)));
        assert!(serde_err.to_string().contains("serialization error:"));

        let uuid_err: CasError = uuid::Uuid::parse_str("not-a-uuid").unwrap_err().into();
        assert!(matches!(uuid_err, CasError::Invalid(_)));
        assert!(uuid_err.to_string().contains("invalid argument:"));

        let cas_sql = CasError::Sql {
            number: 2627,
            message: "Violation of PRIMARY KEY constraint.".into(),
        };
        assert_eq!(
            cas_sql.to_string(),
            "sql error 2627: Violation of PRIMARY KEY constraint."
        );
    }

    #[test]
    fn test_core_ids_equality_ordering_and_serde() {
        assert_eq!(DatabaseId(1), DatabaseId(1));
        assert_ne!(DatabaseId(1), DatabaseId(2));
        assert_eq!(ObjectId(10), ObjectId(10));
        assert_eq!(PageId(42), PageId(42));
        assert_eq!(TxnId(7), TxnId(7));

        assert!(Lsn(1) < Lsn(2));
        assert_eq!(Lsn(5).cmp(&Lsn(5)), std::cmp::Ordering::Equal);

        let s1 = SessionId::new();
        let s2 = SessionId::default();
        assert_ne!(s1, s2);

        let mut set = HashSet::new();
        set.insert(s1);
        set.insert(s2);
        assert_eq!(set.len(), 2);

        let json = serde_json::to_string(&s1).unwrap();
        let back: SessionId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, s1);
    }
}
