use flatbuffers::InvalidFlatbuffer;
use std::fmt::{Display, Formatter};

#[derive(Debug)]
pub enum Error {
    MissingMagicBytes,
    NoIndex,
    #[cfg(feature = "http")]
    HttpClient(crate::http_range_client::HttpError),
    IllegalHeaderSize(usize),
    InvalidFlatbuffer(InvalidFlatbuffer),
    IO(std::io::Error),
    UnsupportedGeometryType(String),
    #[cfg(feature = "index-sidecar")]
    IndexSidecar(String),
}
pub type Result<T> = std::result::Result<T, Error>;

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::MissingMagicBytes => "Missing magic bytes. Is this an fgb file?".fmt(f),
            Error::NoIndex => "Index missing".fmt(f),
            #[cfg(feature = "http")]
            Error::HttpClient(http_client) => http_client.fmt(f),
            Error::IllegalHeaderSize(size) => write!(f, "Illegal header size: {size}"),
            Error::InvalidFlatbuffer(invalid_flatbuffer) => invalid_flatbuffer.fmt(f),
            Error::IO(io) => io.fmt(f),
            Error::UnsupportedGeometryType(s) => f.write_str(s),
            #[cfg(feature = "index-sidecar")]
            Error::IndexSidecar(s) => write!(f, "Index sidecar: {s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(value: std::io::Error) -> Self {
        Self::IO(value)
    }
}

impl From<InvalidFlatbuffer> for Error {
    fn from(value: InvalidFlatbuffer) -> Self {
        Error::InvalidFlatbuffer(value)
    }
}

#[cfg(feature = "http")]
impl From<crate::http_range_client::HttpError> for Error {
    fn from(value: crate::http_range_client::HttpError) -> Self {
        Error::HttpClient(value)
    }
}
