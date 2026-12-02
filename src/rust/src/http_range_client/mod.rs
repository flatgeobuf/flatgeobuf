//! HTTP client for HTTP Range requests with a buffer optimized for sequential reading.
//!
//! This module was adopted from the [`http-range-client`](https://github.com/pka/http-range-client)
//! crate (`MIT OR Apache-2.0`, Copyright (c) 2021 Pirmin Kalberer and contributors), reduced to
//! its async `reqwest` API. See `LICENSE-MIT` and `LICENSE-APACHE` in this directory.
//!
//! Other HTTP clients can be used via the [`AsyncBufferedHttpRangeClient`] adapter, after
//! implementing the [`AsyncHttpRangeClient`] trait.
//!
//! ## Usage example
//!
//! ```no_run
//! use flatgeobuf::http_range_client::*;
//!
//! # async fn get_async() -> Result<()> {
//! let mut client = BufferedHttpRangeClient::new("https://flatgeobuf.org/test/data/countries.fgb");
//! let bytes = client.min_req_size(256).get_range(0, 3).await?;
//! assert_eq!(bytes, b"fgb");
//! let version = client.get_bytes(1).await?; // From buffer - no HTTP request!
//! assert_eq!(version, [3]);
//! # Ok(())
//! # }
//! ```

mod buffered_range_client;
mod error;
mod range_client;
mod reqwest_client;

pub use buffered_range_client::AsyncBufferedHttpRangeClient;
pub use error::{HttpError, Result};
pub use range_client::AsyncHttpRangeClient;
pub use reqwest_client::BufferedHttpRangeClient;
