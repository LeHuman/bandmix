use std::future::Future;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::bail;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::{Stream, StreamExt};
use rand::RngExt;
use stream_download::http::{
    format_range_header_bytes, Client as StreamHttpClient, ClientResponse, ResponseHeaders,
    RANGE_HEADER_KEY,
};
use stream_download::source::DecodeError;
use tracing::{debug, error, warn};
use url::Url;
use wreq::cookie::Jar;
use wreq::header::{HeaderMap, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RETRY_AFTER};
use wreq::{Client, StatusCode};
use wreq_util::{Emulation, Platform, Profile};

use crate::settings::{
    HTTP_MAX_RETRIES_DEFAULT, HTTP_MAX_RETRIES_MAX, HTTP_TIMEOUT_SECS_DEFAULT,
    HTTP_TIMEOUT_SECS_MAX, HTTP_TIMEOUT_SECS_MIN,
};

static DEFAULT_TIMEOUT_MS: AtomicU64 = AtomicU64::new(HTTP_TIMEOUT_SECS_DEFAULT * 1000);
static DEFAULT_MAX_RETRIES: AtomicU32 = AtomicU32::new(HTTP_MAX_RETRIES_DEFAULT);

static SESSION_EMULATION: OnceLock<Emulation> = OnceLock::new();
static SHARED_COOKIE_JAR: LazyLock<Arc<Jar>> = LazyLock::new(|| Arc::new(Jar::default()));
static SHARED_STREAM_CLIENT: LazyLock<WreqStreamClient> = LazyLock::new(build_stream_client_inner);

/// Shared pacer and gate-cooldown state across Bandcamp API + album page
/// scraping so concurrent workers maintain >=900 ms spacing and all pause when
/// any request hits a 429/403/503 gate.
static BANDCAMP_NEXT_SLOT: Mutex<Option<Instant>> = Mutex::new(None);
static BANDCAMP_GATE_COOLDOWN: Mutex<Option<Instant>> = Mutex::new(None);

const BANDCAMP_MIN_SPACING: Duration = Duration::from_millis(900);
const GATE_FORBIDDEN_COOLDOWN: Duration = Duration::from_secs(30);
const RETRY_AFTER_MIN_SECS: u64 = 1;
const RETRY_AFTER_MAX_SECS: u64 = 120;
const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

pub fn configure_defaults(timeout: Duration, max_retries: u32) {
    let min_ms = HTTP_TIMEOUT_SECS_MIN * 1000;
    let max_ms = HTTP_TIMEOUT_SECS_MAX * 1000;
    let timeout_ms = (timeout.as_millis().min(u128::from(u64::MAX)) as u64).clamp(min_ms, max_ms);
    DEFAULT_TIMEOUT_MS.store(timeout_ms, Ordering::Relaxed);
    DEFAULT_MAX_RETRIES.store(max_retries.min(HTTP_MAX_RETRIES_MAX), Ordering::Relaxed);
}

pub fn default_timeout() -> Duration {
    Duration::from_millis(DEFAULT_TIMEOUT_MS.load(Ordering::Relaxed))
}

pub fn default_max_retries() -> u32 {
    DEFAULT_MAX_RETRIES.load(Ordering::Relaxed)
}

fn select_desktop_emulation() -> Emulation {
    struct Class {
        platforms: &'static [Platform],
        profiles: &'static [Profile],
    }

    const DESKTOP_CLASSES: &[Class] = &[
        Class {
            platforms: &[Platform::Windows, Platform::MacOS, Platform::Linux],
            profiles: &[
                Profile::Chrome149,
                Profile::Chrome148,
                Profile::Chrome147,
                Profile::Chrome146,
            ],
        },
        Class {
            platforms: &[Platform::Windows, Platform::MacOS],
            profiles: &[Profile::Edge148, Profile::Edge147, Profile::Edge146],
        },
        Class {
            platforms: &[Platform::Windows, Platform::MacOS, Platform::Linux],
            profiles: &[
                Profile::Firefox151,
                Profile::Firefox150,
                Profile::Firefox149,
                Profile::Firefox148,
            ],
        },
        Class {
            platforms: &[Platform::MacOS],
            profiles: &[
                Profile::Safari26_4,
                Profile::Safari26_3,
                Profile::Safari26_2,
            ],
        },
    ];

    let mut rng = rand::rng();
    let class = &DESKTOP_CLASSES[rng.random_range(0..DESKTOP_CLASSES.len())];
    let profile = class.profiles[rng.random_range(0..class.profiles.len())];
    let platform = class.platforms[rng.random_range(0..class.platforms.len())];
    Emulation::builder()
        .profile(profile)
        .platform(platform)
        .build()
}

