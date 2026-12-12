use crate::engine::progress::{Phase, ProgressTracker};
use crate::engine::{CancelPolicy, Parallelism, ParallelismOptions, Pool};
use crate::games::{FailedChunk, GameDownloadOptions, Operation};
use crate::utils::checksum::Checksum;
use crate::utils::error::{FischlError, Result};
use crate::utils::files::FileManager;
use crate::utils::{OPERATION_DIRS, prune_unlisted};
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct JobContext {
    pub(crate) options: Arc<GameDownloadOptions>,
    pub(crate) operation: Operation,
    pub(crate) client: Arc<Client>,
    pub(crate) progress: Arc<ProgressTracker>,
    pub(crate) parallelism: ParallelismOptions,
    pub(crate) cancel_policy: CancelPolicy,
    pub(crate) locks: Arc<StdMutex<HashMap<String, Arc<Mutex<()>>>>>,
    pub(crate) verified: Arc<StdMutex<HashSet<String>>>,
    pub(crate) failures: Arc<StdMutex<Vec<FailedChunk>>>,
}

impl JobContext {
    pub(crate) fn pool(&self, parallelism: Parallelism) -> Pool {
        let limit = match parallelism {
            Parallelism::Sequential => 1,
            Parallelism::Fixed(n) => n.max(1),
            Parallelism::Auto => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16),
        };
        Pool { limit, cancel: self.options.cancel_token.clone(), policy: self.cancel_policy }
    }

    pub(crate) fn check_cancelled(&self) -> Result<()> { if self.options.cancel_token.load(Ordering::SeqCst) { Err(FischlError::Cancelled) } else { Ok(()) } }

    pub(crate) fn immediate_cancel(&self) -> Option<Arc<AtomicBool>> { (self.cancel_policy == CancelPolicy::Immediate).then(|| self.options.cancel_token.clone()) }

    pub(crate) async fn verify_range(&self, checksum: Checksum, path: impl Into<PathBuf>, start: u64, len: u64) -> Result<bool> {
        match checksum.verify_range(path, start, len, self.immediate_cancel()).await {
            Err(FischlError::Cancelled) => Err(FischlError::Cancelled),
            verified => Ok(verified.unwrap_or(false)),
        }
    }

    pub(crate) async fn verify(&self, checksum: Checksum, path: impl Into<PathBuf>) -> Result<bool> { self.verify_range(checksum, path, 0, u64::MAX).await }

    pub(crate) fn fail(&self, file: &str, chunk: &str, error: impl ToString) {
        let failed = FailedChunk { file_name: file.to_owned(), chunk_name: chunk.to_owned(), error: error.to_string() };
        self.failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(failed);
    }

    pub(crate) fn root(&self) -> PathBuf {
        let name = match self.operation {
            Operation::Download => ".downloading",
            Operation::Patch | Operation::Preload => ".patching",
            Operation::Repair => ".repairing",
        };
        self.options.game_path.join(name)
    }

    pub(crate) fn staging(&self) -> PathBuf { self.root().join("staging") }

    pub(crate) fn chunks(&self) -> PathBuf { self.root().join("chunk") }

    pub(crate) async fn write_preload_marker(&self) -> Result<()> {
        let patching = self.options.game_path.join(".patching");
        tokio::fs::create_dir_all(&patching).await?;
        tokio::fs::write(patching.join(".preload"), b"").await?;
        Ok(())
    }

    pub(crate) async fn prepare_dirs(&self) -> Result<()> {
        let own = self.root();
        let preloaded = tokio::fs::try_exists(self.options.game_path.join(".patching").join(".preload")).await.unwrap_or(false);
        tokio::fs::create_dir_all(&self.options.game_path).await?;
        let manager = FileManager::new(&self.options.game_path, &OPERATION_DIRS, false, true, true)?;
        for name in OPERATION_DIRS {
            if self.options.game_path.join(name) == own || (name == ".patching/" && preloaded) {
                continue;
            }
            manager.remove(name).await?;
        }
        Ok(())
    }

    pub(crate) async fn cleanup_dirs(&self) -> Result<()> {
        let name = format!("{}/", self.root().file_name().unwrap_or_default().to_string_lossy());
        FileManager::new(&self.options.game_path, &OPERATION_DIRS, false, true, true)?.remove(&name).await?;
        Ok(())
    }

    pub(crate) async fn move_staging(&self) -> Result<()> {
        let _moving = self.progress.enter(Phase::Moving);
        self.progress.emit(Phase::Moving);
        move_all(&self.options.game_path, &self.staging(), &self.options.game_path).await
    }

    pub(crate) async fn finish_repair(&self, keep: HashSet<String>) -> Result<()> {
        match &self.options.keep_files {
            Some(keep_files) => keep_files.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(keep),
            None => {
                prune_unlisted(&self.options.game_path, &keep).await?;
            }
        }
        self.cleanup_dirs().await
    }
}

pub(crate) async fn move_all(game: &Path, src: &Path, dst: &Path) -> Result<()> {
    let manager = FileManager::new(game, &[] as &[&str], true, false, true)?;
    let relative = |path: &Path| path.strip_prefix(game).map(|relative| relative.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>().join("/")).map_err(|_| FischlError::NotPermitted(path.to_path_buf()));
    let mut pending = vec![(src.to_path_buf(), relative(src)?, relative(dst)?)];
    let mut moved_dirs = Vec::new();
    while let Some((from, from_key, to_key)) = pending.pop() {
        if !to_key.is_empty() {
            manager.create_dir(&to_key).await?;
        }
        let mut entries = tokio::fs::read_dir(&from).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().into_string().map_err(|name| FischlError::InvalidPath(from.join(name)))?;
            let (source, target) = (format!("{from_key}/{name}"), format!("{to_key}/{name}").trim_start_matches('/').to_owned());
            if entry.file_type().await?.is_dir() {
                pending.push((entry.path(), source, target));
                moved_dirs.push(entry.path());
            } else {
                manager.rename(&source, &target).await?;
            }
        }
    }
    for dir in moved_dirs.into_iter().rev() {
        let _ = tokio::fs::remove_dir(&dir).await;
    }
    Ok(())
}
