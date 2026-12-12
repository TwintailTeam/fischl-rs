use crate::engine::{JobContext, Phase};
use crate::games::Operation;
use crate::utils::checksum::Checksum;
use crate::utils::downloader::{AsyncDownloader, DownloadingError};
use crate::utils::error::{FischlError, Result};
use crate::utils::get_disk_space;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VerifyMode {
    Full,
    SizeOnly,
}

#[derive(Clone)]
pub(crate) struct FetchSpec {
    pub(crate) url: String,
    pub(crate) dest: PathBuf,
    pub(crate) key: String,
    pub(crate) size: Option<u64>,
    pub(crate) checksum: Option<Checksum>,
    pub(crate) install_credit: u64,
    pub(crate) ranges: Vec<(u64, u64, Checksum)>,
}

impl JobContext {
    pub(crate) async fn fetch_all(&self, specs: Vec<FetchSpec>) -> Result<()> {
        let ctx = self.clone();
        self.pool(self.parallelism.files)
            .run(specs, move |spec| {
                let ctx = ctx.clone();
                async move {
                    let _ = ctx.fetch(spec, true).await;
                }
            })
            .await;
        self.check_cancelled()
    }

    pub(crate) async fn fetch(&self, spec: FetchSpec, track: bool) -> Result<()> {
        self.check_cancelled()?;
        let (verify, resume) = if track && self.operation == Operation::Repair { (self.options.verify_mode, false) } else { (VerifyMode::Full, true) };
        let mutex = self.locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).entry(spec.key.clone()).or_default().clone();
        let _guard = mutex.lock_owned().await;
        if !spec.ranges.is_empty() {
            return self.fetch_ranges(spec, track, verify).await;
        }

        let is_valid = || async {
            let Ok(metadata) = tokio::fs::metadata(&spec.dest).await else { return Ok(false) };
            if !metadata.is_file() || spec.size.is_some_and(|size| metadata.len() != size) {
                return Ok(false);
            }
            match (verify, spec.checksum) {
                (VerifyMode::Full, Some(checksum)) => self.verify(checksum, &spec.dest).await,
                _ => Ok(true),
            }
        };
        let credit_to = |credited: &mut u64, target: u64| {
            if target >= *credited {
                self.progress.credit_download(target - *credited);
            } else {
                self.progress.uncredit_download(*credited - target);
            }
            *credited = target;
        };
        let finish = |credited: &mut u64| {
            if let Some(size) = spec.size {
                credit_to(credited, size.max(*credited));
            }
            if track {
                self.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(spec.key.clone());
            }
            self.progress.credit_install(spec.install_credit);
        };

        let mut credited = 0u64;
        let on_disk = tokio::fs::metadata(&spec.dest).await.ok().filter(|m| m.is_file()).map(|m| m.len());
        credit_to(&mut credited, on_disk.map_or(0, |len| spec.size.map_or(len, |size| len.min(size))));

