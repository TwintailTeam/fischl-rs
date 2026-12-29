use crate::engine::{FetchSpec, JobContext, Phase};
use crate::games::GameModule;
use crate::utils::checksum::Checksum;
use crate::utils::downloader::AsyncDownloader;
use crate::utils::error::Result;
use crate::utils::{extract_archive, url_file_name};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zipped {
    pub archives: Vec<(String, String, u64)>,
    pub password: Option<String>,
}

pub(crate) fn specs(ctx: &JobContext, archives: &[(String, String, u64)]) -> Result<Vec<FetchSpec>> {
    if archives.is_empty() {
        return Err("archive list is empty".into());
    }
    let mut specs = Vec::with_capacity(archives.len());
    for (url, hash, size) in archives {
        let name = url_file_name(url);
        if name.is_empty() {
            return Err(format!("no file name in {url:?}").into());
        }
        let checksum = if hash.trim().is_empty() { None } else { Some(Checksum::parse(hash)?) };
        specs.push(FetchSpec { url: url.clone(), dest: ctx.chunks().join(name), key: name.to_owned(), size: (*size > 0).then_some(*size), checksum, install_credit: 0, ranges: Vec::new() });
    }
    Ok(specs)
}

pub(crate) async fn fetch_all(ctx: &JobContext, specs: &[FetchSpec]) -> Result<bool> {
    ctx.progress.add_to_totals(specs.iter().filter_map(|spec| spec.size).sum(), 0);
    let shared = ctx.clone();
    ctx.pool(ctx.parallelism.files)
        .run(specs.to_vec(), move |spec| {
            let ctx = shared.clone();
            async move {
                let size = match spec.size {
                    Some(size) => Some(size),
                    None => {
                        let size = AsyncDownloader::new(ctx.client.clone(), &spec.url, Some(ctx.options.cancel_token.clone())).await.ok().and_then(|head| head.length());
                        ctx.progress.add_to_totals(size.unwrap_or(0), 0);
                        size
                    }
                };
                let _ = ctx.fetch(FetchSpec { size, ..spec }, true).await;
            }
        })
        .await;
    ctx.check_cancelled()?;
    Ok(specs.iter().all(|spec| ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&spec.key)))
}

impl GameModule for Zipped {
    const HTTP1_ONLY: bool = true;

    async fn download(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let specs = specs(ctx, &self.archives)?;
        if !fetch_all(ctx, &specs).await? {
            return Ok(());
        }
        let Some(first) = specs.iter().min_by_key(|spec| &spec.key) else { return Err("archive list is empty".into()) };
        let _installing = ctx.progress.enter(Phase::Installing);
        let (progress, seen, total) = (ctx.progress.clone(), AtomicU64::new(0), AtomicU64::new(0));
        extract_archive(first.dest.clone(), ctx.staging(), false, self.password.clone(), ctx.immediate_cancel(), move |done, size| {
            progress.add_to_totals(0, size.saturating_sub(total.fetch_max(size, Ordering::SeqCst)));
            progress.credit_install(done.saturating_sub(seen.fetch_max(done, Ordering::SeqCst)));
        })
        .await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }
}