/// Consistent per-process desktop browser TLS/HTTP2/header profile so Bandcamp
/// does not see one IP morphing between mobile and desktop browsers.
pub fn session_emulation() -> Emulation {
    SESSION_EMULATION
        .get_or_init(select_desktop_emulation)
        .clone()
}

pub fn shared_cookie_jar() -> Arc<Jar> {
    Arc::clone(&SHARED_COOKIE_JAR)
}

pub(crate) fn run_blocking_http<F, T>(future: F) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>> + Send,
    T: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(future)
                })
                .join()
                .map_err(|_| anyhow::anyhow!("blocking HTTP helper thread panicked"))?
        })
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(future)
    }
}

pub fn is_gate_error_message(message: &str) -> bool {
    message.contains("HTTP 429")
        || message.contains("HTTP 403")
        || message.contains("HTTP 503")
        || message.contains("Too Many Requests")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryDecision {
    Success,
    Retry(Duration),
    FatalGate,
    Fatal,
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(
            secs.clamp(RETRY_AFTER_MIN_SECS, RETRY_AFTER_MAX_SECS),
        ));
    }
    let dt = DateTime::parse_from_rfc2822(raw).ok()?;
    let delta = dt.with_timezone(&Utc).signed_duration_since(Utc::now());
    let secs = delta.num_seconds().max(0) as u64;
    Some(Duration::from_secs(
        secs.clamp(RETRY_AFTER_MIN_SECS, RETRY_AFTER_MAX_SECS),
    ))
}

fn bounded_backoff(attempt: u32) -> Duration {
    let shift = attempt.min(6);
    let base_ms = BACKOFF_MIN
        .as_millis()
        .saturating_mul(1u128 << shift)
        .min(BACKOFF_MAX.as_millis()) as u64;
    let jitter_max = (base_ms / 4).max(1);
    let jitter = rand::rng().random_range(0..=jitter_max);
    Duration::from_millis(base_ms.saturating_add(jitter)).min(BACKOFF_MAX)
}

fn classify_status(status: StatusCode, headers: &HeaderMap, attempt: u32) -> RetryDecision {
    if status.is_success() {
        return RetryDecision::Success;
    }
    if status == StatusCode::FORBIDDEN {
        return RetryDecision::FatalGate;
    }
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        let delay = parse_retry_after(headers).unwrap_or_else(|| bounded_backoff(attempt));
        return RetryDecision::Retry(delay);
    }
    if status == StatusCode::REQUEST_TIMEOUT || status.is_server_error() {
        return RetryDecision::Retry(bounded_backoff(attempt));
    }
    RetryDecision::Fatal
}

fn is_retryable_error(error: &wreq::Error) -> bool {
    error.is_timeout() || error.is_connect() || error.is_connection_reset() || error.is_body()
}

fn reserve_bandcamp_slot(spacing: Duration, jitter_ms: u64) -> Instant {
    let mut next_guard = BANDCAMP_NEXT_SLOT.lock().unwrap();
    let now = Instant::now();
    let cooldown = BANDCAMP_GATE_COOLDOWN
        .lock()
        .unwrap()
        .filter(|&until| until > now);
    let base = next_guard.filter(|&next| next > now).unwrap_or(now);
    let scheduled = cooldown.map_or(base, |c| base.max(c));
    *next_guard = Some(scheduled + spacing + Duration::from_millis(jitter_ms));
    scheduled
}

fn current_gate_cooldown() -> Option<Instant> {
    let now = Instant::now();
    BANDCAMP_GATE_COOLDOWN
        .lock()
        .unwrap()
        .filter(|&until| until > now)
}

fn record_gate_cooldown(duration: Duration) {
    let until = Instant::now() + duration;
    let mut guard = BANDCAMP_GATE_COOLDOWN.lock().unwrap();
    let merged = guard.map_or(until, |existing| existing.max(until));
    *guard = Some(merged);
}

#[derive(Clone)]
pub struct WreqStreamClient(Client);

