//! Error and Result types.
use std::fmt::{Display, Formatter};

#[derive(Debug)]
pub enum HttpError {
    HttpStatus(u16),
    HttpError(String),
}

impl Display for HttpError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::HttpStatus(status) => write!(f, "http status {status}"),
            HttpError::HttpError(message) => write!(f, "http error `{message}`"),
        }
    }
}

impl std::error::Error for HttpError {}

pub type Result<T> = std::result::Result<T, HttpError>;

impl From<reqwest::Error> for HttpError {
    fn from(error: reqwest::Error) -> Self {
        if let Some(status) = error.status() {
            HttpError::HttpStatus(status.as_u16())
        } else {
            HttpError::HttpError(error.to_string())
        }
    }
}