        let valid = {
            let _verifying = self.progress.enter(Phase::Verifying);
            on_disk.is_some() && ((track && self.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&spec.key)) || ((spec.size.is_some() || spec.checksum.is_some()) && is_valid().await?))
        };
        if valid {
            finish(&mut credited);
            return Ok(());
        }

        let complete_but_invalid = matches!((on_disk, spec.size), (Some(len), Some(size)) if len >= size);
        if on_disk.is_some() && (!resume || complete_but_invalid) {
            if let Err(error) = tokio::fs::remove_file(&spec.dest).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                if track {
                    self.fail(&spec.key, &spec.key, &error);
                }
                return Err(error.into());
            }
            credit_to(&mut credited, 0);
        }

        let cancel = self.immediate_cancel();
        let mut last_error = String::new();

        for attempt in 1..=self.options.retries.max(1) {
            self.check_cancelled()?;

            let downloaded = async {
                let _downloading = self.progress.enter(Phase::Downloading);
                let mut downloader = AsyncDownloader::new(self.client.clone(), &spec.url, Some(self.options.cancel_token.clone())).await?.with_cancel_token(cancel.clone()).with_status_check(true);
                let fresh = Arc::new(AtomicU64::new(0));
                let (tracker, counter) = (self.progress.clone(), fresh.clone());
                let mut last = tokio::fs::metadata(&spec.dest).await.map(|m| m.len()).unwrap_or(0);
                let outcome = downloader
                    .download(&spec.dest, move |current, _, _, _| {
                        if current > last {
                            let delta = current - last;
                            tracker.credit_download(delta);
                            tracker.net.add_bytes(delta);
                            tracker.disk.add_bytes(delta);
                            counter.fetch_add(delta, Ordering::SeqCst);
                        }
                        last = current;
                    })
                    .await;
                credited += fresh.load(Ordering::SeqCst);
                let len = tokio::fs::metadata(&spec.dest).await.map(|m| m.len()).unwrap_or(0);
                credit_to(&mut credited, spec.size.map_or(len, |size| len.min(size)));
                outcome
            }
            .await;

            match downloaded {
                Err(DownloadingError::Cancelled) => return Err(FischlError::Cancelled),
                Err(error) => last_error = error.to_string(),
                Ok(()) => {
                    let valid = {
                        let _validating = self.progress.enter(Phase::Validating);
                        is_valid().await?
                    };
                    if valid {
                        finish(&mut credited);
                        return Ok(());
                    }
                    last_error = format!("verification failed on attempt {attempt}");
                    if let Err(error) = tokio::fs::remove_file(&spec.dest).await
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        if track {
                            self.fail(&spec.key, &spec.key, &error);
                        }
                        return Err(error.into());
                    }
                    credit_to(&mut credited, 0);
                }
            }
        }

        self.check_cancelled()?;
        if track {
            self.fail(&spec.key, &spec.key, &last_error);
        }
        Err(format!("{}: {last_error}", spec.key).into())
    }
    async fn fetch_ranges(&self, spec: FetchSpec, track: bool, verify: VerifyMode) -> Result<()> {
        let size = spec.size.unwrap_or_default();
        let on_disk = tokio::fs::metadata(&spec.dest).await.ok().filter(|m| m.is_file()).map(|m| m.len());
        let finish = || {
            if track {
                self.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(spec.key.clone());
            }
            self.progress.credit_install(spec.install_credit);
        };
        if on_disk == Some(size) && ((track && self.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&spec.key)) || verify == VerifyMode::SizeOnly) {
            self.progress.credit_download(size);
            finish();
            return Ok(());
        }
        if let Some(parent) = spec.dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let absolute = std::path::absolute(&spec.dest).unwrap_or_else(|_| spec.dest.clone());
        let (space, _) = tokio::task::spawn_blocking(move || get_disk_space(absolute)).await?;
        let required = size.saturating_sub(on_disk.unwrap_or(0));
        if cfg!(any(all(target_os = "linux", target_pointer_width = "64"), windows, target_os = "macos")) && space < required {
            let error = DownloadingError::NoSpaceAvailable(spec.dest.clone(), required, space);
            if track {
                self.fail(&spec.key, &spec.key, &error);
            }
            return Err(error.into());
        }
        tokio::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&spec.dest).await?.set_len(size).await?;

        let mut missing = Vec::new();
        {
            let _verifying = self.progress.enter(Phase::Verifying);
            for &(start, end, md5) in &spec.ranges {
                if on_disk.is_some() && self.verify_range(md5, &spec.dest, start, end + 1 - start).await? {
                    self.progress.credit_download(end + 1 - start);
                } else {
                    missing.push((start, end, md5));
                }
            }
        }

        let failed: Arc<Mutex<Vec<(u64, u64, String)>>> = Arc::default();
        if !missing.is_empty() {
            let downloader = match AsyncDownloader::new(self.client.clone(), &spec.url, Some(self.options.cancel_token.clone())).await {
                Ok(downloader) => Arc::new(downloader.with_cancel_token(self.immediate_cancel())),
                Err(DownloadingError::Cancelled) => return Err(FischlError::Cancelled),
                Err(error) => {
                    if track {
                        self.fail(&spec.key, &spec.key, &error);
                    }
                    return Err(error.into());
                }
            };
            let job = (self.clone(), downloader, spec.dest.clone(), failed.clone());
            self.pool(self.parallelism.chunks)
                .run(missing, move |(start, end, md5)| {
                    let (ctx, downloader, dest, failed) = job.clone();
                    async move {
                        let mut last_error = String::new();
                        for attempt in 1..=ctx.options.retries.max(1) {
                            if ctx.options.cancel_token.load(Ordering::SeqCst) {
                                return;
                            }
                            let mut fetched = 0;
                            let downloaded = {
                                let _downloading = ctx.progress.enter(Phase::Downloading);
                                downloader
                                    .download_range(&dest, start, end, |n| {
                                        fetched += n;
                                        ctx.progress.credit_download(n);
                                        ctx.progress.net.add_bytes(n);
                                        ctx.progress.disk.add_bytes(n);
                                    })
                                    .await
                            };
                            match downloaded {
                                Ok(()) => match ctx.verify_range(md5, &dest, start, end + 1 - start).await {
                                    Ok(true) | Err(_) => return,
                                    Ok(false) => last_error = format!("chunk verification failed on attempt {attempt}"),
                                },
                                Err(DownloadingError::Cancelled) => return ctx.progress.uncredit_download(fetched),
                                Err(error) => last_error = error.to_string(),
                            }
                            ctx.progress.uncredit_download(fetched);
                        }
                        failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((start, end, last_error));
                    }
                })
                .await;
        }
        self.check_cancelled()?;

        let failed = std::mem::take(&mut *failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        let valid = failed.is_empty() && {
            let _validating = self.progress.enter(Phase::Validating);
            match spec.checksum {
                Some(checksum) => self.verify(checksum, &spec.dest).await?,
                None => true,
            }
        };
        if !valid {
            let _ = tokio::fs::remove_file(&spec.dest).await;
            let lost: u64 = failed.iter().map(|(start, end, _)| end + 1 - start).sum();
            self.progress.uncredit_download(size - lost);
            let failed = if failed.is_empty() { vec![(0, size.saturating_sub(1), "md5 mismatch after chunked download".to_owned())] } else { failed };
            if track {
                for (start, end, error) in &failed {
                    self.fail(&spec.key, &format!("{start}-{end}"), error);
                }
            }
            return Err(format!("{}: {} chunks failed", spec.key, failed.len()).into());
        }
        finish();
        Ok(())
    }
}
