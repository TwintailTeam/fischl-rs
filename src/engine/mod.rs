use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::task::JoinSet;

mod context;
mod fetch;
mod progress;

pub(crate) use context::{JobContext, move_all};
pub(crate) use fetch::FetchSpec;
pub use fetch::VerifyMode;
pub use progress::{Phase, Progress};
pub(crate) use progress::{ProgressCallback, ProgressTracker};

#[derive(Clone, Copy, Debug)]
pub enum Parallelism {
    Sequential,
    Fixed(usize),
    Auto,
}

#[derive(Clone, Copy, Debug)]
pub struct ParallelismOptions {
    pub files: Parallelism,
    pub chunks: Parallelism,
    pub install: Parallelism,
}

#[derive(Clone, Copy, PartialEq)]
pub enum CancelPolicy {
    Graceful,
    Immediate,
}

const CANCEL_POLL: Duration = Duration::from_millis(50);

pub(crate) struct Pool {
    pub(crate) limit: usize,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) policy: CancelPolicy,
}

impl Pool {
    pub(crate) async fn run<T, F, Fut>(&self, items: impl IntoIterator<Item = T>, task: F)
    where
        F: Fn(T) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut set = JoinSet::new();
        for item in items {
            while set.len() >= self.limit && !self.cancel.load(Ordering::SeqCst) {
                let _ = tokio::time::timeout(CANCEL_POLL, set.join_next()).await;
            }
            if self.cancel.load(Ordering::SeqCst) {
                break;
            }
            set.spawn(task(item));
        }
        loop {
            if self.policy == CancelPolicy::Immediate && self.cancel.load(Ordering::SeqCst) {
                set.abort_all();
            }
            if let Ok(None) = tokio::time::timeout(CANCEL_POLL, set.join_next()).await {
                break;
            }
        }
    }
}
