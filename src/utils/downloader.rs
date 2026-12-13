use crate::utils::{error_chain, get_disk_space, prettify_bytes, url_file_name};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, RANGE, USER_AGENT};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};

pub(crate) const DEFAULT_USER_AGENT: &str = "lib/fischl-rs";
const DEFAULT_MAX_RETRIES: u32 = 30;
const BODY_RETRIES: u32 = 3;
const CHUNK_POLL: Duration = Duration::from_millis(250);
const MAX_CONCURRENT_DOWNLOADS_UNLIMITED: usize = 24;

async fn send_with_retry(cancel: Option<&AtomicBool>, max_retries: u32, request: impl Fn() -> RequestBuilder) -> Result<Response, DownloadingError> {
    let mut delay = Duration::from_secs(1);
    for retry in 0.. {
        if cancel.is_some_and(|token| token.load(Ordering::Relaxed)) {
            return Err(DownloadingError::Cancelled);
        }
        let outcome = request().send().await;
        let retryable = match &outcome {
            Ok(response) => {
                let status = response.status();
                status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
            }
            Err(error) => error.is_connect() || error.is_timeout() || error.is_request(),
        };
        if !retryable || retry >= max_retries {
            return outcome.map_err(DownloadingError::from);
        }
        delay = backoff(cancel, delay).await?;
    }
    Err(DownloadingError::Cancelled)
}

async fn backoff(cancel: Option<&AtomicBool>, delay: Duration) -> Result<Duration, DownloadingError> {
    let deadline = tokio::time::Instant::now() + delay;
    while tokio::time::Instant::now() < deadline {
        if cancel.is_some_and(|token| token.load(Ordering::Relaxed)) {
            return Err(DownloadingError::Cancelled);
        }
        tokio::time::sleep(Duration::from_millis(50).min(deadline - tokio::time::Instant::now())).await;
    }
    Ok((delay * 2).min(Duration::from_secs(30)))
}

pub async fn fetch_bytes(client: &Client, url: &str, cancel: Option<&AtomicBool>) -> Result<Vec<u8>, DownloadingError> {
    let response = send_with_retry(cancel, DEFAULT_MAX_RETRIES, || client.get(url)).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(DownloadingError::Reqwest(format!("HTTP status {status} for {url}")));
    }
    let mut body = Vec::new();
    let mut outcome = read_body(response, &mut body, url, cancel).await;
    let mut delay = Duration::from_secs(1);
    for _ in 0..BODY_RETRIES {
        if matches!(outcome, Ok(()) | Err(DownloadingError::Cancelled)) {
            break;
        }
        delay = backoff(cancel, delay).await?;
        let range = format!("bytes={}-", body.len());
        outcome = match send_with_retry(cancel, 0, || client.get(url).header(RANGE, range.as_str())).await {
            Ok(response) => read_body(response, &mut body, url, cancel).await,
            Err(error) => Err(error),
        };
    }
    outcome.map(|()| body)
}

async fn read_body(mut response: Response, body: &mut Vec<u8>, url: &str, cancel: Option<&AtomicBool>) -> Result<(), DownloadingError> {
    let (status, start) = (response.status(), body.len());
    let served = response.headers().get(CONTENT_RANGE).and_then(|value| value.to_str().ok()).unwrap_or_default().to_owned();
    match status {
        StatusCode::PARTIAL_CONTENT if served.starts_with(&format!("bytes {start}-")) => (),
        status if status.is_success() && status != StatusCode::PARTIAL_CONTENT => body.clear(),
        _ => return Err(DownloadingError::Reqwest(format!("HTTP status {status} with content range {served:?} for bytes={start}- of {url}"))),
    }
    let expected = response.content_length().map(|length| body.len() as u64 + length);
    loop {
        if cancel.is_some_and(|token| token.load(Ordering::Relaxed)) {
            return Err(DownloadingError::Cancelled);
        }
        match tokio::time::timeout(CHUNK_POLL, response.chunk()).await {
            Ok(Ok(Some(data))) => body.extend_from_slice(&data),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => continue,
        }
    }
    match expected {
        Some(expected) if expected != body.len() as u64 => Err(DownloadingError::ConnectionError(format!("body of {url} ended at {} of {expected} bytes", body.len()))),
        _ => Ok(()),
    }
}