impl std::fmt::Debug for WreqStreamClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("WreqStreamClient").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct WreqHeaders(HeaderMap);

impl ResponseHeaders for WreqHeaders {
    fn header(&self, name: &str) -> Option<&str> {
        get_header_str(&self.0, name)
    }
}

fn get_header_str<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers.get(key).and_then(|val| {
        val.to_str()
            .inspect_err(|e| warn!("error converting header value: {e:?}"))
            .ok()
    })
}

fn get_header_str_name(headers: &HeaderMap, key: wreq::header::HeaderName) -> Option<&str> {
    headers.get(key).and_then(|val| {
        val.to_str()
            .inspect_err(|e| warn!("error converting header value: {e:?}"))
            .ok()
    })
}

#[derive(Debug, thiserror::Error)]
#[error("HTTP {status}")]
pub struct WreqFetchError {
    status: StatusCode,
    headers: Box<HeaderMap>,
    detail: String,
}

impl WreqFetchError {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }
}

impl DecodeError for WreqFetchError {
    async fn decode_error(self) -> String {
        self.detail
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WreqStreamError {
    #[error("HTTP transport error: {0}")]
    Transport(#[from] wreq::Error),
    #[error("invalid HTTP range response (status {status}): {detail}")]
    InvalidRangeResponse {
        status: StatusCode,
        headers: Box<HeaderMap>,
        detail: String,
    },
}

impl WreqStreamError {
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Transport(err) => err.status(),
            Self::InvalidRangeResponse { status, .. } => Some(*status),
        }
    }

    pub fn headers(&self) -> Option<&HeaderMap> {
        match self {
            Self::Transport(_) => None,
            Self::InvalidRangeResponse { headers, .. } => Some(headers),
        }
    }

    pub fn is_retryable_transport(&self) -> bool {
        match self {
            Self::Transport(err) => {
                err.is_timeout() || err.is_connect() || err.is_connection_reset()
            }
            Self::InvalidRangeResponse { .. } => false,
        }
    }
}

#[derive(Debug)]
pub struct WreqResponse(wreq::Response);

impl ClientResponse for WreqResponse {
    type ResponseError = WreqFetchError;
    type StreamError = wreq::Error;
    type Headers = WreqHeaders;

    fn content_length(&self) -> Option<u64> {
        get_header_str_name(self.0.headers(), CONTENT_LENGTH).and_then(|content_length| {
            content_length
                .parse::<u64>()
                .inspect_err(|e| warn!("invalid content length value: {e:?}"))
                .ok()
        })
    }

    fn content_type(&self) -> Option<&str> {
        get_header_str_name(self.0.headers(), CONTENT_TYPE)
    }

    fn headers(&self) -> Self::Headers {
        WreqHeaders(self.0.headers().clone())
    }

    fn into_result(self) -> Result<Self, Self::ResponseError> {
        let status = self.0.status();
        if status.is_success() {
            Ok(self)
        } else {
            Err(WreqFetchError {
                status,
                headers: Box::new(self.0.headers().clone()),
                detail: format!("HTTP {status}"),
            })
        }
    }

