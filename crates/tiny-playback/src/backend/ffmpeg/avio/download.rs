use std::{error::Error as StdError, sync::Arc, time::Duration};

use super::super::HTTP_CACHE_SEEK_FIRST_BYTE_TIMEOUT;
use super::{
    HTTP_CACHE_NETWORK_READ_TIMEOUT,
    cache::{
        CacheAppendPermit, CacheAppendResult, CacheRetryPermit, HttpRingCacheShared, PlaybackRange,
        SideDownloadRequest,
    },
    http::{
        content_len_from_response, content_range_from_headers,
        http_cache_playback_range_request_bytes, http_cache_range_header,
        http_cache_range_request_len, http_cache_range_request_timeout,
        unsatisfied_content_range_len,
    },
};

#[path = "download/transport.rs"]
mod transport;
use transport::HttpClient;

const HTTP_CACHE_MAX_RETRIES: u32 = 5;
const HTTP_CACHE_RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
const HTTP_CACHE_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug)]
enum HttpDownloadOutcome {
    Eof,
    Restart(u64),
    Stopped,
}

#[derive(Debug)]
struct HttpDownloadError {
    offset: u64,
    message: String,
    kind: HttpFailure,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HttpFailure {
    Cancelled,
    Permanent,
    Transient,
    SeekFirstByteTimeout,
}

impl HttpDownloadError {
    fn cancelled(offset: u64) -> Self {
        Self {
            offset,
            message: "HTTP 请求已被替代或取消".into(),
            kind: HttpFailure::Cancelled,
        }
    }

    fn new(offset: u64, message: String, retryable: bool) -> Self {
        Self {
            offset,
            message,
            kind: if retryable {
                HttpFailure::Transient
            } else {
                HttpFailure::Permanent
            },
        }
    }

    fn retryable(&self) -> bool {
        matches!(
            self.kind,
            HttpFailure::Transient | HttpFailure::SeekFirstByteTimeout
        )
    }
}

#[derive(Default)]
struct HttpRetryState {
    cursor: Option<(u64, u64)>,
    retries: u32,
    bounded_seek: bool,
}

impl HttpRetryState {
    fn use_bounded_range(&self, generation: u64, offset: u64) -> bool {
        self.bounded_seek && self.cursor == Some((generation, offset))
    }

    fn next_delay(
        &mut self,
        generation: u64,
        error: &HttpDownloadError,
    ) -> Option<(u32, Duration)> {
        if !error.retryable() {
            return None;
        }
        let cursor = (generation, error.offset);
        if self.cursor != Some(cursor) {
            self.reset();
            self.cursor = Some(cursor);
        }
        if self.retries >= HTTP_CACHE_MAX_RETRIES {
            return None;
        }
        self.bounded_seek |= error.kind == HttpFailure::SeekFirstByteTimeout;
        let multiplier = 1_u32.checked_shl(self.retries).unwrap_or(u32::MAX);
        let delay = HTTP_CACHE_RETRY_BASE_DELAY
            .saturating_mul(multiplier)
            .min(HTTP_CACHE_RETRY_MAX_DELAY);
        self.retries = self.retries.saturating_add(1);
        Some((self.retries, delay))
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(super) fn http_ring_cache_download_loop(
    shared: Arc<HttpRingCacheShared>,
    url: String,
    headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
) {
    let client = match HttpClient::new() {
        Ok(client) => client,
        Err(error) => {
            shared.set_error_at(None, 0, format!("创建 HTTP 视频缓存客户端失败：{error}"));
            return;
        }
    };

    let mut offset = 0;
    let mut retry_state = HttpRetryState::default();
    loop {
        if shared.should_stop() {
            return;
        }
        if let Some(next_offset) = shared.take_restart_offset() {
            offset = next_offset;
            retry_state.reset();
        }
        match shared.wait_for_append_capacity(offset) {
            CacheAppendPermit::Ready(_) => {}
            #[cfg(test)]
            CacheAppendPermit::Full => continue,
            CacheAppendPermit::Restart(next_offset) => {
                offset = next_offset;
                retry_state.reset();
                continue;
            }
            CacheAppendPermit::Stopped => return,
        }

        let Some(range) = shared.begin_download_at(offset) else {
            offset = shared.download_offset();
            retry_state.reset();
            continue;
        };
        let request_generation = range.generation;
        let bounded_seek = retry_state.use_bounded_range(request_generation, offset);
        match download_playback_range(
            &client,
            &url,
            &headers,
            Arc::clone(&shared),
            range,
            bounded_seek,
        ) {
            Ok(HttpDownloadOutcome::Eof) => {
                retry_state.reset();
                if !shared.mark_eof(request_generation) {
                    offset = shared.download_offset();
                    continue;
                }
                match shared.wait_for_restart_after_eof() {
                    Some(next_offset) => offset = next_offset,
                    None => return,
                }
            }
            Ok(HttpDownloadOutcome::Restart(next_offset)) => {
                offset = next_offset;
                retry_state.reset();
            }
            Ok(HttpDownloadOutcome::Stopped) => return,
            Err(error) => {
                if shared.should_stop() {
                    return;
                }
                if let Some(next_offset) = shared.take_restart_offset() {
                    offset = next_offset;
                    retry_state.reset();
                    continue;
                }
                if error.kind == HttpFailure::Cancelled
                    || shared.request_cancelled(request_generation, None)
                {
                    offset = shared.download_offset();
                    retry_state.reset();
                    continue;
                }
                offset = error.offset;
                if let Some((retry, delay)) = retry_state.next_delay(request_generation, &error) {
                    tracing::warn!(
                        offset = error.offset,
                        generation = request_generation,
                        reason = ?error.kind,
                        bounded_seek = retry_state.bounded_seek,
                        retry,
                        max_retries = HTTP_CACHE_MAX_RETRIES,
                        retry_delay_ms = delay.as_millis(),
                        error = %error.message,
                        "retrying HTTP stream cache range after transient failure"
                    );
                    if !shared.wait_for_retry_delay(delay, request_generation, None) {
                        return;
                    }
                    continue;
                }

                let reader_offset = shared.reader_offset_now();
                if reader_offset < error.offset {
                    tracing::warn!(
                        offset = error.offset,
                        reader_offset,
                        retryable = error.retryable(),
                        error = %error.message,
                        "HTTP prefetch failed; deferring playback error until the reader reaches the gap"
                    );
                    match shared.wait_for_reader_at_or_restart(error.offset) {
                        CacheRetryPermit::Ready if error.retryable() => {
                            retry_state.reset();
                            continue;
                        }
                        CacheRetryPermit::Ready => {}
                        CacheRetryPermit::Restart(next_offset) => {
                            offset = next_offset;
                            retry_state.reset();
                            continue;
                        }
                        CacheRetryPermit::Stopped => return,
                    }
                }

                if !shared.set_error_at(Some(request_generation), error.offset, error.message) {
                    offset = shared.download_offset();
                    retry_state.reset();
                    continue;
                }
                match shared.wait_for_restart_after_error(error.offset) {
                    CacheRetryPermit::Ready => {
                        retry_state.reset();
                    }
                    CacheRetryPermit::Restart(next_offset) => {
                        offset = next_offset;
                        retry_state.reset();
                    }
                    CacheRetryPermit::Stopped => return,
                }
            }
        }
    }
}

pub(super) fn http_ring_cache_side_download_loop(
    shared: Arc<HttpRingCacheShared>,
    url: String,
    headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
) {
    let client = match HttpClient::new() {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "creating HTTP side-cache client failed");
            return;
        }
    };

