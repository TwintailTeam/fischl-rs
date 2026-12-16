use crate::games::Operation;
use crate::utils::downloader::DownloadingError;
use std::fmt;
use std::path::PathBuf;

pub type Result<T, E = FischlError> = std::result::Result<T, E>;

#[derive(Debug)]
pub enum FischlError {
    Cancelled,
    Unsupported { game: &'static str, operation: Operation },
    InvalidPath(PathBuf),
    RefusedRoot(PathBuf),
    NotPermitted(PathBuf),
    Link(PathBuf),
    Io { path: PathBuf, error: std::io::Error },
    Other(Box<dyn std::error::Error + Send + Sync>),
}

pub(crate) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    for cause in std::iter::successors(error.source(), |cause| cause.source()).map(ToString::to_string) {
        if !text.contains(&cause) {
            text = format!("{text}: {cause}");
        }
    }
    text
}

impl fmt::Display for FischlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FischlError::Cancelled => f.write_str("operation cancelled"),
            FischlError::Unsupported { game, operation } => write!(f, "{game} does not support {operation:?}"),
            FischlError::InvalidPath(path) => write!(f, "invalid path {}", path.display()),
            FischlError::RefusedRoot(path) => write!(f, "refusing to manage {} as a root", path.display()),
            FischlError::NotPermitted(path) => write!(f, "{} is not permitted by the file list", path.display()),
            FischlError::Link(path) => write!(f, "{} is a symlink or junction", path.display()),
            FischlError::Io { path, error } => write!(f, "{}: {error}", path.display()),
            FischlError::Other(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for FischlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FischlError::Other(error) => error.source(),
            _ => None,
        }
    }
}

impl From<&str> for FischlError {
    fn from(message: &str) -> Self { FischlError::Other(message.into()) }
}

impl From<String> for FischlError {
    fn from(message: String) -> Self { FischlError::Other(message.into()) }
}

impl From<std::io::Error> for FischlError {
    fn from(error: std::io::Error) -> Self { FischlError::Other(Box::new(error)) }
}

impl From<serde_json::Error> for FischlError {
    fn from(error: serde_json::Error) -> Self { FischlError::Other(Box::new(error)) }
}

impl From<reqwest::Error> for FischlError {
    fn from(error: reqwest::Error) -> Self { FischlError::Other(Box::new(error)) }
}

impl From<ttarchive::Error> for FischlError {
    fn from(error: ttarchive::Error) -> Self {
        match error {
            ttarchive::Error::Cancelled => FischlError::Cancelled,
            other => FischlError::Other(Box::new(other)),
        }
    }
}

impl From<tokio::task::JoinError> for FischlError {
    fn from(error: tokio::task::JoinError) -> Self { FischlError::Other(Box::new(error)) }
}

impl From<DownloadingError> for FischlError {
    fn from(error: DownloadingError) -> Self {
        match error {
            DownloadingError::Cancelled => FischlError::Cancelled,
            other => FischlError::Other(Box::new(other)),
        }
    }
}
