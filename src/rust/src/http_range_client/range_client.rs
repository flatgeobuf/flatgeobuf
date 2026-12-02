use super::error::Result;
use bytes::Bytes;
use std::future::Future;

/// Async HTTP client for Range requests
///
/// Implement this with plain `async fn`s (no `#[async_trait]` needed):
///
/// ```
/// use bytes::Bytes;
/// use flatgeobuf::http_range_client::{AsyncHttpRangeClient, Result};
///
/// struct MyClient;
///
/// impl AsyncHttpRangeClient for MyClient {
///     async fn get_range(&self, url: &str, range: &str) -> Result<Bytes> {
///         // Send a GET request with a `Range: {range}` header
///         # let _ = (url, range);
///         Ok(Bytes::new())
///     }
///
///     async fn head_response_header(&self, url: &str, header: &str) -> Result<Option<String>> {
///         // Send a HEAD request and return the value of `header`
///         # let _ = (url, header);
///         Ok(None)
///     }
/// }
/// ```
///
/// On all targets except `wasm32`, the returned futures must be `Send`.
pub trait AsyncHttpRangeClient {
    /// Send a GET range request
    #[cfg(not(target_arch = "wasm32"))]
    fn get_range(&self, url: &str, range: &str) -> impl Future<Output = Result<Bytes>> + Send;
    /// Send a GET range request
    #[cfg(target_arch = "wasm32")]
    fn get_range(&self, url: &str, range: &str) -> impl Future<Output = Result<Bytes>>;

    /// Send a HEAD request and return response header value
    #[cfg(not(target_arch = "wasm32"))]
    fn head_response_header(
        &self,
        url: &str,
        header: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;
    /// Send a HEAD request and return response header value
    #[cfg(target_arch = "wasm32")]
    fn head_response_header(
        &self,
        url: &str,
        header: &str,
    ) -> impl Future<Output = Result<Option<String>>>;
}
