use std::fmt;

/// Coarse classification of an update failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The configuration (key, URL, version) is unusable.
    Config,
    /// Transport failure (DNS, TLS, timeout, connection reset).
    Network,
    /// The server answered with an unexpected HTTP status.
    Http,
    /// The server response violated the update protocol.
    Protocol,
    /// JSON could not be parsed or had the wrong shape.
    Json,
    /// Ed25519 signature verification failed.
    Signature,
    /// SHA-256 or size mismatch.
    Hash,
    /// Local filesystem failure.
    Io,
    /// The operation was cancelled by the caller.
    Cancelled,
    /// Another live installer already holds the install lock.
    Locked,
    /// A document exceeded its size cap.
    Oversize,
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Config => "config",
            Self::Network => "network",
            Self::Http => "http",
            Self::Protocol => "protocol",
            Self::Json => "json",
            Self::Signature => "signature",
            Self::Hash => "hash",
            Self::Io => "io",
            Self::Cancelled => "cancelled",
            Self::Locked => "locked",
            Self::Oversize => "oversize",
        };
        f.write_str(name)
    }
}

/// An update failure with a stable [`ErrorKind`] and a human-readable message.
#[derive(Debug, Clone)]
pub struct UpdateError {
    kind: ErrorKind,
    message: String,
}

impl UpdateError {
    /// Create a new error.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The error category.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Config, message)
    }

    pub(crate) fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, message)
    }

    pub(crate) fn signature(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Signature, message)
    }

    pub(crate) fn hash(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Hash, message)
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "operation cancelled")
    }

    pub(crate) fn locked(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Locked, message)
    }

    pub(crate) fn oversize(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Oversize, message)
    }

    pub(crate) fn http(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Http, message)
    }
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for UpdateError {}

impl From<std::io::Error> for UpdateError {
    fn from(value: std::io::Error) -> Self {
        Self::new(ErrorKind::Io, value.to_string())
    }
}

impl From<serde_json::Error> for UpdateError {
    fn from(value: serde_json::Error) -> Self {
        Self::new(ErrorKind::Json, value.to_string())
    }
}

impl From<reqwest::Error> for UpdateError {
    fn from(value: reqwest::Error) -> Self {
        Self::new(ErrorKind::Network, value.to_string())
    }
}

/// Result alias used throughout this crate.
pub type Result<T> = std::result::Result<T, UpdateError>;