pub(crate) struct SpeedTracker {
    total_bytes: AtomicU64,
    last_bytes: AtomicU64,
    last_update: StdMutex<Instant>,
    ema_speed: AtomicU64,
}

impl SpeedTracker {
    pub(crate) fn add_bytes(&self, bytes: u64) { self.total_bytes.fetch_add(bytes, Ordering::SeqCst); }

    pub(crate) fn update(&self) -> u64 {
        const EMA_ALPHA: f64 = 0.25;

        let now = Instant::now();
        let mut last_update = self.last_update.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let elapsed = now.duration_since(*last_update);
        if elapsed.as_millis() < 200 {
            return self.ema_speed.load(Ordering::SeqCst);
        }

        let current_bytes = self.total_bytes.load(Ordering::SeqCst);
        let bytes_diff = current_bytes.saturating_sub(self.last_bytes.swap(current_bytes, Ordering::SeqCst));
        let elapsed_secs = elapsed.as_secs_f64();
        let instant_speed = if elapsed_secs > 0.0 { (bytes_diff as f64 / elapsed_secs) as u64 } else { 0 };

        let prev_ema = self.ema_speed.load(Ordering::SeqCst);
        let new_ema = if prev_ema == 0 { instant_speed } else { (EMA_ALPHA * instant_speed as f64 + (1.0 - EMA_ALPHA) * prev_ema as f64) as u64 };
        self.ema_speed.store(new_ema, Ordering::SeqCst);
        *last_update = now;
        new_ema
    }
}

impl Default for SpeedTracker {
    fn default() -> Self { Self { total_bytes: AtomicU64::new(0), last_bytes: AtomicU64::new(0), last_update: StdMutex::new(Instant::now()), ema_speed: AtomicU64::new(0) } }
}

struct TokenBucketState {
    tokens: u64,
    last_refill: tokio::time::Instant,
}

struct DownloadRateLimiter {
    limit_bps: AtomicU64,
    state: Mutex<TokenBucketState>,
}

impl DownloadRateLimiter {
    async fn consume(&self, bytes: u64, cancel_token: Option<&AtomicBool>) -> bool {
        let limit_bps = self.limit_bps.load(Ordering::Relaxed);
        if limit_bps == 0 || bytes == 0 {
            return true;
        }

        let capacity = ((limit_bps as f64 * 0.1) as u64).max(64 * 1024);
        let rate = limit_bps as f64;
        let mut remaining = bytes;

        while remaining > 0 {
            if cancel_token.is_some_and(|token| token.load(Ordering::Relaxed)) {
                return false;
            }

            let mut state = self.state.lock().await;
            let now = tokio::time::Instant::now();
            let elapsed = now.duration_since(state.last_refill).as_secs_f64();
            state.tokens = (state.tokens as f64 + elapsed * rate).min(capacity as f64) as u64;
            state.last_refill = now;

            if state.tokens == 0 {
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }

            let allowed = state.tokens.min(remaining);
            state.tokens -= allowed;
            remaining -= allowed;

            if remaining > 0 {
                let sleep_ms = (remaining as f64 / rate * 1000.0).clamp(10.0, 100.0) as u64;
                drop(state);
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
        }
        true
    }
}

static GLOBAL_DOWNLOAD_RATE_LIMITER: OnceLock<DownloadRateLimiter> = OnceLock::new();
static GLOBAL_DOWNLOAD_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

fn global_download_rate_limiter() -> &'static DownloadRateLimiter { GLOBAL_DOWNLOAD_RATE_LIMITER.get_or_init(|| DownloadRateLimiter { limit_bps: AtomicU64::new(0), state: Mutex::new(TokenBucketState { tokens: 0, last_refill: tokio::time::Instant::now() }) }) }

async fn acquire_permit(cancel: Option<&AtomicBool>) -> Result<SemaphorePermit<'static>, DownloadingError> {
    let limited = global_download_rate_limiter().limit_bps.load(Ordering::Relaxed) > 0;
    let permits = if limited { (MAX_CONCURRENT_DOWNLOADS_UNLIMITED / 12) as u32 } else { 1 };
    loop {
        if cancel.is_some_and(|token| token.load(Ordering::Relaxed)) {
            return Err(DownloadingError::Cancelled);
        }
        if let Ok(Ok(permit)) = tokio::time::timeout(Duration::from_millis(100), GLOBAL_DOWNLOAD_SEMAPHORE.get_or_init(|| Semaphore::new(MAX_CONCURRENT_DOWNLOADS_UNLIMITED)).acquire_many(permits)).await {
            return Ok(permit);
        }
    }
}

