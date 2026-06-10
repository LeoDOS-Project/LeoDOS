//! Error types for the SpaceCoMP library.

use crate::packet::BuildError;
use crate::packet::ParseError;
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
    #[error("init failed")]
    Init,
}

impl From<core::fmt::Error> for SpaceCompError {
    fn from(_: core::fmt::Error) -> Self {
        Self::Init
    }
}
