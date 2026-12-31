use std::io;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CasError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("sql error {number}: {message}")]
    Sql { number: i32, message: String },
    #[error("A gravação excedeu o limite do SQL Raft V4. Divida em transações menores.")]
    RaftV4TooLarge,
    #[error("A política de segurança mudou; repita a transação.")]
    RaftV4PolicyChanged,
    #[error("sql error 8114: {0}")]
    ProcedureParameterConversion(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("not implemented: {0}")]
    NotImplemented(String),
    #[error("invalid argument: {0}")]
    Invalid(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    Permission(String),
    #[error("serialization error: {0}")]
    Serde(String),
}

pub type CasResult<T> = Result<T, CasError>;

impl From<serde_json::Error> for CasError {
    fn from(e: serde_json::Error) -> Self { CasError::Serde(e.to_string()) }
}
impl From<uuid::Error> for CasError {
    fn from(e: uuid::Error) -> Self { CasError::Invalid(e.to_string()) }
}
