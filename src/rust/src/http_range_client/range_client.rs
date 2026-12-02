use super::error::Result;
use async_trait::async_trait;
use bytes::Bytes;

/// Async HTTP client for Range requests
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub trait AsyncHttpRangeClient {
    /// Send a GET range request
    async fn get_range(&self, url: &str, range: &str) -> Result<Bytes>;
    /// Send a HEAD request and return response header value
    async fn head_response_header(&self, url: &str, header: &str) -> Result<Option<String>>;
}