    fn stream(
        self,
    ) -> Box<dyn Stream<Item = Result<Bytes, Self::StreamError>> + Unpin + Send + Sync> {
        Box::new(self.0.bytes_stream())
    }
}

fn validate_range_response(
    status: StatusCode,
    headers: &HeaderMap,
    start: u64,
    end: Option<u64>,
) -> Result<(), WreqStreamError> {
    if !status.is_success() {
        return Ok(());
    }
    let make_err = |detail: String| WreqStreamError::InvalidRangeResponse {
        status,
        headers: Box::new(headers.clone()),
        detail,
    };
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(make_err(format!(
            "expected 206 Partial Content for range starting at {start}, got {status}"
        )));
    }
    let raw = headers
        .get(CONTENT_RANGE)
        .ok_or_else(|| make_err("missing Content-Range header on 206 response".to_string()))?
        .to_str()
        .map_err(|_| make_err("non-ASCII Content-Range header".to_string()))?
        .trim();
    let Some(rest) = raw.get(..6).filter(|u| u.eq_ignore_ascii_case("bytes ")) else {
        return Err(make_err(format!("unsupported Content-Range unit: {raw}")));
    };
    let _ = rest;
    let spec = &raw[6..];
    let (range_part, total_part) = spec
        .split_once('/')
        .ok_or_else(|| make_err(format!("malformed Content-Range header: {raw}")))?;
    let (resp_start_str, resp_end_str) = range_part
        .trim()
        .split_once('-')
        .ok_or_else(|| make_err(format!("malformed Content-Range byte span: {raw}")))?;
    let resp_start = resp_start_str
        .trim()
        .parse::<u64>()
        .map_err(|_| make_err(format!("invalid Content-Range start: {raw}")))?;
    let resp_end = resp_end_str
        .trim()
        .parse::<u64>()
        .map_err(|_| make_err(format!("invalid Content-Range end: {raw}")))?;
    if resp_start != start || resp_end < resp_start {
        return Err(make_err(format!(
            "Content-Range {resp_start}-{resp_end} does not match requested start {start}"
        )));
    }
    if let Some(req_end) = end {
        if resp_end > req_end {
            return Err(make_err(format!(
                "Content-Range end {resp_end} exceeds requested end {req_end}"
            )));
        }
    }
    let total_trimmed = total_part.trim();
    if total_trimmed != "*" {
        let total = total_trimmed
            .parse::<u64>()
            .map_err(|_| make_err(format!("invalid Content-Range total: {raw}")))?;
        if resp_end >= total {
            return Err(make_err(format!(
                "Content-Range end {resp_end} not less than total {total}"
            )));
        }
    }
    Ok(())
}

impl StreamHttpClient for WreqStreamClient {
    type Url = Url;
    type Headers = WreqHeaders;
    type Response = WreqResponse;
    type Error = WreqStreamError;

    fn create() -> Self {
        SHARED_STREAM_CLIENT.clone()
    }

    async fn get(&self, url: &Self::Url) -> Result<Self::Response, Self::Error> {
        let response = self.0.get(url.as_str()).send().await?;
        Ok(WreqResponse(response))
    }

    async fn get_range(
        &self,
        url: &Self::Url,
        start: u64,
        end: Option<u64>,
    ) -> Result<Self::Response, Self::Error> {
        let response = self
            .0
            .get(url.as_str())
            .header(RANGE_HEADER_KEY, format_range_header_bytes(start, end))
            .send()
            .await?;
        validate_range_response(response.status(), response.headers(), start, end)?;
        Ok(WreqResponse(response))
    }
}

fn build_stream_client_inner() -> WreqStreamClient {
    let client = Client::builder()
        .emulation(session_emulation())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(60))
        .cookie_provider(shared_cookie_jar())
        .build()
        .expect("failed to build stream HTTP client");
    WreqStreamClient(client)
}

pub fn build_stream_client() -> WreqStreamClient {
    SHARED_STREAM_CLIENT.clone()
}

pub fn stream_retry_delay(
    status: Option<StatusCode>,
    headers: Option<&HeaderMap>,
    attempt: u32,
    is_retryable_transport: bool,
) -> Option<Duration> {
    if let Some(status) = status {
        match classify_status(status, headers.unwrap_or(&HeaderMap::new()), attempt) {
            RetryDecision::Success => None,
            RetryDecision::Retry(delay) => Some(delay),
            RetryDecision::Fatal | RetryDecision::FatalGate => None,
        }
    } else if is_retryable_transport {
        Some(bounded_backoff(attempt).min(Duration::from_secs(30)))
    } else {
        None
    }
}

pub struct HTTPClient {
    client: Client,
    max_retries: u32,
    jitter_range_ms: (u64, u64),
    use_shared_bandcamp_pacer: bool,
}

pub struct BlockingLimitedClient {
    client: Client,
}

impl BlockingLimitedClient {
    pub fn new(timeout: Duration) -> Self {
        let connect_timeout = timeout.min(Duration::from_secs(10));
        let client = Client::builder()
            .emulation(session_emulation())
            .connect_timeout(connect_timeout)
            .read_timeout(timeout)
            .timeout(timeout)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .cookie_provider(shared_cookie_jar())
            .build()
            .expect("failed to build blocking HTTP client");
        Self { client }
    }

    pub fn fetch_limited(&self, url: Url, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
        let client = self.client.clone();
        run_blocking_http(async move {
            let response = client.get(url.as_str()).send().await?;
            let status = response.status();
            if !status.is_success() {
                bail!("HTTP {status} for {url}");
            }
            if let Some(len) = response.content_length() {
                if len > max_bytes as u64 {
                    bail!("HTTP response exceeded {max_bytes} byte limit for {url}");
                }
            }
            let mut data = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if !append_bounded(&mut data, &chunk, max_bytes) {
                    bail!("HTTP response exceeded {max_bytes} byte limit for {url}");
                }
            }
            Ok(data)
        })
    }
}