    loop {
        if shared.should_stop() {
            return;
        }
        let Some(request) = shared.wait_for_side_download_request() else {
            return;
        };
        let mut offset = request.offset;
        let mut retry_state = HttpRetryState::default();
        let request_generation = request.generation;
        loop {
            match download_http_side_cache_range(
                &client,
                &url,
                &headers,
                Arc::clone(&shared),
                request,
                offset,
            ) {
                Ok(HttpDownloadOutcome::Restart(next_offset)) => {
                    offset = next_offset;
                    retry_state.reset();
                }
                Ok(HttpDownloadOutcome::Eof) => {
                    shared.finish_side_download(request, true);
                    break;
                }
                Ok(HttpDownloadOutcome::Stopped) => {
                    shared.finish_side_download(request, false);
                    if shared.should_stop() {
                        return;
                    }
                    break;
                }
                Err(error) => {
                    if shared.should_stop() {
                        shared.finish_side_download(request, false);
                        return;
                    }
                    if error.kind == HttpFailure::Cancelled {
                        shared.finish_side_download(request, false);
                        break;
                    }
                    offset = error.offset;
                    if let Some((retry, delay)) = retry_state.next_delay(request.generation, &error)
                    {
                        tracing::warn!(
                            offset = error.offset,
                            request_offset = request.offset,
                            range_kind = ?request.range_kind,
                            retry,
                            max_retries = HTTP_CACHE_MAX_RETRIES,
                            retry_delay_ms = delay.as_millis(),
                            error = %error.message,
                            "retrying HTTP side-cache range after transient failure"
                        );
                        if !shared.wait_for_retry_delay(delay, request_generation, Some(request)) {
                            shared.finish_side_download(request, false);
                            return;
                        }
                        continue;
                    }
                    shared.finish_side_download_with_error(request, error.offset, error.message);
                    break;
                }
            }
        }
    }
}

fn download_playback_range(
    client: &HttpClient,
    url: &str,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    shared: Arc<HttpRingCacheShared>,
    request_range: PlaybackRange,
    bounded_seek: bool,
) -> std::result::Result<HttpDownloadOutcome, HttpDownloadError> {
    let PlaybackRange {
        mut offset,
        generation,
        content_len: known_content_len,
        request_bytes,
        continuous,
        seek_start,
    } = request_range;
    if known_content_len.is_some_and(|content_len| offset >= content_len) {
        return Ok(HttpDownloadOutcome::Eof);
    }

    let range_request_bytes = http_cache_playback_range_request_bytes(request_bytes);
    let bounded_seek = bounded_seek && seek_start;
    let continuous_request = continuous && !bounded_seek;
    let first_byte_timeout = seek_start.then_some(HTTP_CACHE_SEEK_FIRST_BYTE_TIMEOUT);
    // Some Emby proxy chains do not start a response for an omitted Range end
    // (`bytes=0-`) even though they immediately serve bounded ranges. Preserve
    // mpv's one-live-response behavior without that compatibility trap by
    // spelling the known content end explicitly. If the length is not known
    // yet, bootstrap it with one small bounded request and continue through the
    // discovered end on the next request.
    let continuous_content_end = continuous_request
        .then_some(known_content_len)
        .flatten()
        .and_then(|content_len| content_len.checked_sub(1));
    let range = continuous_content_end.map_or_else(
        || http_cache_range_header(offset, known_content_len, range_request_bytes),
        |content_end| format!("bytes={offset}-{content_end}"),
    );
    let range_len = continuous_content_end
        .is_none()
        .then(|| http_cache_range_request_len(offset, known_content_len, range_request_bytes));
    // The recovery range is bounded in bytes. Slow but healthy body reads
    // after its first byte must not be cut off by a whole-response timer.
    let request_timeout = range_len
        .filter(|_| !seek_start)
        .map(http_cache_range_request_timeout);
    let request_range_mode = if bounded_seek {
        "seek_recovery_bounded"
    } else if continuous_content_end.is_some() {
        "continuous_explicit_end"
    } else if continuous_request {
        "bootstrap_bounded"
    } else {
        "bounded"
    };
    tracing::debug!(
        offset,
        generation,
        first_byte_timeout_ms = ?first_byte_timeout.map(|timeout| timeout.as_millis()),
        range = %range,
        range_len = ?range_len,
        continuous_request,
        request_range_mode,
        bounded_range_request_bytes = range_request_bytes,
        request_timeout_ms = ?request_timeout.map(|timeout| timeout.as_millis()),
        network_read_timeout_ms = HTTP_CACHE_NETWORK_READ_TIMEOUT.as_millis(),
        "requesting HTTP stream cache range"
    );
    let mut request = client
        .inner
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header(reqwest::header::CONNECTION, "keep-alive")
        .header(reqwest::header::RANGE, range.as_str());
    if let Some(request_timeout) = request_timeout {
        request = request.timeout(request_timeout);
    }
    for (name, value) in headers {
        request = request.header(name, value);
    }

    let mut response = client.send(
        request,
        Arc::clone(&shared),
        None,
        offset,
        generation,
        first_byte_timeout,
    )?;
    let status = response.response.status();
    let requested_end = continuous_content_end
        .map(|end| end + 1)
        .or_else(|| range_len.map(|len| offset.saturating_add(len)));
    let validated = validate_http_response(&response.response, offset, requested_end)?;
    shared.set_content_len(response.generation(), validated.content_len);
    if validated.eof {
        return Ok(HttpDownloadOutcome::Eof);
    }
    let response_end_exclusive = validated.end;

    let mut chunk = vec![0; shared.chunk_size()];
    loop {
        if shared.should_stop() {
            return Ok(HttpDownloadOutcome::Stopped);
        }
        if status == reqwest::StatusCode::PARTIAL_CONTENT
            && response_end_exclusive.is_some_and(|response_end| offset >= response_end)
        {
            return Ok(HttpDownloadOutcome::Restart(offset));
        }
        // Keep the current validated response alive while downstream output is
        // briefly backpressured. mpv similarly pauses demux consumption without
        // turning every VO watermark transition into a new HTTP request. The
        // previous non-blocking probe abandoned the response here, producing
        // dozens of arbitrary byte-range seams during a few seconds of Vulkan
        // playback. Apart from wasting requests, those seams make a proxy-side
        // short/incorrect splice indistinguishable from a damaged HEVC packet.
        let capacity = match shared.wait_for_download_capacity(offset, Some(generation)) {
            CacheAppendPermit::Ready(capacity) => capacity,
            #[cfg(test)]
            CacheAppendPermit::Full => continue,
            CacheAppendPermit::Restart(next_offset) => {
                return Ok(HttpDownloadOutcome::Restart(next_offset));
            }
            CacheAppendPermit::Stopped => return Ok(HttpDownloadOutcome::Stopped),
        };
        let response_remaining = response_end_exclusive
            .map(|response_end| response_end.saturating_sub(offset))
            .unwrap_or(u64::MAX);
        let read_capacity = chunk
            .len()
            .min(capacity)
            .min(usize::try_from(response_remaining).unwrap_or(usize::MAX));
        if read_capacity == 0 {
            return Ok(HttpDownloadOutcome::Restart(offset));
        }
        let read = response.read(offset, &mut chunk[..read_capacity])?;
        if read == 0 {
            if response_end_exclusive.is_some_and(|response_end| offset < response_end) {
                return Err(HttpDownloadError::new(
                    offset,
                    "HTTP 视频缓存响应在预期 range 结束前提前关闭".to_string(),
                    true,
                ));
            }
            if status == reqwest::StatusCode::PARTIAL_CONTENT {
                return Ok(HttpDownloadOutcome::Restart(offset));
            }
            return Ok(HttpDownloadOutcome::Eof);
        }
        match shared.append_download_bytes(response.generation(), offset, &chunk[..read]) {
            CacheAppendResult::Appended => {
                offset = offset.saturating_add(read as u64);
            }
            CacheAppendResult::Restart(next_offset) => {
                return Ok(HttpDownloadOutcome::Restart(next_offset));
            }
            CacheAppendResult::Stopped => return Ok(HttpDownloadOutcome::Stopped),
        }
    }
}

fn download_http_side_cache_range(
    client: &HttpClient,
    url: &str,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    shared: Arc<HttpRingCacheShared>,
    request: SideDownloadRequest,
    mut offset: u64,
) -> std::result::Result<HttpDownloadOutcome, HttpDownloadError> {
    let known_content_len = shared.content_len_now();
    if known_content_len.is_some_and(|content_len| offset >= content_len) {
        return Ok(HttpDownloadOutcome::Eof);
    }

    let range_request_bytes = request.end_offset.saturating_sub(request.offset);
    let Some(request_bytes) = side_request_remaining_bytes(request, offset, known_content_len)
    else {
        return Ok(HttpDownloadOutcome::Eof);
    };
    let range = http_cache_range_header(offset, known_content_len, request_bytes);
    let range_len = http_cache_range_request_len(offset, known_content_len, request_bytes);
    let request_timeout = http_cache_range_request_timeout(range_len);
    tracing::debug!(
        offset,
        request_offset = request.offset,
        range = %range,
        range_len,
        range_request_bytes_effective = range_request_bytes,
        request_timeout_ms = request_timeout.as_millis(),
        range_kind = ?request.range_kind,
        "requesting HTTP side cache range"
    );
    let mut http_request = client
        .inner
        .get(url)
        .timeout(request_timeout)
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header(reqwest::header::CONNECTION, "keep-alive")
        .header(reqwest::header::RANGE, range.as_str());
    for (name, value) in headers {
        http_request = http_request.header(name, value);
    }

    let mut response = client.send(
        http_request,
        Arc::clone(&shared),
        Some(request),
        offset,
        request.generation,
        None,
    )?;
    let validated = validate_http_response(
        &response.response,
        offset,
        Some(offset.saturating_add(range_len)),
    )?;
    let content_len = validated.content_len;
    shared.set_content_len(response.generation(), content_len);
    if validated.eof {
        return Ok(HttpDownloadOutcome::Eof);
    }
    let response_end_exclusive = validated.end;

    let mut chunk = vec![0; shared.chunk_size()];
    loop {
        if shared.should_stop() {
            return Ok(HttpDownloadOutcome::Stopped);
        }
        let Some(request_remaining) = side_request_remaining_bytes(request, offset, content_len)
        else {
            return Ok(HttpDownloadOutcome::Eof);
        };
        if response_end_exclusive.is_some_and(|end| offset >= end) {
            return Ok(HttpDownloadOutcome::Restart(offset));
        }
        let response_remaining = response_end_exclusive
            .map(|end| end.saturating_sub(offset))
            .unwrap_or(u64::MAX);
        let read_capacity = chunk
            .len()
            .min(usize::try_from(request_remaining.min(response_remaining)).unwrap_or(usize::MAX));
        let read = response.read(offset, &mut chunk[..read_capacity])?;
        if read == 0 {
            if response_end_exclusive.is_some_and(|end| offset < end) {
                return Err(HttpDownloadError::new(
                    offset,
                    "HTTP 视频缓存辅助响应在声明的 range 结束前提前关闭".into(),
                    true,
                ));
            }
            return Ok(HttpDownloadOutcome::Eof);
        }
        match shared.append_side_download_or_stop(request, offset, &chunk[..read]) {
            CacheAppendResult::Appended => {
                offset = offset.saturating_add(read as u64);
                if side_request_remaining_bytes(request, offset, content_len).is_none() {
                    return Ok(HttpDownloadOutcome::Eof);
                }
            }
            CacheAppendResult::Restart(next_offset) => {
                return Ok(HttpDownloadOutcome::Restart(next_offset));
            }
            CacheAppendResult::Stopped => return Ok(HttpDownloadOutcome::Stopped),
        }
    }
}

struct ValidatedHttpResponse {
    content_len: Option<u64>,
    end: Option<u64>,
    eof: bool,
}

fn validate_http_response(
    response: &reqwest::Response,
    offset: u64,
    requested_end: Option<u64>,
) -> Result<ValidatedHttpResponse, HttpDownloadError> {
    let status = response.status();
    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        let total = unsatisfied_content_range_len(response.headers()).ok_or_else(|| {
            HttpDownloadError::new(offset, "HTTP 416 响应缺少有效文件长度".into(), false)
        })?;
        if offset < total {
            return Err(HttpDownloadError::new(
                offset,
                "HTTP 416 与请求偏移及文件长度不一致".into(),
                true,
            ));
        }
        return Ok(ValidatedHttpResponse {
            content_len: Some(total),
            end: Some(total),
            eof: true,
        });
    }
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let range = content_range_from_headers(response.headers()).ok_or_else(|| {
            HttpDownloadError::new(
                offset,
                "HTTP Range 响应缺少有效 Content-Range".into(),
                false,
            )
        })?;
        let end = range.end + 1;
        if range.start != offset || requested_end.is_some_and(|requested| end > requested) {
            return Err(HttpDownloadError::new(
                offset,
                "HTTP Range 响应范围与请求不匹配".into(),
                false,
            ));
        }
        if response
            .content_length()
            .is_some_and(|len| len != end - offset)
        {
            return Err(HttpDownloadError::new(
                offset,
                "HTTP Content-Length 与 Content-Range 不一致".into(),
                false,
            ));
        }
        return Ok(ValidatedHttpResponse {
            content_len: range.total,
            end: Some(end),
            eof: false,
        });
    }
    if status == reqwest::StatusCode::OK && offset == 0 {
        return Ok(ValidatedHttpResponse {
            content_len: content_len_from_response(response, offset),
            end: response.content_length(),
            eof: false,
        });
    }
    Err(HttpDownloadError::new(
        offset,
        format!("HTTP Range 请求失败：服务器返回 {status}"),
        http_cache_status_should_retry(status),
    ))
}