pub fn set_global_download_speed_limit_kb(kb_per_sec: u64) { global_download_rate_limiter().limit_bps.store(kb_per_sec.saturating_mul(1000), Ordering::Relaxed); }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadingError {
    PathNotMounted(PathBuf),
    NoSpaceAvailable(PathBuf, u64, u64),
    OutputFileError(PathBuf, String),
    OutputFileMetadataError(PathBuf, String),
    Reqwest(String),
    ConnectionError(String),
    Cancelled,
}

impl fmt::Display for DownloadingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DownloadingError::PathNotMounted(path) => write!(f, "Path is not mounted: {path:?}"),
            DownloadingError::NoSpaceAvailable(path, required, available) => {
                write!(f, "No free space available for specified path: {path:?} (requires {}, available {})", prettify_bytes(*required), prettify_bytes(*available))
            }
            DownloadingError::OutputFileError(path, error) => write!(f, "Failed to create output file {path:?}: {error}"),
            DownloadingError::OutputFileMetadataError(path, error) => write!(f, "Failed to read metadata of the output file {path:?}: {error}"),
            DownloadingError::Reqwest(error) => write!(f, "Request error: {error}"),
            DownloadingError::ConnectionError(error) => write!(f, "Connection error: {error}"),
            DownloadingError::Cancelled => f.write_str("Download cancelled"),
        }
    }
}

impl std::error::Error for DownloadingError {}

impl From<reqwest::Error> for DownloadingError {
    fn from(error: reqwest::Error) -> Self { DownloadingError::Reqwest(error_chain(&error)) }
}

#[derive(Debug)]
pub struct AsyncDownloader {
    uri: String,
    length: Option<u64>,
    chunk_size: usize,
    continue_downloading: bool,
    check_free_space: bool,
    client: Arc<Client>,
    cancel_token: Option<Arc<AtomicBool>>,
    user_agent: Option<String>,
    max_retries: u32,
    progress_interval: Duration,
    status_check: bool,
}

impl AsyncDownloader {
    pub async fn setup_client(h1_only: bool, headers: HeaderMap) -> Client {
        let builder = if h1_only {
            Client::builder().pool_max_idle_per_host(2).http1_only().read_timeout(Duration::from_secs(60))
        } else {
            Client::builder().pool_max_idle_per_host(4).http2_adaptive_window(true).http2_keep_alive_interval(Duration::from_secs(30)).http2_keep_alive_timeout(Duration::from_secs(20)).read_timeout(Duration::from_secs(30))
        };
        builder.user_agent(DEFAULT_USER_AGENT).default_headers(headers).tls_backend_native().build().unwrap_or_default()
    }

    pub async fn new<T: AsRef<str>>(client: Arc<Client>, uri: T, cancel_token: Option<Arc<AtomicBool>>) -> Result<Self, DownloadingError> {
        let uri = uri.as_ref();
        let head = send_with_retry(cancel_token.as_deref(), DEFAULT_MAX_RETRIES, || client.head(uri)).await.map_err(|error| match error {
            DownloadingError::Cancelled => error,
            error => DownloadingError::ConnectionError(error.to_string()),
        })?;
        let length = head.headers().get(CONTENT_LENGTH).filter(|_| head.status().is_success()).and_then(|len| len.to_str().ok()?.parse().ok());
        Ok(Self { uri: uri.to_owned(), length, chunk_size: 64 * 1024, continue_downloading: true, check_free_space: true, client, cancel_token, user_agent: None, max_retries: DEFAULT_MAX_RETRIES, progress_interval: Duration::from_millis(500), status_check: false })
    }

    pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
        self.chunk_size = chunk_size;
        self
    }

    pub fn with_continue_downloading(mut self, continue_downloading: bool) -> Self {
        self.continue_downloading = continue_downloading;
        self
    }

    pub fn with_free_space_check(mut self, check_free_space: bool) -> Self {
        self.check_free_space = check_free_space;
        self
    }

    pub fn with_cancel_token(mut self, cancel_token: Option<Arc<AtomicBool>>) -> Self {
        self.cancel_token = cancel_token;
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = Some(user_agent.into());
        self
    }

    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_progress_interval(mut self, progress_interval: Duration) -> Self {
        self.progress_interval = progress_interval;
        self
    }

    pub fn with_status_check(mut self, status_check: bool) -> Self {
        self.status_check = status_check;
        self
    }

    pub fn length(&self) -> Option<u64> { self.length }

    pub async fn get_filename(&self) -> &str { url_file_name(&self.uri) }

    pub async fn download(&mut self, path: impl Into<PathBuf>, mut progress: impl FnMut(u64, u64, u64, u64) + Send + Sync + 'static) -> Result<(), DownloadingError> {
        let path = path.into();
        let cancel = self.cancel_token.as_deref();
        let mut downloaded = 0u64;

        let existing = match tokio::fs::OpenOptions::new().read(true).write(true).open(&path).await {
            Ok(file) => self.continue_downloading.then_some(file),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(DownloadingError::OutputFileError(path, err.to_string())),
        };
        let file = match existing {
            Some(mut file) => {
                let metadata = file.metadata().await.map_err(|err| DownloadingError::OutputFileMetadataError(path.clone(), err.to_string()))?;
                if let Some(length) = self.length {
                    match metadata.len().cmp(&length) {
                        std::cmp::Ordering::Less => (),
                        std::cmp::Ordering::Equal => return Ok(()),
                        std::cmp::Ordering::Greater => {
                            return file.set_len(length).await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()));
                        }
                    }
                }
                file.seek(std::io::SeekFrom::Start(metadata.len())).await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))?;
                downloaded = metadata.len();
                Ok(file)
            }
            None => {
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))?;
                }
                tokio::fs::File::create(&path).await
            }
        };

        if self.check_free_space && cfg!(any(all(target_os = "linux", target_pointer_width = "64"), windows, target_os = "macos")) {
            let absolute = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
            let (space, total) = tokio::task::spawn_blocking(move || get_disk_space(absolute)).await.unwrap_or_default();
            if total == 0 {
                return Err(DownloadingError::PathNotMounted(path));
            }
            if let Some(length) = self.length {
                let required = length.saturating_sub(downloaded);
                if space < required {
                    return Err(DownloadingError::NoSpaceAvailable(path, required, space));
                }
            }
        }

        let mut file = file.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))?;
        let finished = self.length.unwrap_or(downloaded);

        let range = format!("bytes={downloaded}-");
        let probe = send_with_retry(cancel, self.max_retries, || {
            let request = self.client.head(&self.uri).header(RANGE, range.as_str());
            match &self.user_agent {
                Some(agent) => request.header(USER_AGENT, agent),
                None => request,
            }
        })
        .await;
        match probe {
            Ok(probe) => {
                if probe.headers().get(CONTENT_RANGE).and_then(|range| range.to_str().ok()).is_some_and(|range| range.contains("*/")) {
                    progress(finished, finished, 0, 0);
                    return Ok(());
                }
            }
            Err(DownloadingError::Cancelled) => return Err(DownloadingError::Cancelled),
            Err(_) => (),
        }

        let _permit = acquire_permit(cancel).await?;

        let mut response = send_with_retry(cancel, self.max_retries, || {
            let request = self.client.get(&self.uri).header(RANGE, range.as_str());
            match &self.user_agent {
                Some(agent) => request.header(USER_AGENT, agent),
                None => request,
            }
        })
        .await?;
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            progress(finished, finished, 0, 0);
            return Ok(());
        }
        if self.status_check {
            if !status.is_success() {
                return Err(DownloadingError::Reqwest(format!("HTTP status {status} for {}", self.uri)));
            }
            if downloaded > 0 && status != StatusCode::PARTIAL_CONTENT {
                file.set_len(0).await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))?;
                file.seek(std::io::SeekFrom::Start(0)).await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))?;
                downloaded = 0;
            }
        }

        let net_tracker = SpeedTracker::default();
        let disk_tracker = SpeedTracker::default();
        let mut last_update = Instant::now();
        let mut written_bytes = downloaded;

        loop {
            if cancel.is_some_and(|token| token.load(Ordering::Relaxed)) {
                return Err(DownloadingError::Cancelled);
            }
            let data = match tokio::time::timeout(CHUNK_POLL, response.chunk()).await {
                Ok(Ok(Some(data))) => data,
                Ok(Ok(None)) => break,
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => continue,
            };

            let len = data.len() as u64;
            if !global_download_rate_limiter().consume(len, cancel).await {
                return Err(DownloadingError::Cancelled);
            }
            net_tracker.add_bytes(len);
            file.write_all(&data).await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))?;
            written_bytes += len;
            disk_tracker.add_bytes(len);

            if last_update.elapsed() >= self.progress_interval {
                progress(written_bytes, self.length.unwrap_or(written_bytes), net_tracker.update(), disk_tracker.update());
                last_update = Instant::now();
            }
        }

        progress(written_bytes, self.length.unwrap_or(written_bytes), net_tracker.update(), disk_tracker.update());
        file.flush().await.map_err(|err| DownloadingError::OutputFileError(path.clone(), err.to_string()))
    }

    pub(crate) async fn download_range(&self, path: &Path, start: u64, end: u64, mut progress: impl FnMut(u64)) -> Result<(), DownloadingError> {
        let cancel = self.cancel_token.as_deref();
        let range = format!("bytes={start}-{end}");
        let _permit = acquire_permit(cancel).await?;
        let mut response = send_with_retry(cancel, self.max_retries, || {
            let request = self.client.get(&self.uri).header(RANGE, range.as_str());
            match &self.user_agent {
                Some(agent) => request.header(USER_AGENT, agent),
                None => request,
            }
        })
        .await?;
        let served = response.headers().get(CONTENT_RANGE).and_then(|value| value.to_str().ok()).unwrap_or_default();
        if response.status() != StatusCode::PARTIAL_CONTENT || !served.starts_with(&format!("bytes {start}-{end}/")) {
            return Err(DownloadingError::Reqwest(format!("HTTP status {} with content range {served:?} for {range} of {}", response.status(), self.uri)));
        }
        let mut file = tokio::fs::OpenOptions::new().write(true).open(path).await.map_err(|err| DownloadingError::OutputFileError(path.to_path_buf(), err.to_string()))?;
        file.seek(std::io::SeekFrom::Start(start)).await.map_err(|err| DownloadingError::OutputFileError(path.to_path_buf(), err.to_string()))?;
        let mut remaining = end + 1 - start;
        while remaining > 0 {
            if cancel.is_some_and(|token| token.load(Ordering::Relaxed)) {
                return Err(DownloadingError::Cancelled);
            }
            let data = match tokio::time::timeout(CHUNK_POLL, response.chunk()).await {
                Ok(Ok(Some(data))) if data.len() as u64 <= remaining => data,
                Ok(Ok(Some(_))) => return Err(DownloadingError::ConnectionError(format!("body longer than {range} for {}", self.uri))),
                Ok(Ok(None)) => return Err(DownloadingError::ConnectionError(format!("body shorter than {range} for {}", self.uri))),
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => continue,
            };
            let len = data.len() as u64;
            if !global_download_rate_limiter().consume(len, cancel).await {
                return Err(DownloadingError::Cancelled);
            }
            file.write_all(&data).await.map_err(|err| DownloadingError::OutputFileError(path.to_path_buf(), err.to_string()))?;
            remaining -= len;
            progress(len);
        }
        file.flush().await.map_err(|err| DownloadingError::OutputFileError(path.to_path_buf(), err.to_string()))
    }
}
