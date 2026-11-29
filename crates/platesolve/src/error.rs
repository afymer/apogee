use thiserror::Error;

/// Failure modes shared by every [`crate::PlateSolver`] backend.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum SolveError {
    #[error("invalid image: {0}")]
    InvalidImage(String),
    #[error("too few stars detected: found {found}, need at least {required}")]
    TooFewStars { found: usize, required: usize },
    #[error("no catalog match within the search region")]
    NoMatch,
    #[error("solver backend failed: {0}")]
    Backend(String),
}