fn append_bounded(buffer: &mut Vec<u8>, chunk: &[u8], max_bytes: usize) -> bool {
    if buffer.len().saturating_add(chunk.len()) > max_bytes {
        return false;
    }
    buffer.extend_from_slice(chunk);
    true
}

impl HTTPClient {
    pub fn from_bandcamp_defaults() -> Self {
        Self::build(default_max_retries(), default_timeout(), (250, 750), true)
    }

    fn build(
        max_retries: u32,
        timeout: Duration,
        jitter_range_ms: (u64, u64),
        use_shared_bandcamp_pacer: bool,
    ) -> Self {
        let connect_timeout = timeout.min(Duration::from_secs(10));
        let client = Client::builder()
            .emulation(session_emulation())
            .connect_timeout(connect_timeout)
            .read_timeout(timeout)
            .timeout(timeout)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .cookie_provider(shared_cookie_jar())
            .build()
            .expect("failed to build HTTP client");

        HTTPClient {
            client,
            max_retries,
            jitter_range_ms,
            use_shared_bandcamp_pacer,
        }
    }

    async fn pace(&self) {
        let (min_ms, max_ms) = self.jitter_range_ms;
        let jitter_ms = if max_ms > min_ms {
            rand::rng().random_range(min_ms..=max_ms)
        } else {
            min_ms
        };
        if self.use_shared_bandcamp_pacer {
            let scheduled = reserve_bandcamp_slot(BANDCAMP_MIN_SPACING, jitter_ms);
            let now = Instant::now();
            if scheduled > now {
                tokio::time::sleep(scheduled - now).await;
            }
            // Re-check gate cooldown in case another request hit 429/403 while sleeping.
            while let Some(until) = current_gate_cooldown() {
                let now = Instant::now();
                if until <= now {
                    break;
                }
                tokio::time::sleep(until - now).await;
            }
        } else if jitter_ms > 0 {
            tokio::time::sleep(Duration::from_millis(jitter_ms)).await;
        }
    }

