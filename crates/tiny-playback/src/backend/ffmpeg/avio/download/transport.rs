use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::{RequestBuilder, Response};
use tokio::runtime::Runtime;

use super::{
    HTTP_CACHE_NETWORK_READ_TIMEOUT, HttpDownloadError, HttpFailure, HttpRingCacheShared,
    SideDownloadRequest, http_cache_request_should_retry,
};

// Only time spent waiting for network I/O consumes this budget. In
// particular, waiting for room in a paused cache must not force a retry.
struct FirstByte {
    started_at: Instant,
    remaining: Option<Duration>,
}

impl FirstByte {
    fn charge(&mut self, elapsed: Duration) {
        if let Some(remaining) = &mut self.remaining {
            *remaining = remaining.saturating_sub(elapsed);
        }
    }
}

struct NetworkWait {
    phase: &'static str,
    seek_budget: Option<Duration>,
    status: Option<u16>,
}

/// Keep the demux/cache workers synchronous, but poll network I/O with a
/// cancellable future. Dropping the future/response closes an obsolete request;
/// it does not inject an error into a cache-hit AVIO seek.
pub(super) struct HttpClient {
    pub(super) inner: reqwest::Client,
    runtime: Runtime,
    #[cfg(test)]
    pub(super) body_read_started: Option<std::sync::mpsc::Sender<()>>,
}

impl HttpClient {
    pub(super) fn new() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let inner = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            inner,
            runtime,
            #[cfg(test)]
            body_read_started: None,
        })
    }

    pub(super) fn send(
        &self,
        request: RequestBuilder,
        shared: Arc<HttpRingCacheShared>,
        side: Option<SideDownloadRequest>,
        offset: u64,
        generation: u64,
        first_byte_timeout: Option<Duration>,
    ) -> Result<HttpResponse<'_>, HttpDownloadError> {
        let mut first_byte = FirstByte {
            started_at: Instant::now(),
            remaining: first_byte_timeout,
        };
        let future = {
            // reqwest constructs a timer eagerly for request-level timeouts.
            let _entered = self.runtime.enter();
            request.send()
        };
        let response = self.run(
            &shared,
            generation,
            side,
            offset,
            NetworkWait {
                phase: "headers",
                seek_budget: first_byte.remaining,
                status: None,
            },
            future,
        )?;
        let headers_elapsed = first_byte.started_at.elapsed();
        first_byte.charge(headers_elapsed);
        tracing::debug!(
            offset,
            generation,
            side_request = side.is_some(),
            status = response.status().as_u16(),
            headers_ms = headers_elapsed.as_secs_f64() * 1000.0,
            "received HTTP video cache response headers"
        );
        if side.is_none() {
            shared.set_download_active(generation, true);
        }
        Ok(HttpResponse {
            response,
            client: self,
            shared,
            generation,
            side,
            first_byte: Some(first_byte),
            pending: Vec::new(),
            pending_pos: 0,
        })
    }

    fn run<T>(
        &self,
        shared: &HttpRingCacheShared,
        generation: u64,
        side: Option<SideDownloadRequest>,
        offset: u64,
        wait: NetworkWait,
        future: impl Future<Output = Result<T, reqwest::Error>>,
    ) -> Result<T, HttpDownloadError> {
        self.runtime.block_on(async {
            let mut future = pin!(future);
            let timeout = wait.seek_budget.unwrap_or(HTTP_CACHE_NETWORK_READ_TIMEOUT);
            let started = tokio::time::Instant::now();
            let deadline = started + timeout;
            loop {
                if shared.request_cancelled(generation, side) {
                    return Err(HttpDownloadError::cancelled(offset));
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    tracing::debug!(
                        offset,
                        generation,
                        phase = wait.phase,
                        status = ?wait.status,
                        side_request = side.is_some(),
                        waited_ms = now.duration_since(started).as_millis(),
                        timeout_ms = timeout.as_millis(),
                        "HTTP video cache network wait timed out"
                    );
                    if wait.seek_budget.is_some() {
                        return Err(HttpDownloadError {
                            offset,
                            message: "HTTP 视频缓存跳转等待首字节超时".into(),
                            kind: HttpFailure::SeekFirstByteTimeout,
                        });
                    }
                    return Err(HttpDownloadError::new(
                        offset,
                        "HTTP 视频缓存网络读取超时".into(),
                        true,
                    ));
                }
                let poll_until = deadline.min(now + Duration::from_millis(25));
                if let Ok(result) = tokio::time::timeout_at(poll_until, &mut future).await {
                    // A seek can race with a ready response. Never publish its
                    // headers or bytes into the replacement request's state.
                    if shared.request_cancelled(generation, side) {
                        return Err(HttpDownloadError::cancelled(offset));
                    }
                    return result.map_err(|error| {
                        let error = error.without_url();
                        let retryable = http_cache_request_should_retry(&error);
                        // Display omits the underlying cause; retain it in the
                        // diagnostic log to distinguish body, TLS and I/O errors.
                        tracing::debug!(
                            offset,
                            generation,
                            phase = wait.phase,
                            status = ?wait.status,
                            waited_ms = started.elapsed().as_millis(),
                            side_request = side.is_some(),
                            retryable,
                            error = ?error,
                            "HTTP video cache transport failed"
                        );
                        HttpDownloadError::new(
                            offset,
                            format!("HTTP 视频缓存网络请求失败：{error}"),
                            retryable,
                        )
                    });
                }
            }
        })
    }
}

pub(super) struct HttpResponse<'a> {
    pub(super) response: Response,
    client: &'a HttpClient,
    shared: Arc<HttpRingCacheShared>,
    generation: u64,
    side: Option<SideDownloadRequest>,
    first_byte: Option<FirstByte>,
    pending: Vec<u8>,
    pending_pos: usize,
}

impl HttpResponse<'_> {
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn read(
        &mut self,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, HttpDownloadError> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.shared.request_cancelled(self.generation, self.side) {
            return Err(HttpDownloadError::cancelled(offset));
        }
        while self.pending_pos == self.pending.len() {
            #[cfg(test)]
            if let Some(started) = &self.client.body_read_started {
                let _ = started.send(());
            }
            let started_at = self.first_byte.as_ref().map(|_| Instant::now());
            let chunk = self.client.run(
                &self.shared,
                self.generation,
                self.side,
                offset,
                NetworkWait {
                    phase: if self.first_byte.is_some() {
                        "first_body"
                    } else {
                        "body"
                    },
                    seek_budget: self.first_byte.as_ref().and_then(|first| first.remaining),
                    status: Some(self.response.status().as_u16()),
                },
                self.response.chunk(),
            )?;
            let Some(chunk) = chunk else { return Ok(0) };
            if chunk.is_empty() {
                if let (Some(first), Some(start)) = (&mut self.first_byte, started_at) {
                    first.charge(start.elapsed());
                }
                continue;
            }
            if let Some(first) = self.first_byte.take() {
                tracing::debug!(
                    offset,
                    generation = self.generation,
                    side_request = self.side.is_some(),
                    first_byte_ms = first.started_at.elapsed().as_secs_f64() * 1000.0,
                    bytes = chunk.len(),
                    "received HTTP video cache first body bytes"
                );
            }
            self.pending.clear();
            self.pending.extend_from_slice(&chunk);
            self.pending_pos = 0;
        }
        let read = output.len().min(self.pending.len() - self.pending_pos);
        output[..read].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + read]);
        self.pending_pos += read;
        Ok(read)
    }
}

impl Drop for HttpResponse<'_> {
    fn drop(&mut self) {
        if self.side.is_none() {
            self.shared.set_download_active(self.generation, false);
        }
    }
}
