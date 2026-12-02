use super::error::{HttpError, Result};
use super::range_client::AsyncHttpRangeClient;
use bytes::{BufMut, BytesMut};
use std::cmp::{max, min};

/// Buffer for Range request reader (https://developer.mozilla.org/en-US/docs/Web/HTTP/Range_requests)
struct HttpRangeBuffer {
    buf: BytesMut,
    min_req_size: usize,
    /// Current position for sequential reading with `get_bytes`
    offset: usize,
    /// Lower index of buffer relative to input stream
    head: usize,
}

impl HttpRangeBuffer {
    pub fn new() -> Self {
        HttpRangeBuffer {
            buf: BytesMut::new(),
            min_req_size: 1024,
            offset: 0,
            head: 0,
        }
    }

    fn tail(&self) -> usize {
        self.head + self.buf.len()
    }

    fn get_request_range(&mut self, begin: usize, length: usize) -> Option<(usize, usize)> {
        //
        //            head  begin    tail
        //       +------+-----+---+---+------------+
        // File  |      |     |   |   |            |
        //       +------+-----+---+---+------------+
        // buf          |     |   |   |
        //              +-----+---+---+
        // Request            |   |
        //                    +---+
        //                    length

        trace!("read {begin}-{} ({length} bytes)", range_end(begin, length));
        // Download additional bytes if requested range is not in buffer
        if begin + length > self.tail() || begin < self.head {
            // Remove bytes before new begin
            if begin > self.head && begin < self.tail() {
                let _ = self.buf.split_to(begin - self.head);
                self.head = begin;
            } else if begin >= self.tail() || begin < self.head {
                self.buf.clear();
                self.head = begin;
            }

            // Read additional bytes into buffer
            let range_begin = max(begin, self.tail());
            let range_length = max(begin + length - range_begin, self.min_req_size);
            Some((range_begin, range_length))
        } else {
            None
        }
    }

    fn range(&mut self, begin: usize, length: usize) -> String {
        format!("bytes={begin}-{}", range_end(begin, length))
    }
}

fn range_end(begin: usize, length: usize) -> usize {
    (begin + length).saturating_sub(1)
}

/// HTTP client adapter for HTTP Range requests with a buffer optimized for sequential reading
pub struct AsyncBufferedHttpRangeClient<T: AsyncHttpRangeClient> {
    http_client: T,
    url: String,
    buffer: HttpRangeBuffer,
}

impl<T: AsyncHttpRangeClient> AsyncBufferedHttpRangeClient<T> {
    pub fn with(http_client: T, url: &str) -> AsyncBufferedHttpRangeClient<T> {
        AsyncBufferedHttpRangeClient {
            http_client,
            url: url.to_string(),
            buffer: HttpRangeBuffer::new(),
        }
    }

    /// Set minimal request size.
    pub fn set_min_req_size(&mut self, size: usize) {
        self.buffer.min_req_size = size;
    }

    /// Set minimal request size.
    pub fn min_req_size(&mut self, size: usize) -> &mut Self {
        self.set_min_req_size(size);
        self
    }

    /// Get `length` bytes with offset `begin`.
    pub async fn get_range(&mut self, begin: usize, length: usize) -> Result<&[u8]> {
        let slice_len = if let Some((range_begin, range_length)) =
            self.buffer.get_request_range(begin, length)
        {
            debug!(
                "http range request {range_begin}-{} ({range_length} bytes, {length} needed)",
                range_end(range_begin, range_length)
            );
            let range = self.buffer.range(range_begin, range_length);
            let needed = begin + length - range_begin;
            let bytes = match self.http_client.get_range(&self.url, &range).await {
                // A strict server can refuse the prefetched tail even when all required bytes exist.
                Err(HttpError::HttpStatus(416)) if needed > 0 && range_length > needed => {
                    let range = self.buffer.range(range_begin, needed);
                    self.http_client.get_range(&self.url, &range).await?
                }
                result => result?,
            };
            let eff_len = bytes.len();
            self.buffer.buf.put(bytes);
            min(range_begin - begin + eff_len, length)
        } else {
            length
        };
        self.buffer.offset = begin + slice_len;
        // Return slice from buffer
        let lower = begin - self.buffer.head;
        Ok(&self.buffer.buf[lower..lower + slice_len])
    }

    /// Get `length` bytes from current offset.
    pub async fn get_bytes(&mut self, length: usize) -> Result<&[u8]> {
        self.get_range(self.buffer.offset, length).await
    }

