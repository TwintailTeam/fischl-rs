use crate::engine::{FetchSpec, JobContext, Phase};
use crate::games::GameModule;
use crate::utils::checksum::Checksum;
use crate::utils::downloader::AsyncDownloader;
use crate::utils::error::Result;
use crate::utils::{extract_archive, strip_volume, url_file_name};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zipped {
    pub archives: Vec<(String, String)>,
    pub password: Option<String>,
}

pub(crate) fn specs(ctx: &JobContext, archives: &[(String, String)]) -> Result<Vec<FetchSpec>> {
    if archives.is_empty() {
        return Err("archive list is empty".into());
    }
    let mut specs = Vec::with_capacity(archives.len());
    for (url, hash) in archives {
        let name = url_file_name(url);
        if name.is_empty() {
            return Err(format!("no file name in {url:?}").into());
        }
        let checksum = if hash.trim().is_empty() { None } else { Some(Checksum::parse(hash)?) };
        specs.push(FetchSpec { url: url.clone(), dest: ctx.chunks().join(name), key: name.to_owned(), size: None, checksum, install_credit: 0, ranges: Vec::new() });
    }
    Ok(specs)
}

pub(crate) async fn fetch_all(ctx: &JobContext, specs: &[FetchSpec]) -> Result<bool> {
    let shared = ctx.clone();
    ctx.pool(ctx.parallelism.files)
        .run(specs.to_vec(), move |spec| {
            let ctx = shared.clone();
            async move {
                let size = AsyncDownloader::new(ctx.client.clone(), &spec.url, Some(ctx.options.cancel_token.clone())).await.ok().and_then(|head| head.length());
                ctx.progress.add_to_totals(size.unwrap_or(0), 0);
                let _ = ctx.fetch(FetchSpec { size, ..spec }, true).await;
            }
        })
        .await;
    ctx.check_cancelled()?;
    Ok(specs.iter().all(|spec| ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&spec.key)))
}

pub(crate) async fn extract_all(ctx: &JobContext, specs: &[FetchSpec], password: &Option<String>) -> Result<()> {
    let mut firsts: Vec<&FetchSpec> = Vec::new();
    for spec in specs {
        match firsts.iter_mut().find(|first| strip_volume(&first.key) == strip_volume(&spec.key)) {
            Some(first) if spec.key < first.key => *first = spec,
            Some(_) => (),
            None => firsts.push(spec),
        }
    }
    let (paths, secret) = (firsts.iter().map(|spec| spec.dest.clone()).collect::<Vec<_>>(), password.clone());
    let unpacked = tokio::task::spawn_blocking(move || {
        paths.iter().try_fold(0u64, |sum, path| {
            let mut archive = ttarchive::Archive::new(path);
            if let Some(secret) = &secret {
                archive = archive.set_password(secret.clone());
            }
            Ok::<u64, ttarchive::Error>(sum + archive.unpacked_size()?)
        })
    })
    .await??;
    ctx.progress.add_to_totals(0, unpacked);
    let _installing = ctx.progress.enter(Phase::Installing);
    for spec in firsts {
        ctx.check_cancelled()?;
        let (progress, seen) = (ctx.progress.clone(), AtomicU64::new(0));
        let cancel = ctx.immediate_cancel();
        extract_archive(spec.dest.clone(), ctx.staging(), false, password.clone(), cancel, move |done, _| {
            progress.credit_install(done.saturating_sub(seen.fetch_max(done, Ordering::SeqCst)));
        })
        .await?;
    }
    Ok(())
}

pub(crate) async fn download(ctx: &JobContext, archives: &[(String, String)], password: &Option<String>) -> Result<()> {
    ctx.prepare_dirs().await?;
    let specs = specs(ctx, archives)?;
    if !fetch_all(ctx, &specs).await? {
        return Ok(());
    }
    extract_all(ctx, &specs, password).await?;
    ctx.move_staging().await?;
    ctx.cleanup_dirs().await
}

impl GameModule for Zipped {
    const HTTP1_ONLY: bool = true;

    async fn download(&self, ctx: &JobContext) -> Result<()> { download(ctx, &self.archives, &self.password).await }
}
