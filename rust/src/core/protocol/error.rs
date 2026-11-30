//! Canonical error classification and envelope for AgentGenome.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    NotFound,
    Unauthorized,
    RevisionConflict,
    IdempotencyConflict,
    QuotaExhausted,
    DepthExceeded,
    CycleDetected,
    MergeConflict,
    CapabilityUnsupported,
    BackendUnavailable,
    Busy,
    Stopped,
    ToolEffectUnknown,
    Io,
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::NotFound => "not_found",
            Self::Unauthorized => "unauthorized",
            Self::RevisionConflict => "revision_conflict",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::QuotaExhausted => "quota_exhausted",
            Self::DepthExceeded => "depth_exceeded",
            Self::CycleDetected => "cycle_detected",
            Self::MergeConflict => "merge_conflict",
            Self::CapabilityUnsupported => "capability_unsupported",
            Self::BackendUnavailable => "backend_unavailable",
            Self::Busy => "busy",
            Self::Stopped => "stopped",
            Self::ToolEffectUnknown => "tool_effect_unknown",
            Self::Io => "io_error",
            Self::Internal => "internal",
        }
    }

    pub fn http_status(self) -> u16 {
        match self {
            Self::InvalidArgument | Self::CycleDetected | Self::DepthExceeded => 400,
            Self::Unauthorized => 401,
            Self::NotFound => 404,
            Self::RevisionConflict
            | Self::IdempotencyConflict
            | Self::MergeConflict
            | Self::Busy => 409,
            Self::QuotaExhausted => 429,
            Self::CapabilityUnsupported => 422,
            Self::BackendUnavailable | Self::Stopped | Self::ToolEffectUnknown => 503,
            Self::Io | Self::Internal => 500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            subject: None,
        }
    }

    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    pub fn not_found(subject: impl Into<String>) -> Self {
        let s = subject.into();
        Self::new(ErrorCode::NotFound, format!("resource not found: {s}")).with_subject(s)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthorized, message)
    }

    pub fn conflict(subject: impl Into<String>, expected: u64, actual: u64) -> Self {
        let s = subject.into();
        Self::new(
            ErrorCode::RevisionConflict,
            format!("revision mismatch on {s}: expected {expected}, got {actual}"),
        )
        .with_subject(s)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::new(ErrorCode::Io, err.to_string())
    }
}
