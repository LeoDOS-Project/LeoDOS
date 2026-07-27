//! Error types for the SpaceCoMP library.

use crate::packet::BuildError;
use crate::packet::ParseError;
use crate::packet::Role;
use leodos_libcfs::error::CfsError;
use leodos_protocols::transport::srspp::api::cfs::TransportError;

/// Errors from SpaceCoMP operations.
#[derive(Debug, thiserror::Error)]
pub enum SpaceCompError {
    #[error(transparent)]
    Cfs(#[from] CfsError),
    #[error("parse: {0}")]
    Parse(#[from] ParseError),
    #[error("build: {0}")]
    Build(#[from] BuildError),
    #[error("transport: {0}")]
    Transport(#[from] TransportError<CfsError>),
    #[error("plan: {0}")]
    Plan(&'static str),
    #[error("buffer too small")]
    BufferTooSmall,
    #[error("queue full")]
    QueueFull,
    #[error("application error {code}")]
    Application { code: u16 },
    #[error(
        "upstream {role:?} assignment {assignment_id} failed with application error {error_code}"
    )]
    UpstreamFailure {
        role: Role,
        assignment_id: u8,
        error_code: u16,
    },
    #[error("init failed")]
    Init,
}

impl SpaceCompError {
    /// Creates a mission-defined application error.
    pub const fn application(code: u16) -> Self {
        Self::Application { code }
    }

    pub(crate) const fn failure_code(&self) -> u16 {
        match self {
            Self::Application { code } => *code,
            Self::UpstreamFailure { error_code, .. } => *error_code,
            _ => u16::MAX,
        }
    }
}

impl From<core::fmt::Error> for SpaceCompError {
    fn from(_: core::fmt::Error) -> Self {
        Self::Init
    }
}