    pub async fn fetch_async(&self, url: Url) -> anyhow::Result<Vec<u8>> {
        let url_str = url.as_str();
        for attempt in 0..=self.max_retries {
            self.pace().await;
            match self.client.get(url_str).send().await {
                Ok(response) => {
                    let status = response.status();
                    match classify_status(status, response.headers(), attempt) {
                        RetryDecision::Success => match response.bytes().await {
                            Ok(bytes) => return Ok(bytes.to_vec()),
                            Err(error) => {
                                if !is_retryable_error(&error) || attempt >= self.max_retries {
                                    error!(url = %url_str, attempts = attempt + 1, %error, "HTTP body read failed");
                                    return Err(error.into());
                                }
                                let delay = bounded_backoff(attempt);
                                warn!(
                                    url = %url_str,
                                    attempt = attempt + 1,
                                    delay_ms = delay.as_millis() as u64,
                                    %error,
                                    "Retrying HTTP request after body read error"
                                );
                                tokio::time::sleep(delay).await;
                            }
                        },
                        RetryDecision::FatalGate => {
                            if self.use_shared_bandcamp_pacer {
                                record_gate_cooldown(GATE_FORBIDDEN_COOLDOWN);
                            }
                            warn!(status = %status, url = %url_str, "HTTP gate response; aborting retries");
                            bail!("HTTP {status} for {url_str}");
                        }
                        RetryDecision::Fatal => {
                            warn!(status = %status, url = %url_str, "HTTP non-retryable status");
                            bail!("HTTP {status} for {url_str}");
                        }
                        RetryDecision::Retry(delay) => {
                            if self.use_shared_bandcamp_pacer
                                && matches!(
                                    status,
                                    StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                                )
                            {
                                record_gate_cooldown(delay);
                            }
                            if attempt >= self.max_retries {
                                warn!(status = %status, url = %url_str, attempts = attempt + 1, "HTTP retries exhausted");
                                bail!("HTTP {status} for {url_str}");
                            }
                            debug!(
                                status = %status,
                                url = %url_str,
                                attempt = attempt + 1,
                                delay_ms = delay.as_millis() as u64,
                                "Retrying HTTP request after transient status"
                            );
                            tokio::time::sleep(delay).await;
                        }
                    }
                }
                Err(error) => {
                    if !is_retryable_error(&error) || attempt >= self.max_retries {
                        error!(url = %url_str, attempts = attempt + 1, %error, "HTTP request failed");
                        return Err(error.into());
                    }
                    let delay = bounded_backoff(attempt);
                    warn!(
                        url = %url_str,
                        attempt = attempt + 1,
                        delay_ms = delay.as_millis() as u64,
                        %error,
                        "Retrying HTTP request after transport error"
                    );
                    tokio::time::sleep(delay).await;
                }
            }
        }
        bail!("HTTP retries exhausted for {url_str}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wreq::header::{HeaderValue, ACCEPT_LANGUAGE, USER_AGENT};
    use wreq::IntoEmulation;

    #[test]
    fn bounded_append_rejects_without_growing_past_limit() {
        let mut bytes = vec![1, 2];
        assert!(append_bounded(&mut bytes, &[3, 4], 4));
        assert_eq!(bytes, vec![1, 2, 3, 4]);
        assert!(!append_bounded(&mut bytes, &[5], 4));
        assert_eq!(bytes, vec![1, 2, 3, 4]);
    }

    #[test]
    fn default_timeout_and_retries_clamp_and_update() {
        let prev_timeout = default_timeout();
        let prev_retries = default_max_retries();

        configure_defaults(Duration::from_secs(60), 12);
        assert_eq!(default_timeout(), Duration::from_secs(60));
        assert_eq!(default_max_retries(), 12);

        configure_defaults(Duration::from_secs(0), u32::MAX);
        assert_eq!(
            default_timeout(),
            Duration::from_secs(HTTP_TIMEOUT_SECS_MIN)
        );
        assert_eq!(default_max_retries(), HTTP_MAX_RETRIES_MAX);

        configure_defaults(prev_timeout, prev_retries);
    }

    #[test]
    fn session_emulation_is_consistent_and_desktop_only() {
        let first = session_emulation().into_emulation();
        let second = session_emulation().into_emulation();
        let ua1 = first
            .headers
            .get(USER_AGENT)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let ua2 = second
            .headers
            .get(USER_AGENT)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(ua1, ua2);
        assert!(!ua1.contains("iPhone") && !ua1.contains("Android") && !ua1.contains("iPad"));
        assert!(first.headers.get(ACCEPT_LANGUAGE).is_some());
    }

    #[test]
    fn gate_error_matcher_detects_rate_limits_and_waf_statuses() {
        assert!(is_gate_error_message(
            "HTTP 429 Too Many Requests for https://bandcamp.com"
        ));
        assert!(is_gate_error_message(
            "HTTP 403 Forbidden for https://bandcamp.com"
        ));
        assert!(is_gate_error_message(
            "HTTP 503 Service Unavailable for https://bandcamp.com"
        ));
        assert!(!is_gate_error_message(
            "HTTP 404 Not Found for https://bandcamp.com"
        ));
    }

    #[test]
    fn retry_strategy_respects_retry_after_seconds_and_http_date_and_fails_fast_on_403_and_404() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("45"));
        assert_eq!(
            classify_status(StatusCode::TOO_MANY_REQUESTS, &headers, 0),
            RetryDecision::Retry(Duration::from_secs(45))
        );

        headers.insert(RETRY_AFTER, HeaderValue::from_static("999"));
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE, &headers, 0),
            RetryDecision::Retry(Duration::from_secs(RETRY_AFTER_MAX_SECS))
        );

        let future = (Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&future).unwrap());
        assert!(matches!(
            classify_status(StatusCode::TOO_MANY_REQUESTS, &headers, 0),
            RetryDecision::Retry(d) if (20..=35).contains(&d.as_secs())
        ));

        assert_eq!(
            classify_status(StatusCode::FORBIDDEN, &HeaderMap::new(), 0),
            RetryDecision::FatalGate
        );
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND, &HeaderMap::new(), 0),
            RetryDecision::Fatal
        );
        assert!(matches!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR, &HeaderMap::new(), 0),
            RetryDecision::Retry(_)
        ));
    }

    #[test]
    fn range_validation_requires_206_and_matching_content_range() {
        let mut headers = HeaderMap::new();
        assert!(validate_range_response(StatusCode::OK, &headers, 128, Some(255)).is_err());
        assert!(validate_range_response(StatusCode::OK, &headers, 0, None).is_err());

        // Non-success responses are left for into_result() to classify as HTTP status errors.
        assert!(validate_range_response(StatusCode::NOT_FOUND, &headers, 128, None).is_ok());

        // 206 without Content-Range is rejected.
        assert!(
            validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, 128, Some(255)).is_err()
        );

        // Matching Content-Range passes.
        headers.insert(
            CONTENT_RANGE,
            HeaderValue::from_static("bytes 128-255/1024"),
        );
        assert!(
            validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, 128, Some(255)).is_ok()
        );
        assert!(validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, 128, None).is_ok());

        // Mismatched start or end exceeding requested bound fails.
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-255/1024"));
        assert!(
            validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, 128, Some(255)).is_err()
        );
        headers.insert(
            CONTENT_RANGE,
            HeaderValue::from_static("bytes 128-512/1024"),
        );
        assert!(
            validate_range_response(StatusCode::PARTIAL_CONTENT, &headers, 128, Some(255)).is_err()
        );
    }

    #[tokio::test]
    async fn wreq_stream_client_validates_range_and_shares_cookies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let payload: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_payload = payload.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let data = server_payload.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut len = 0;
                    while let Ok(n) = socket.read(&mut buf[len..]).await {
                        if n == 0 {
                            break;
                        }
                        len += n;
                        if buf[..len].windows(4).any(|w| w == b"\r\n\r\n") || len == buf.len() {
                            break;
                        }
                    }
                    let req = String::from_utf8_lossy(&buf[..len]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/set-cookie" {
                        let resp = "HTTP/1.1 200 OK\r\nSet-Cookie: bm_test=ok; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else if path == "/check-cookie" {
                        let has_cookie = req.lines().any(|l| {
                            l.to_ascii_lowercase().starts_with("cookie:")
                                && l.contains("bm_test=ok")
                        });
                        let body = if has_cookie {
                            b"yes".as_slice()
                        } else {
                            b"no".as_slice()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.write_all(body).await;
                    } else if path == "/ignore-range" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.write_all(&data).await;
                    } else if path == "/bad-content-range" {
                        let slice = &data[0..64];
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-63/{}\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            data.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.write_all(slice).await;
                    } else {
                        let slice = &data[100..200];
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 100-199/{}\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            data.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.write_all(slice).await;
                    }
                });
            }
        });

        let stream_client = build_stream_client();
        let ignored: Url = format!("http://{addr}/ignore-range").parse().unwrap();
        assert!(stream_client
            .get_range(&ignored, 100, Some(199))
            .await
            .is_err());

        let mismatched: Url = format!("http://{addr}/bad-content-range").parse().unwrap();
        assert!(stream_client
            .get_range(&mismatched, 100, Some(199))
            .await
            .is_err());

        let valid: Url = format!("http://{addr}/good-range").parse().unwrap();
        let resp = stream_client
            .get_range(&valid, 100, Some(199))
            .await
            .unwrap();
        let mut body = Vec::new();
        let mut stream = resp.into_result().unwrap().stream();
        while let Some(chunk) = stream.next().await {
            body.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(body, payload[100..200]);

        // Cookie jar is shared between HTTPClient and BlockingLimitedClient.
        let http = HTTPClient::build(0, Duration::from_secs(5), (0, 0), false);
        let set_url: Url = format!("http://{addr}/set-cookie").parse().unwrap();
        assert_eq!(http.fetch_async(set_url).await.unwrap(), b"ok");

        let check_url: Url = format!("http://{addr}/check-cookie").parse().unwrap();
        let check_url_ok = check_url.clone();
        let ok_bytes = tokio::task::spawn_blocking(move || {
            let blocking = BlockingLimitedClient::new(Duration::from_secs(5));
            blocking.fetch_limited(check_url_ok, 64)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ok_bytes, b"yes");
        let over_limit = tokio::task::spawn_blocking(move || {
            let blocking = BlockingLimitedClient::new(Duration::from_secs(5));
            blocking.fetch_limited(check_url, 2)
        })
        .await
        .unwrap();
        assert!(over_limit.is_err());

        server.abort();
    }
}