    /// Send a HEAD request and return response header value
    pub async fn head_response_header(&self, header: &str) -> Result<Option<String>> {
        self.http_client
            .head_response_header(&self.url, header)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_range_client::HttpError;
    use bytes::Bytes;
    use std::sync::{Arc, Mutex};

    /// Serves an in-memory resource with the same Range semantics as a real HTTP server:
    /// ranges are truncated at the end of the resource, and ranges starting after
    /// it are rejected with `416 Range Not Satisfiable`.
    struct MemoryClient {
        data: Vec<u8>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    const URL: &str = "memory://data";
    const DATA_LEN: usize = 2000;

    fn data() -> Vec<u8> {
        (0..DATA_LEN).map(|i| (i % 251) as u8).collect()
    }

    fn client() -> (
        AsyncBufferedHttpRangeClient<MemoryClient>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let http_client = MemoryClient {
            data: data(),
            requests: requests.clone(),
        };
        (
            AsyncBufferedHttpRangeClient::with(http_client, URL),
            requests,
        )
    }

    impl AsyncHttpRangeClient for MemoryClient {
        async fn get_range(&self, url: &str, range: &str) -> Result<Bytes> {
            assert_eq!(url, URL);
            self.requests.lock().unwrap().push(range.to_string());
            let (begin, end) = range
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .map(|(b, e)| (b.parse::<usize>().unwrap(), e.parse::<usize>().unwrap()))
                .expect("well formed range");
            if begin >= self.data.len() {
                return Err(HttpError::HttpStatus(416));
            }
            let end = min(end, self.data.len() - 1);
            Ok(Bytes::copy_from_slice(&self.data[begin..=end]))
        }

        async fn head_response_header(&self, _url: &str, header: &str) -> Result<Option<String>> {
            Ok((header == "content-length").then(|| self.data.len().to_string()))
        }
    }

    #[tokio::test]
    async fn sequential_read_is_served_from_buffer() -> Result<()> {
        let (mut client, requests) = client();
        let expected = data();
        let bytes = client.min_req_size(256).get_range(0, 3).await?;
        assert_eq!(bytes, &expected[0..3]);
        let next = client.get_bytes(1).await?; // From buffer - no HTTP request!
        assert_eq!(next, &expected[3..4]);
        assert_eq!(*requests.lock().unwrap(), ["bytes=0-255"]);
        Ok(())
    }

    #[tokio::test]
    async fn read_over_min_req_size() -> Result<()> {
        let (mut client, requests) = client();
        let bytes = client.min_req_size(4).get_range(0, 8).await?;
        assert_eq!(bytes, &data()[0..8]);
        assert_eq!(*requests.lock().unwrap(), ["bytes=0-7"]);
        Ok(())
    }

    #[tokio::test]
    async fn zero_range() -> Result<()> {
        let (mut client, _) = client();
        let bytes = client.get_range(100, 0).await?;
        assert!(bytes.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn after_end() -> Result<()> {
        let (mut client, _) = client();
        let expected = data();
        let tail = &expected[DATA_LEN - 10..];

        let bytes = client.get_range(DATA_LEN - 10, 10).await?;
        assert_eq!(bytes, tail);

        let bytes = client.get_bytes(10).await;
        assert_eq!(&bytes.unwrap_err().to_string(), "http status 416");

        // Requesting more than available returns what is left
        let bytes = client.get_range(DATA_LEN - 10, 20).await?;
        assert_eq!(bytes, tail);

        Ok(())
    }

    #[tokio::test]
    async fn buffer_overlap() -> Result<()> {
        let (mut client, requests) = client();
        let expected = data();
        let bytes = client.min_req_size(4).get_range(0, 3).await?;
        assert_eq!(bytes, &expected[0..3]);
        let bytes = client.get_range(3, 4).await?;
        assert_eq!(bytes, &expected[3..7]);
        let bytes = client.get_bytes(1).await?;
        assert_eq!(bytes, &expected[7..8]);
        // Only the missing bytes are requested
        assert_eq!(*requests.lock().unwrap(), ["bytes=0-3", "bytes=4-7"]);
        Ok(())
    }

    #[tokio::test]
    async fn backwards_read_refetches() -> Result<()> {
        let (mut client, requests) = client();
        let expected = data();
        let bytes = client.min_req_size(4).get_range(100, 4).await?;
        assert_eq!(bytes, &expected[100..104]);
        let bytes = client.get_range(10, 4).await?;
        assert_eq!(bytes, &expected[10..14]);
        assert_eq!(*requests.lock().unwrap(), ["bytes=100-103", "bytes=10-13"]);
        Ok(())
    }

    #[tokio::test]
    async fn head_response_header() -> Result<()> {
        let (client, _) = client();
        assert_eq!(
            client.head_response_header("content-length").await?,
            Some(DATA_LEN.to_string())
        );
        assert_eq!(client.head_response_header("etag").await?, None);
        Ok(())
    }
}