fn side_request_remaining_bytes(
    request: SideDownloadRequest,
    offset: u64,
    content_len: Option<u64>,
) -> Option<u64> {
    let request_end = request.end_offset;
    let request_end = content_len.map_or(request_end, |content_len| request_end.min(content_len));
    (offset < request_end).then(|| request_end - offset)
}

fn http_cache_request_should_retry(error: &reqwest::Error) -> bool {
    // Response::chunk() wraps body I/O failures as Decode, including an idle
    // connection closing during a long playback pause. This downloader reads
    // raw range bytes, so these errors must also resume at the last appended
    // offset through the bounded retry loop.
    error.is_timeout()
        || error.is_connect()
        || error.is_body()
        || error.is_decode()
        || transient_error_chain(error)
}

fn http_cache_status_should_retry(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::TOO_MANY_REQUESTS
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    )
}

fn transient_error_chain(error: &(dyn StdError + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if transient_http_error_message(&error.to_string()) {
            return true;
        }
        current = error.source();
    }
    false
}

fn transient_http_error_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("incomplete")
        || message.contains("connection reset")
        || message.contains("connection closed")
        || message.contains("connection aborted")
        || message.contains("broken pipe")
        || message.contains("unexpected eof")
        || message.contains("end of file")
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{Shutdown, TcpListener},
        thread,
        time::Duration,
    };

    use super::super::super::{
        HTTP_CACHE_RANGE_REQUEST_BYTES, HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES,
    };
    use super::super::cache::{HttpCacheRangeKind, SideDownloadRequest};
    use super::super::{HttpRingCache, HttpRingCacheState};
    use super::{
        HTTP_CACHE_MAX_RETRIES, HttpClient, HttpDownloadError, HttpDownloadOutcome, HttpRetryState,
        http_cache_status_should_retry, side_request_remaining_bytes, transient_http_error_message,
    };

    fn download_http_cache_range(
        client: &HttpClient,
        url: &str,
        headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
        shared: std::sync::Arc<super::HttpRingCacheShared>,
        offset: u64,
    ) -> Result<HttpDownloadOutcome, HttpDownloadError> {
        let range = shared
            .begin_download_at(offset)
            .ok_or_else(|| HttpDownloadError::cancelled(offset))?;
        super::download_playback_range(client, url, headers, shared, range, false)
    }

    fn serve_response(response: String) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/video", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
        });
        (url, server)
    }

    #[test]
    fn permanent_tail_probe_failure_unblocks_avio_and_does_not_requeue() {
        use super::super::cache::CacheReadResult;
        use std::sync::mpsc;

        let (url, server) = serve_response(
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        );
        let cache = test_download_cache(1_000_000);
        cache.note_reader_offset(900_000, HttpCacheRangeKind::TailMetadataProbe);
        let reading = cache.clone();
        let (result_tx, result_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let result = reading.read_at_for_test(900_000, &mut [0; 1]);
            result_tx.send(result).unwrap();
        });
        let shared = cache.shared_for_download_test();
        let worker =
            thread::spawn(move || super::http_ring_cache_side_download_loop(shared, url, vec![]));
        let result = result_rx.recv_timeout(Duration::from_secs(2));
        // Repeat the same read before shutdown: the recorded terminal error
        // must be returned immediately, without starting a fresh retry budget.
        if result.is_ok() {
            assert!(matches!(
                cache.read_at_for_test(900_001, &mut [0; 1]),
                CacheReadResult::Error(_)
            ));
            assert!(cache.side_download_requests_for_test().is_empty());
            assert!(matches!(
                cache.read_at_for_test(0, &mut [0; 1]),
                CacheReadResult::Data(1)
            ));
        }
        cache.shutdown();
        reader.join().unwrap();
        worker.join().unwrap();
        server.join().unwrap();
        assert!(matches!(result.unwrap(), CacheReadResult::Error(_)));
    }

    #[test]
    fn range_416_is_eof_only_when_its_length_proves_the_requested_offset_is_at_eof() {
        for (header, valid) in [
            ("Content-Range: bytes */100\r\n", true),
            ("Content-Range: bytes */1000\r\n", false),
            ("", false),
        ] {
            let (url, server) = serve_response(format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\n{header}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ));
            let cache = HttpRingCache::from_state_for_test(
                HttpRingCacheState::new(100).with_content_len_hint(Some(1000)),
            );
            let client = HttpClient::new().unwrap();
            let result = download_http_cache_range(
                &client,
                &url,
                &[],
                cache.shared_for_download_test(),
                100,
            );
            if valid {
                assert!(matches!(result, Ok(HttpDownloadOutcome::Eof)));
                assert_eq!(cache.content_len(None), Some(100));
            } else {
                assert!(result.is_err());
                assert_eq!(cache.content_len(None), Some(1000));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn side_download_continues_a_short_valid_206_without_retrying_it_as_a_failure() {
        let (url, server) = spawn_partial_content_server(500, 256, 256, 1_000_000);
        let mut state = HttpRingCacheState::new_with_cache_capacity(1_000, 4_096)
            .with_content_len_hint(Some(1_000_000));
        assert!(state.append_at(1_000, &[1; 1_024]));
        let cache = HttpRingCache::from_state_for_test(state);
        let shared = cache.shared_for_download_test();
        // Exercise the same queue admission used by the side worker.
        cache.note_reader_offset(500, HttpCacheRangeKind::TailMetadataProbe);
        let reading = cache.clone();
        let reader = thread::spawn(move || reading.read_at_for_test(500, &mut [0; 1]));
        let queued = shared.wait_for_side_download_request().unwrap();
        assert_eq!(queued.offset, 500);
        let client = HttpClient::new().unwrap();
        let outcome =
            super::download_http_side_cache_range(&client, &url, &[], shared, queued, 500).unwrap();
        assert!(matches!(outcome, HttpDownloadOutcome::Restart(756)));
        assert!(cache.has_cached_byte_at(755));
        assert!(matches!(
            reader.join().unwrap(),
            super::super::cache::CacheReadResult::Data(1)
        ));
        server.join().unwrap();
    }

    #[test]
    fn a_short_forward_seek_consumes_the_rest_of_the_same_http_response() {
        use std::{sync::mpsc, time::Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/video", listener.local_addr().unwrap());
        let (resume_tx, resume_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 131072\r\nContent-Range: bytes 0-131071/1000000\r\nConnection: close\r\n\r\n").unwrap();
            stream.write_all(&[0x5a; 4096]).unwrap();
            resume_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            stream.write_all(&vec![0x5a; 131072 - 4096]).unwrap();
        });
        let cache = HttpRingCache::from_state_for_test(
            HttpRingCacheState::new(0).with_content_len_hint(Some(1_000_000)),
        );
        let downloading = cache.clone();
        let worker = thread::spawn(move || {
            let client = HttpClient::new().unwrap();
            download_http_cache_range(
                &client,
                &url,
                &[],
                downloading.shared_for_download_test(),
                0,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while cache.next_offset_for_test() < 4096 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(cache.next_offset_for_test(), 4096);
        let generation = cache.shared_for_download_test().download_generation();
        cache.note_reader_offset(8192, HttpCacheRangeKind::Playback);
        resume_tx.send(()).unwrap();
        assert!(matches!(
            worker.join().unwrap().unwrap(),
            HttpDownloadOutcome::Restart(131072)
        ));
        assert_eq!(
            cache.shared_for_download_test().download_generation(),
            generation
        );
        let mut bytes = [0; 1];
        assert!(matches!(
            cache.read_cached_at(8192, &mut bytes),
            super::super::cache::CacheReadResult::Data(1)
        ));
        assert_eq!(bytes, [0x5a]);
        server.join().unwrap();
    }

    #[test]
    fn obsolete_requests_cancel_while_waiting_for_headers_or_body() {
        use std::sync::mpsc;
        for send_headers in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/video", listener.local_addr().unwrap());
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if send_headers {
                    stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1000000\r\nContent-Range: bytes 0-999999/1000000\r\n\r\n").unwrap();
                }
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            });
            let cache = HttpRingCache::from_state_for_test(
                HttpRingCacheState::new(0).with_content_len_hint(Some(1_000_000)),
            );
            let downloading = cache.clone();
            let (result_tx, result_rx) = mpsc::channel();
            let (body_read_tx, body_read_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let mut client = HttpClient::new().unwrap();
                client.body_read_started = Some(body_read_tx);
                let result = download_http_cache_range(
                    &client,
                    &url,
                    &[],
                    downloading.shared_for_download_test(),
                    0,
                );
                result_tx.send(result).unwrap();
            });
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            if send_headers {
                // Sending headers does not prove the client reached body I/O.
                // Wait past the capacity/restart check so this case exercises
                // cancellation of the body read, not the ordinary restart path.
                body_read_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            cache.note_reader_offset(500_000, HttpCacheRangeKind::Playback);
            let result = result_rx.recv_timeout(Duration::from_secs(1));
            release_tx.send(()).unwrap();
            worker.join().unwrap();
            server.join().unwrap();
            assert!(
                result.unwrap().unwrap_err().kind == super::HttpFailure::Cancelled,
                "headers={send_headers}"
            );
            assert_eq!(
                cache.shared_for_download_test().take_restart_offset(),
                Some(500_000)
            );
            assert!(!cache.has_cached_byte_at(500_000));
        }
    }

    #[test]
    fn low_forward_cache_cancels_background_side_headers_and_body_without_a_seek() {
        use std::sync::mpsc;

        for send_headers in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/video", listener.local_addr().unwrap());
            let (ready_tx, ready_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                if send_headers {
                    stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 8192\r\nContent-Range: bytes 500000-508191/1000000\r\n\r\n").unwrap();
                }
                ready_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            });
            let mut state = HttpRingCacheState::new_with_cache_capacity(0, 64 * 1024)
                .with_content_len_hint(Some(1_000_000));
            assert!(state.append_at(0, &[1; 16 * 1024]));
            let cache = HttpRingCache::from_state_for_test(state);
            cache.note_reader_offset(500_000, HttpCacheRangeKind::TailMetadataProbe);
            let _ = cache.read_cached_at(500_000, &mut [0; 1]);
            let shared = cache.shared_for_download_test();
            let request = shared.wait_for_side_download_request().unwrap();
            let generation = shared.download_generation();
            let downloading = cache.clone();
            let (result_tx, result_rx) = mpsc::channel();
            let worker = thread::spawn(move || {
                let client = HttpClient::new().unwrap();
                result_tx
                    .send(super::download_http_side_cache_range(
                        &client,
                        &url,
                        &[],
                        downloading.shared_for_download_test(),
                        request,
                        request.offset,
                    ))
                    .unwrap();
            });
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            cache.note_reader_offset(16 * 1024 - 1, HttpCacheRangeKind::Playback);
            assert_eq!(shared.download_generation(), generation);
            let result = result_rx.recv_timeout(Duration::from_secs(1));
            cache.shutdown();
            release_tx.send(()).unwrap();
            worker.join().unwrap();
            server.join().unwrap();
            assert_eq!(
                result.unwrap().unwrap_err().kind,
                super::HttpFailure::Cancelled
            );
        }
    }

    #[test]
    fn shutting_down_cancels_a_pending_body_read_without_waiting_for_network_timeout() {
        use std::sync::mpsc;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/video", listener.local_addr().unwrap());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Wait for the request before sending a response. An unsolicited
            // response can fail HTTP request dispatch before shutdown is tested.
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            stream.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1000\r\nContent-Range: bytes 0-999/1000\r\n\r\n").unwrap();
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        });
        let cache = HttpRingCache::from_state_for_test(
            HttpRingCacheState::new(0).with_content_len_hint(Some(1000)),
        );
        let downloading = cache.clone();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let client = HttpClient::new().unwrap();
            result_tx
                .send(download_http_cache_range(
                    &client,
                    &url,
                    &[],
                    downloading.shared_for_download_test(),
                    0,
                ))
                .unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cache.shutdown();
        let result = result_rx.recv_timeout(Duration::from_secs(1));
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        server.join().unwrap();
        let result = result.unwrap();
        assert!(
            matches!(
                result,
                Ok(HttpDownloadOutcome::Stopped)
                    | Err(super::HttpDownloadError {
                        kind: super::HttpFailure::Cancelled,
                        ..
                    })
            ),
            "unexpected shutdown result: {result:?}"
        );
    }

    fn spawn_partial_content_server(
        response_start: u64,
        response_range_len: u64,
        body_len: u64,
        total_len: u64,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("test HTTP listener binds");
        let address = listener.local_addr().expect("test HTTP address resolves");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("test HTTP request connects");
            let mut reader =
                BufReader::new(stream.try_clone().expect("test HTTP request stream clones"));
            let mut request = String::new();
            loop {
                let mut line = String::new();
                let read = reader
                    .read_line(&mut line)
                    .expect("test HTTP request header reads");
                if read == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }

            let response_end = response_start
                .saturating_add(response_range_len)
                .saturating_sub(1);
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {response_range_len}\r\nContent-Range: bytes {response_start}-{response_end}/{total_len}\r\nConnection: close\r\n\r\n"
            )
            .expect("test HTTP response header writes");
            let chunk = [0x5a; 64 * 1024];
            let mut remaining = body_len;
            while remaining > 0 {
                let write_len = usize::try_from(remaining)
                    .unwrap_or(usize::MAX)
                    .min(chunk.len());
                stream
                    .write_all(&chunk[..write_len])
                    .expect("test HTTP response body writes");
                remaining = remaining.saturating_sub(write_len as u64);
            }
            stream.flush().expect("test HTTP response flushes");
            stream
                .shutdown(Shutdown::Write)
                .expect("test HTTP response closes");
            request
        });
        (format!("http://{address}/video"), handle)
    }

    fn test_download_cache(total_len: u64) -> HttpRingCache {
        let mut state = HttpRingCacheState::new(0).with_content_len_hint(Some(total_len));
        assert!(state.append_at(0, &[0x5a]));
        HttpRingCache::from_state_for_test(state)
    }

    #[test]
    fn continuous_active_request_bootstraps_unknown_length_with_bounded_range() {
        let range_len = HTTP_CACHE_SMALL_RANGE_REQUEST_BYTES;
        let total_len = HTTP_CACHE_RANGE_REQUEST_BYTES * 4;
        let (url, server) = spawn_partial_content_server(0, range_len, range_len, total_len);
        let cache = HttpRingCache::from_state_for_test(HttpRingCacheState::new(0));
        let client = HttpClient::new().expect("test HTTP client builds");

        let outcome =
            download_http_cache_range(&client, &url, &[], cache.shared_for_download_test(), 0)
                .expect("the bounded bootstrap discovers the content length");

        assert!(matches!(outcome, HttpDownloadOutcome::Restart(offset) if offset == range_len));
        assert_eq!(cache.content_len(None), Some(total_len));
        let request = server.join().expect("test HTTP server joins");
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("range: bytes=0-{}\r\n", range_len - 1))
        );
        assert!(!request.to_ascii_lowercase().contains("range: bytes=0-\r\n"));
    }

    #[test]
    fn continuous_active_request_uses_explicit_end_and_accepts_bounded_response() {
        let range_len = HTTP_CACHE_RANGE_REQUEST_BYTES;
        let total_len = range_len * 4;
        let range_start = 1;
        let (url, server) =
            spawn_partial_content_server(range_start, range_len, range_len, total_len);
        let cache = test_download_cache(total_len);
        let client = HttpClient::new().expect("test HTTP client builds");

        let outcome = download_http_cache_range(
            &client,
            &url,
            &[],
            cache.shared_for_download_test(),
            range_start,
        )
        .expect("an exact 206 subrange is not a transient failure");

        let range_end = range_start + range_len;
        assert!(matches!(outcome, HttpDownloadOutcome::Restart(offset) if offset == range_end));
        assert_eq!(cache.next_offset_for_test(), range_end);
        let request = server.join().expect("test HTTP server joins");
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={range_start}-{}\r\n", total_len - 1))
        );
    }

    #[test]
    fn cached_backward_seek_resumes_one_continuous_response_after_the_retained_prefix() {
        use super::super::cache::CacheAppendPermit;

        let seek_offset = 100;
        let prefix_end = seek_offset + 64 * 1024;
        let total_len = prefix_end + 64 * 1024;
        let (url, server) = spawn_partial_content_server(
            prefix_end,
            total_len - prefix_end,
            total_len - prefix_end,
            total_len,
        );
        let mut state =
            HttpRingCacheState::new(total_len - 1).with_content_len_hint(Some(total_len));
        assert!(state.append_at(total_len - 1, &[0x5a]));
        assert!(state.append_retained_at(
            seek_offset,
            &vec![0x5a; 64 * 1024],
            HttpCacheRangeKind::Playback,
        ));
        let cache = HttpRingCache::from_state_for_test(state);
        let shared = cache.shared_for_download_test();

        cache.note_reader_offset(seek_offset, HttpCacheRangeKind::Playback);
        assert_eq!(shared.take_restart_offset(), Some(seek_offset));
        assert!(matches!(
            shared.wait_for_append_capacity(seek_offset),
            CacheAppendPermit::Restart(offset) if offset == prefix_end
        ));
        assert!(matches!(
            shared.wait_for_append_capacity(prefix_end),
            CacheAppendPermit::Ready(_)
        ));
        let client = HttpClient::new().expect("test HTTP client builds");
        let outcome = download_http_cache_range(&client, &url, &[], shared, prefix_end)
            .expect("cached playback seek starts one continuous response after the prefix");

        assert!(matches!(outcome, HttpDownloadOutcome::Restart(offset) if offset == total_len));
        let mut bytes = vec![0; (total_len - seek_offset) as usize];
        assert!(matches!(
            cache.read_cached_at(seek_offset, &mut bytes),
            super::super::cache::CacheReadResult::Data(read) if read == bytes.len()
        ));
        assert!(bytes.iter().all(|byte| *byte == 0x5a));
        let request = server.join().expect("test HTTP server joins");
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={prefix_end}-{}\r\n", total_len - 1))
        );
    }

    #[test]
    fn consuming_retained_forward_bytes_keeps_one_continuous_http_response() {
        let range_start = 1;
        let range_len = 1024 * 1024;
        let total_len = range_start + range_len;
        let (url, server) =
            spawn_partial_content_server(range_start, range_len, range_len, total_len);
        let mut state = HttpRingCacheState::new(0).with_content_len_hint(Some(total_len));
        assert!(state.append_at(0, &[0x5a]));
        assert!(state.append_retained_at(
            range_start,
            &vec![0x5a; 219_585],
            HttpCacheRangeKind::Playback,
        ));
        let cache = HttpRingCache::from_state_for_test(state);
        let shared = cache.shared_for_download_test();
        let generation = shared.download_generation();
        // Reproduce 47:48: ordinary reading of retained bytes moves AVIO
        // 114,688 bytes ahead of the main cursor without an explicit seek.
        let mut cached = vec![0; 114_688];
        assert!(matches!(
            cache.read_at_for_test(range_start, &mut cached),
            super::super::cache::CacheReadResult::Data(114_688)
        ));
        assert!(cached.iter().all(|byte| *byte == 0x5a));
        assert_eq!(cache.reader_offset_for_test(), range_start + 114_688);
        let downloading = cache.clone();
        let worker = thread::spawn(move || {
            let client = HttpClient::new().unwrap();
            download_http_cache_range(&client, &url, &[], shared, range_start)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && std::time::Instant::now() < deadline {
            thread::yield_now();
        }
        if !worker.is_finished() {
            downloading.shutdown();
        }
        let outcome = worker
            .join()
            .unwrap()
            .expect("continuous response finishes");

        assert!(matches!(outcome, HttpDownloadOutcome::Restart(offset) if offset == total_len));
        assert_eq!(cache.next_offset_for_test(), total_len);
        assert_eq!(
            cache.shared_for_download_test().download_generation(),
            generation
        );
        assert!(!cache.has_restart_request_for_test());
        assert!(cache.side_download_requests_for_test().is_empty());
        let request = server.join().unwrap().to_ascii_lowercase();
        assert!(request.contains(&format!("range: bytes={range_start}-{}\r\n", total_len - 1)));
    }

    #[test]
    fn continuous_response_survives_overlap_with_small_retained_seek_range() {
        let range_start = 1;
        let range_len = 1024 * 1024;
        let total_len = range_start + range_len;
        let (url, server) =
            spawn_partial_content_server(range_start, range_len, range_len, total_len);
        let mut state = HttpRingCacheState::new(0).with_content_len_hint(Some(total_len));
        assert!(state.append_at(0, &[0x5a]));
        // The 51:18 seek regression spliced a 219,585-byte retained suffix,
        // abandoned the live response, and waited for another Range request.
        assert!(state.append_retained_at(
            range_start,
            &vec![0x5a; 219_585],
            HttpCacheRangeKind::Playback,
        ));
        let cache = HttpRingCache::from_state_for_test(state);
        let shared = cache.shared_for_download_test();
        let generation = shared.download_generation();
        let client = HttpClient::new().expect("test HTTP client builds");

        let outcome = download_http_cache_range(&client, &url, &[], shared, range_start)
            .expect("retained seek bytes do not interrupt a continuous response");

        assert!(matches!(outcome, HttpDownloadOutcome::Restart(offset) if offset == total_len));
        assert_eq!(cache.next_offset_for_test(), total_len);
        assert_eq!(
            cache.shared_for_download_test().download_generation(),
            generation
        );
        let mut output = vec![0; usize::try_from(total_len).unwrap()];
        assert!(matches!(
            cache.read_cached_at(0, &mut output),
            super::super::cache::CacheReadResult::Data(read) if read == output.len()
        ));
        assert!(output.iter().all(|byte| *byte == 0x5a));
        let request = server.join().expect("test HTTP server joins");
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={range_start}-{}\r\n", total_len - 1))
        );
    }

    #[test]
    fn active_range_waits_at_demux_limit_without_new_range_seam() {
        let range_start = 1;
        let range_len = 256 * 1024;
        let total_len = 1024 * 1024;
        let (url, server) =
            spawn_partial_content_server(range_start, range_len, range_len, total_len);
        let cache = test_download_cache(total_len);
        assert!(cache.update_demux_high_water_prefetch_paused(100, 100, true, false));
        let resume_cache = cache.clone();
        let resume = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            assert!(resume_cache.update_demux_high_water_prefetch_paused(99, 100, false, false));
        });
        let client = HttpClient::new().expect("test HTTP client builds");

        let outcome = download_http_cache_range(
            &client,
            &url,
            &[],
            cache.shared_for_download_test(),
            range_start,
        )
        .expect("a temporary demux limit preserves the active response");

        let range_end = range_start + range_len;
        assert!(matches!(outcome, HttpDownloadOutcome::Restart(offset) if offset == range_end));
        assert_eq!(cache.next_offset_for_test(), range_end);
        resume.join().expect("backpressure resume joins");
        let request = server.join().expect("test HTTP server joins");
        assert!(
            request
                .to_ascii_lowercase()
                .contains(&format!("range: bytes={range_start}-{}\r\n", total_len - 1))
        );
        assert_eq!(
            request
                .lines()
                .filter(|line| line.to_ascii_lowercase().starts_with("range:"))
                .count(),
            1
        );
    }

    #[test]
    fn truncated_sixteen_mib_partial_response_enters_bounded_retry() {
        let range_len = HTTP_CACHE_RANGE_REQUEST_BYTES;
        let total_len = range_len * 4;
        let range_start = 1;
        let truncated_len = range_len - 1024;
        let (url, server) =
            spawn_partial_content_server(range_start, range_len, truncated_len, total_len);
        let cache = test_download_cache(total_len);
        let client = HttpClient::new().expect("test HTTP client builds");

        let error = download_http_cache_range(
            &client,
            &url,
            &[],
            cache.shared_for_download_test(),
            range_start,
        )
        .expect_err("a truncated 206 subrange is retryable");

        assert!(error.retryable(), "error={error:?}");
        assert!(error.offset < range_start + range_len);
        assert!(error.offset > range_start);
        let mut retry = HttpRetryState::default();
        let (attempt, delay) = retry
            .next_delay(0, &error)
            .expect("the truncated response receives a bounded retry");
        assert_eq!(attempt, 1);
        assert_eq!(delay, Duration::from_millis(200));
        for _ in 1..HTTP_CACHE_MAX_RETRIES {
            assert!(retry.next_delay(0, &error).is_some());
        }
        assert!(retry.next_delay(0, &error).is_none());
        server.join().expect("test HTTP server joins");
    }

    #[test]
    fn http_cache_retries_transient_gateway_statuses() {
        for status in [
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            reqwest::StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(http_cache_status_should_retry(status), "status={status}");
        }
    }

    #[test]
    fn http_cache_does_not_retry_permanent_client_statuses() {
        for status in [
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
        ] {
            assert!(!http_cache_status_should_retry(status), "status={status}");
        }
    }

    #[test]
    fn http_cache_retry_backoff_is_bounded_and_resets_for_new_offset() {
        let mut state = HttpRetryState::default();
        let mut error = super::HttpDownloadError::new(100, String::new(), true);
        let delays = (0..HTTP_CACHE_MAX_RETRIES)
            .map(|_| {
                state
                    .next_delay(1, &error)
                    .expect("retry remains")
                    .1
                    .as_millis()
            })
            .collect::<Vec<_>>();

        assert_eq!(delays, vec![200, 400, 800, 1_600, 2_000]);
        assert!(state.next_delay(1, &error).is_none());
        error.offset = 200;
        assert_eq!(
            state
                .next_delay(1, &error)
                .expect("new offset resets retries")
                .1,
            std::time::Duration::from_millis(200)
        );
    }

    #[test]
    fn bounded_seek_shares_the_retry_limit_only_at_the_same_generation_and_offset() {
        let mut state = HttpRetryState::default();
        let mut error = super::HttpDownloadError::new(100, String::new(), true);
        assert_eq!(state.next_delay(1, &error).unwrap().0, 1);
        assert!(!state.use_bounded_range(1, 100));
        error.kind = super::HttpFailure::SeekFirstByteTimeout;
        assert_eq!(state.next_delay(1, &error).unwrap().0, 2);
        error.kind = super::HttpFailure::Transient;
        for attempt in 3..=HTTP_CACHE_MAX_RETRIES {
            assert_eq!(state.next_delay(1, &error).unwrap().0, attempt);
            assert!(state.use_bounded_range(1, 100));
        }
        assert!(state.next_delay(1, &error).is_none());
        assert!(!state.use_bounded_range(1, 101));
        assert!(!state.use_bounded_range(2, 100));
        assert_eq!(state.next_delay(2, &error).unwrap().0, 1);
        assert!(!state.use_bounded_range(2, 100));
    }

    #[test]
    fn side_request_remaining_bytes_stops_at_side_range_boundary() {
        let request = SideDownloadRequest {
            id: 1,
            generation: 0,
            offset: 500,
            end_offset: 628,
            range_kind: HttpCacheRangeKind::Playback,
            deadline: std::time::Instant::now() + Duration::from_secs(30),
        };

        assert_eq!(side_request_remaining_bytes(request, 500, None), Some(128));
        assert_eq!(side_request_remaining_bytes(request, 627, None), Some(1));
        assert_eq!(side_request_remaining_bytes(request, 628, None), None);
        assert_eq!(side_request_remaining_bytes(request, 629, None), None);
        assert_eq!(side_request_remaining_bytes(request, 600, Some(550)), None);
        assert_eq!(
            side_request_remaining_bytes(request, 500, Some(550)),
            Some(50)
        );
        assert_eq!(side_request_remaining_bytes(request, 550, Some(550)), None);
    }

    #[test]
    fn transient_http_error_message_matches_incomplete_body() {
        assert!(transient_http_error_message(
            "error reading a body from connection: IncompleteMessage"
        ));
        assert!(transient_http_error_message("connection reset by peer"));
        assert!(!transient_http_error_message(
            "HTTP 视频缓存 Range 响应偏移不匹配"
        ));
    }
}
