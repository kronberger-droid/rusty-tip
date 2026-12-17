use thiserror::Error;

#[derive(Debug, Error)]
pub enum SpmError {
    /// Network/IO failure
    #[error("IO error: {context}")]
    Io {
        #[source]
        source: std::io::Error,
        context: String,
    },
    /// Operation timed out
    #[error("Timeout: {0}")]
    Timeout(String),
    /// Protocol-level errors (malformed responses, type mismatches)
    #[error("Protocol error: {0}")]
    Protocol(String),
    /// Hardware/server reported error
    #[error("Hardware error (code {code}: {message})")]
    Hardware { code: i32, message: String },
    /// Workflow or execution logic error
    #[error("{0}")]
    Workflow(String),
    /// Operation not supported by the current controller
    #[error("Unsupported: {0}")]
    Unsupported(String),
    /// A rule refused the command; nothing was sent
    #[error("{0}")]
    Refused(#[from] crate::machine_state::Refusal),
    /// A routine was missing something it needs, and did not start
    #[error("{0}")]
    NotReady(#[from] crate::machine_state::NotReady),
    /// Clean shutdown requested by user (e.g. Ctrl+C)
    #[error("Shutdown requested by user")]
    ShutdownRequested,
    /// The time limit of the whole run ran out, see
    /// [`ShutdownFlag::with_deadline`](crate::shutdown::ShutdownFlag::with_deadline)
    #[error("The run's time limit of {0:?} ran out")]
    RunLimit(std::time::Duration),
}

impl SpmError {
    /// Returns `true` if this error indicates a broken or timed-out connection
    /// where a reconnect might help.
    pub fn is_connection_error(&self) -> bool {
        matches!(self, SpmError::Io { .. } | SpmError::Timeout(_))
    }
}

impl From<nanonis_rs::NanonisError> for SpmError {
    fn from(value: nanonis_rs::NanonisError) -> Self {
        match value {
            nanonis_rs::NanonisError::Io { source, context } => Self::Io { source, context },
            nanonis_rs::NanonisError::Timeout(s) => Self::Timeout(s),
            nanonis_rs::NanonisError::Protocol(s) => Self::Protocol(s),
            nanonis_rs::NanonisError::Server { code, message } => Self::Hardware { code, message },
        }
    }
}
