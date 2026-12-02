use super::buffered_range_client::AsyncBufferedHttpRangeClient;
use super::error::{HttpError, Result};
use super::range_client::AsyncHttpRangeClient;
use bytes::Bytes;

impl AsyncHttpRangeClient for reqwest::Client {
    async fn get_range(&self, url: &str, range: &str) -> Result<Bytes> {
        let response = self.get(url).header("Range", range).send().await?;
        if !response.status().is_success() {
            return Err(HttpError::HttpStatus(response.status().as_u16()));
        }
        response
            .bytes()
            .await
            .map_err(|e| HttpError::HttpError(e.to_string()))
    }

    async fn head_response_header(&self, url: &str, header: &str) -> Result<Option<String>> {
        let response = self.head(url).send().await?;
        if let Some(val) = response.headers().get(header) {
            let v = val
                .to_str()
                .map_err(|e| HttpError::HttpError(e.to_string()))?;
            Ok(Some(v.to_string()))
        } else {
            Ok(None)
        }
    }
}

/// Async HTTP client for HTTP Range requests with a buffer optimized for sequential reading.
pub type BufferedHttpRangeClient = AsyncBufferedHttpRangeClient<reqwest::Client>;

impl BufferedHttpRangeClient {
    pub fn new(url: &str) -> Self {
        Self::with(reqwest::Client::new(), url)
    }
}
