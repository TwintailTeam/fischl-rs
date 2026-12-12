use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::utils::downloader::SpeedTracker;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle = 0,
    Verifying = 1,
    Downloading = 2,
    Installing = 3,
    Validating = 4,
    Moving = 5,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub download_current: u64,
    pub download_total: u64,
    pub install_current: u64,
    pub install_total: u64,
    pub net_speed: u64,
    pub disk_speed: u64,
    pub phase: Phase,
}

pub(crate) type ProgressCallback = Arc<dyn Fn(&Progress) + Send + Sync>;

#[derive(Default)]
pub(crate) struct ProgressTracker {
    pub(crate) download_current: AtomicU64,
    pub(crate) download_total: AtomicU64,
    pub(crate) install_current: AtomicU64,
    pub(crate) install_total: AtomicU64,
    pub(crate) net: SpeedTracker,
    pub(crate) disk: SpeedTracker,
    pub(crate) active: [AtomicUsize; 6],
    pub(crate) callback: Option<ProgressCallback>,
}

impl ProgressTracker {
    pub(crate) fn set_totals(&self, download_total: u64, install_total: u64) {
        self.download_total.store(download_total, Ordering::SeqCst);
        self.install_total.store(install_total, Ordering::SeqCst);
    }

    pub(crate) fn add_to_totals(&self, download: u64, install: u64) {
        self.download_total.fetch_add(download, Ordering::SeqCst);
        self.install_total.fetch_add(install, Ordering::SeqCst);
    }

    pub(crate) fn credit_download(&self, n: u64) { self.download_current.fetch_add(n, Ordering::SeqCst); }

    pub(crate) fn uncredit_download(&self, n: u64) {
        let mut current = self.download_current.load(Ordering::SeqCst);
        while let Err(actual) = self.download_current.compare_exchange_weak(current, current.saturating_sub(n), Ordering::SeqCst, Ordering::SeqCst) {
            current = actual;
        }
    }

    pub(crate) fn credit_install(&self, n: u64) { self.install_current.fetch_add(n, Ordering::SeqCst); }

    pub(crate) fn enter(&self, phase: Phase) -> PhaseGuard<'_> {
        self.active[phase as usize].fetch_add(1, Ordering::SeqCst);
        PhaseGuard { tracker: self, phase }
    }

    pub(crate) fn emit(&self, phase: Phase) {
        let download_total = self.download_total.load(Ordering::SeqCst);
        let install_total = self.install_total.load(Ordering::SeqCst);
        let progress = Progress { download_current: self.download_current.load(Ordering::SeqCst).min(download_total), download_total, install_current: self.install_current.load(Ordering::SeqCst).min(install_total), install_total, net_speed: self.net.update(), disk_speed: self.disk.update(), phase };
        if let Some(callback) = &self.callback {
            callback(&progress);
        }
    }
}

pub(crate) struct PhaseGuard<'a> {
    tracker: &'a ProgressTracker,
    phase: Phase,
}

impl Drop for PhaseGuard<'_> {
    fn drop(&mut self) { self.tracker.active[self.phase as usize].fetch_sub(1, Ordering::SeqCst); }
}
