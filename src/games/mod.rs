pub mod elementa;
pub mod gryphline;
pub mod kuro;
pub mod rail;
pub mod sophon;
pub mod yostar;
pub mod zipped;

use crate::engine::{CancelPolicy, JobContext, Parallelism, ParallelismOptions, Phase, Progress, ProgressCallback, ProgressTracker, VerifyMode};
use crate::utils::downloader::AsyncDownloader;
use crate::utils::error::{FischlError, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operation {
    Download,
    Patch,
    Repair,
    Preload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedChunk {
    pub file_name: String,
    pub chunk_name: String,
    pub error: String,
}

pub trait GameModule: Send + Sync {
    const HTTP1_ONLY: bool = false;

    const HEADERS: &'static [(&'static str, &'static str)] = &[];

    fn download(&self, ctx: &JobContext) -> impl Future<Output = Result<()>> + Send;

    fn patch(&self, _ctx: &JobContext) -> impl Future<Output = Result<()>> + Send { async { Err(FischlError::Unsupported { game: std::any::type_name::<Self>().rsplit("::").next().unwrap_or_default(), operation: Operation::Patch }) } }

    fn repair(&self, _ctx: &JobContext) -> impl Future<Output = Result<()>> + Send { async { Err(FischlError::Unsupported { game: std::any::type_name::<Self>().rsplit("::").next().unwrap_or_default(), operation: Operation::Repair }) } }

    fn preload(&self, _ctx: &JobContext) -> impl Future<Output = Result<()>> + Send { async { Err(FischlError::Unsupported { game: std::any::type_name::<Self>().rsplit("::").next().unwrap_or_default(), operation: Operation::Preload }) } }

    const PARALLELISM: ParallelismOptions = ParallelismOptions { files: Parallelism::Fixed(6), chunks: Parallelism::Fixed(24), install: Parallelism::Fixed(5) };

    fn cancel_policy(operation: Operation) -> CancelPolicy {
        match operation {
            Operation::Repair => CancelPolicy::Immediate,
            _ => CancelPolicy::Graceful,
        }
    }
}

#[derive(Clone, Debug)]
pub struct GameDownloadOptions {
    pub game_path: PathBuf,
    pub parallelism: Option<ParallelismOptions>,
    pub verify_mode: VerifyMode,
    pub preloaded: bool,
    pub retries: u32,
    pub cancel_token: Arc<AtomicBool>,
    pub verified_files: Option<Arc<Mutex<HashSet<String>>>>,
    pub keep_files: Option<Arc<Mutex<HashSet<String>>>>,
    pub only_files: Option<HashSet<String>>,
    pub progress_interval: Duration,
    pub patch_threads: usize,
    pub headers: HeaderMap,
}

impl Default for GameDownloadOptions {
    fn default() -> Self { Self { game_path: PathBuf::new(), parallelism: None, verify_mode: VerifyMode::Full, preloaded: false, retries: 3, cancel_token: Arc::default(), verified_files: None, keep_files: None, only_files: None, progress_interval: Duration::from_millis(500), patch_threads: 1, headers: HeaderMap::new() } }
}

pub struct GameDownloader {
    pub options: GameDownloadOptions,
    callback: Option<ProgressCallback>,
}

impl GameDownloader {
    pub fn new(options: GameDownloadOptions) -> Self { Self { options, callback: None } }

    pub fn on_progress(mut self, f: impl Fn(&Progress) + Send + Sync + 'static) -> Self {
        self.callback = Some(Arc::new(f));
        self
    }

    pub async fn download<G: GameModule>(&self, game: &G) -> Result<Vec<FailedChunk>> { self.run(Operation::Download, game).await }

    pub async fn patch<G: GameModule>(&self, game: &G) -> Result<Vec<FailedChunk>> { self.run(Operation::Patch, game).await }

    pub async fn repair<G: GameModule>(&self, game: &G) -> Result<Vec<FailedChunk>> { self.run(Operation::Repair, game).await }

    pub async fn preload<G: GameModule>(&self, game: &G) -> Result<Vec<FailedChunk>> { self.run(Operation::Preload, game).await }

    pub async fn run<G: GameModule>(&self, operation: Operation, game: &G) -> Result<Vec<FailedChunk>> {
        if self.options.cancel_token.load(Ordering::SeqCst) {
            return Err(FischlError::Cancelled);
        }
        let mut headers: HeaderMap = G::HEADERS.iter().map(|&(name, value)| (HeaderName::from_static(name), HeaderValue::from_static(value))).collect();
        headers.extend(self.options.headers.clone());
        let ctx = JobContext { options: Arc::new(self.options.clone()), operation, client: Arc::new(AsyncDownloader::setup_client(G::HTTP1_ONLY, headers).await), progress: Arc::new(ProgressTracker { callback: self.callback.clone(), ..Default::default() }), parallelism: self.options.parallelism.unwrap_or(G::PARALLELISM), cancel_policy: G::cancel_policy(operation), locks: Arc::default(), verified: self.options.verified_files.clone().unwrap_or_default(), failures: Arc::default() };

        let (tracker, interval) = (ctx.progress.clone(), self.options.progress_interval.max(Duration::from_millis(1)));
        let monitor = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let busy = [Phase::Moving, Phase::Downloading, Phase::Installing, Phase::Validating, Phase::Verifying].into_iter().find(|phase| tracker.active[*phase as usize].load(Ordering::SeqCst) > 0);
                tracker.emit(busy.unwrap_or(Phase::Idle));
            }
        });
        let outcome = match operation {
            Operation::Download => game.download(&ctx).await,
            Operation::Patch => game.patch(&ctx).await,
            Operation::Repair => game.repair(&ctx).await,
            Operation::Preload => game.preload(&ctx).await,
        };
        monitor.abort();
        let _ = monitor.await;

        let (failed, cancelled) = (ctx.failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone(), ctx.options.cancel_token.load(Ordering::SeqCst));
        if let Some(callback) = &self.callback
            && outcome.is_ok()
            && !cancelled
            && failed.is_empty()
        {
            let (download, install) = (ctx.progress.download_total.load(Ordering::SeqCst), ctx.progress.install_total.load(Ordering::SeqCst));
            callback(&Progress { download_current: download, download_total: download, install_current: install, install_total: install, net_speed: 0, disk_speed: 0, phase: Phase::Idle });
        } else {
            ctx.progress.emit(Phase::Idle);
        }
        if cancelled {
            return Err(FischlError::Cancelled);
        }
        outcome.map(|()| failed)
    }
}
