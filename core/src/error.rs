use thiserror::Error;

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid configuration: {0}")]
    ConfigInvalid(String),

    #[error("corrupt state file quarantined: {0}")]
    CorruptState(String),

    #[error("keychain error: {0}")]
    Keychain(String),

    #[error("redaction invariant violated: {0}")]
    Redact(String),

    #[error("SSRF or insecure endpoint blocked: {0}")]
    SsrfBlocked(String),

    #[error("LLM circuit breaker open: {0}")]
    CircuitBreakerOpen(String),

    #[error("LLM error: {0}")]
    Llm(String),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("subprocess error: {0}")]
    Proc(String),

    #[error("notification error: {0}")]
    Notify(String),

    #[error("lock busy: {0}")]
    LockBusy(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("internal error: {0}")]
    Internal(String),
}
