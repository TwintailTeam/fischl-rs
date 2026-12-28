use crate::engine::{FetchSpec, JobContext, Phase};
use crate::games::{GameModule, Operation};
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::{FischlError, Result};
use crate::utils::files::FileManager;
use crate::utils::{encode_path, extract_archive, join_url, safe_relative_path};
use hdiffpatch_rs::patchers::{KrDiff, PatchOptions};
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Deserialize)]
struct KuroIndex {
    resource: Vec<KuroResource>,
    #[serde(rename = "deleteFiles")]
    delete_files: Option<Vec<String>>,
    #[serde(rename = "patchInfos")]
    patch_infos: Option<Vec<KuroPatch>>,
    #[serde(rename = "zipInfos")]
    zip_infos: Option<Vec<KuroPatch>>,
    #[serde(rename = "groupInfos")]
    group_infos: Option<Vec<KuroGroup>>,
}

#[derive(Deserialize)]
struct KuroResource {
    dest: String,
    md5: String,
    size: u64,
    #[serde(rename = "chunkInfos")]
    chunk_infos: Option<Vec<KuroChunk>>,
}

#[derive(Deserialize)]
struct KuroChunk {
    start: u64,
    end: u64,
    md5: String,
}

#[derive(Deserialize)]
struct KuroPatch {
    dest: String,
    entries: Vec<KuroEntry>,
}

#[derive(Deserialize)]
struct KuroGroup {
    dest: String,
    #[serde(rename = "dstFiles", default)]
    dst_files: Vec<KuroEntry>,
}

#[derive(Deserialize)]
struct KuroEntry {
    dest: String,
    size: u64,
    md5: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kuro {
    pub manifest_url: String,
    pub manifest_md5: String,
    pub base_url: String,
    pub resources_url: String,
}

async fn pending(ctx: &JobContext, specs: Vec<FetchSpec>) -> Vec<FetchSpec> {
    let pending: Arc<Mutex<Vec<FetchSpec>>> = Arc::default();
    let job = (ctx.clone(), pending.clone());
    ctx.pool(ctx.parallelism.files)
        .run(specs, move |spec| {
            let (ctx, pending) = job.clone();
            async move {
                let installed = ctx.options.game_path.join(&spec.key);
                let unchanged = match spec.checksum.filter(|_| ![".krzip", ".krdiff", ".krpdiff"].iter().any(|ext| spec.key.ends_with(ext))) {
                    Some(checksum) => {
                        let _verifying = ctx.progress.enter(Phase::Verifying);
                        tokio::fs::metadata(&installed).await.is_ok_and(|metadata| metadata.is_file() && Some(metadata.len()) == spec.size)
                            && match ctx.verify(checksum, &installed).await {
                                Ok(valid) => valid,
                                Err(_) => return,
                            }
                    }
                    None => false,
                };
                if unchanged {
                    ctx.progress.credit_download(spec.size.unwrap_or(0));
                    ctx.progress.credit_install(spec.install_credit);
                } else {
                    pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(spec);
                }
            }
        })
        .await;
    std::mem::take(&mut *pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

impl Kuro {
    async fn index(&self, ctx: &JobContext) -> Result<KuroIndex> {
        if self.manifest_url.is_empty() || self.base_url.is_empty() {
            return Err("kuro manifest_url or base_url is empty".into());
        }
        let bytes = fetch_bytes(&ctx.client, &self.manifest_url, Some(&ctx.options.cancel_token)).await?;
        if !self.manifest_md5.trim().is_empty() && Checksum::parse(&self.manifest_md5)? != Checksum::Md5(ttarchive::crypto::md5::digest(&bytes)) {
            return Err(format!("kuro index {} does not match md5 {}", self.manifest_url, self.manifest_md5.trim()).into());
        }
        let mut index: KuroIndex = serde_json::from_slice(&bytes)?;
        for resource in &mut index.resource {
            resource.dest = safe_relative_path(&resource.dest)?;
        }
        for info in index.zip_infos.iter_mut().chain(&mut index.patch_infos).flatten() {
            info.dest = safe_relative_path(&info.dest)?;
            for entry in &mut info.entries {
                entry.dest = safe_relative_path(&entry.dest)?;
            }
        }
        for group in index.group_infos.iter_mut().flatten() {
            group.dest = safe_relative_path(&group.dest)?;
            for entry in &mut group.dst_files {
                entry.dest = safe_relative_path(&entry.dest)?;
            }
        }
        for dest in index.delete_files.iter_mut().flatten() {
            *dest = safe_relative_path(dest)?;
        }
        Ok(index)
    }

    fn specs(&self, ctx: &JobContext, resources: &[KuroResource]) -> Result<Vec<FetchSpec>> {
        let patching = matches!(ctx.operation, Operation::Patch | Operation::Preload);
        if patching && self.resources_url.is_empty() {
            return Err("kuro resources_url is empty".into());
        }
        let root = if ctx.operation == Operation::Repair { ctx.options.game_path.clone() } else { ctx.staging() };
        let chunks = ctx.chunks();
        resources
            .iter()
            .map(|resource| {
                let container = patching && [".krzip", ".krdiff", ".krpdiff"].iter().any(|ext| resource.dest.ends_with(ext));
                let (base, dir) = if container { (&self.resources_url, &chunks) } else { (&self.base_url, &root) };
                let mut ranges = Vec::new();
                for chunk in resource.chunk_infos.iter().flatten() {
                    if chunk.start != ranges.last().map_or(0, |&(_, end, _)| end + 1) || chunk.end < chunk.start {
                        return Err(format!("kuro chunk list of {} is not contiguous", resource.dest).into());
                    }
                    ranges.push((chunk.start, chunk.end, Checksum::parse(&chunk.md5)?));
                }
                if ranges.last().is_some_and(|&(_, end, _)| end + 1 != resource.size) {
                    return Err(format!("kuro chunk list of {} does not cover its size", resource.dest).into());
                }
                Ok(FetchSpec { url: join_url(base, &encode_path(&resource.dest)), dest: dir.join(&resource.dest), key: resource.dest.clone(), size: Some(resource.size), checksum: Some(Checksum::parse(&resource.md5)?), install_credit: if container && ctx.operation == Operation::Patch { 0 } else { resource.size }, ranges })
            })
            .collect()
    }
}

impl GameModule for Kuro {
    async fn download(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let mut index = self.index(ctx).await?;
        if let Some(only) = &ctx.options.only_files {
            index.resource.retain(|resource| only.contains(&resource.dest));
        }
        let specs = self.specs(ctx, &index.resource)?;
        let total = index.resource.iter().map(|resource| resource.size).sum();
        ctx.progress.set_totals(total, total);
        tokio::fs::create_dir_all(ctx.staging()).await?;
        ctx.fetch_all(specs).await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn patch(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let index = self.index(ctx).await?;
        let (game, staging, chunks) = (&ctx.options.game_path, ctx.staging(), ctx.chunks());
        let preloaded = ctx.options.preloaded;
        tokio::fs::create_dir_all(&staging).await?;
        let is_raw = |dest: &str| ![".krzip", ".krdiff", ".krpdiff"].iter().any(|ext| dest.ends_with(ext));
        let unpacked = |info: &KuroPatch| info.entries.iter().map(|entry| entry.size).sum::<u64>();
        let in_place = async |entries: &[KuroEntry]| -> Result<bool> {
            for entry in entries {
                let staged = staging.join(&entry.dest);
                let path = if tokio::fs::try_exists(&staged).await.unwrap_or(false) { staged } else { game.join(&entry.dest) };
                let valid = tokio::fs::metadata(&path).await.is_ok_and(|metadata| metadata.is_file() && metadata.len() == entry.size)
                    && match entry.md5.as_deref().map(Checksum::parse) {
                        None => true,
                        Some(Ok(md5)) => ctx.verify(md5, &path).await?,
                        Some(Err(_)) => false,
                    };
                if !valid {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let available = async |dest: &str| if preloaded { tokio::fs::try_exists(chunks.join(dest)).await.unwrap_or(false) } else { ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(dest) };

        let mut zips = index.zip_infos.unwrap_or_default();
        let groups = index.group_infos.into_iter().flatten().map(|group| KuroPatch { dest: group.dest, entries: group.dst_files });
        let mut diffs: Vec<KuroPatch> = index.patch_infos.into_iter().flatten().chain(groups).collect();
        let download_total = index.resource.iter().map(|resource| resource.size).sum();
        let raw_total: u64 = index.resource.iter().filter(|resource| is_raw(&resource.dest)).map(|resource| resource.size).sum();
        let unpacked_total: u64 = zips.iter().chain(&diffs).map(unpacked).sum();
        ctx.progress.set_totals(download_total, unpacked_total + if preloaded { 0 } else { raw_total });

        if preloaded {
            ctx.progress.credit_download(download_total);
        } else {
            let mut specs = self.specs(ctx, &index.resource)?;
            {
                let _verifying = ctx.progress.enter(Phase::Verifying);
                for infos in [&mut zips, &mut diffs] {
                    let mut kept = Vec::new();
                    for info in std::mem::take(infos) {
                        ctx.check_cancelled()?;
                        if !info.entries.is_empty() && info.entries.iter().all(|entry| entry.md5.is_some()) && in_place(&info.entries).await? {
                            ctx.progress.credit_install(unpacked(&info));
                            ctx.progress.credit_download(specs.extract_if(.., |spec| spec.key == info.dest).filter_map(|spec| spec.size).sum());
                        } else {
                            if !tokio::fs::try_exists(chunks.join(&info.dest)).await.unwrap_or(false) {
                                ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&info.dest);
                            }
                            kept.push(info);
                        }
                    }
                    *infos = kept;
                }
            }
            ctx.fetch_all(pending(ctx, specs).await).await?;
        }

        {
            let _installing = ctx.progress.enter(Phase::Installing);
            for zip in &zips {
                ctx.check_cancelled()?;
                let archive = chunks.join(&zip.dest);
                if !available(&zip.dest).await {
                    if in_place(&zip.entries).await? {
                        ctx.progress.credit_install(unpacked(zip));
                    } else {
                        ctx.fail(&zip.dest, &zip.dest, "archive is missing and its files are not in place");
                    }
                    continue;
                }
                let seen = Arc::new(AtomicU64::new(0));
                let (progress, last) = (ctx.progress.clone(), seen.clone());
                let cancel = ctx.immediate_cancel();
                let extracted = extract_archive(archive.clone(), staging.clone(), false, None, cancel, move |done, _| {
                    let previous = last.fetch_max(done, Ordering::SeqCst);
                    if done > previous {
                        progress.credit_install(done - previous);
                    }
                })
                .await;
                if let Err(error) = extracted {
                    if matches!(error, FischlError::Cancelled) {
                        return Err(error);
                    }
                    ctx.fail(&zip.dest, &zip.dest, error);
                    let _ = tokio::fs::remove_file(&archive).await;
                }
                ctx.progress.credit_install(unpacked(zip).saturating_sub(seen.load(Ordering::SeqCst)));
            }

            for diff in &diffs {
                ctx.check_cancelled()?;
                let path = chunks.join(&diff.dest);
                if !available(&diff.dest).await {
                    if in_place(&diff.entries).await? {
                        ctx.progress.credit_install(unpacked(diff));
                    } else {
                        ctx.fail(&diff.dest, &diff.dest, "diff is missing and its files are not in place");
                    }
                    continue;
                }
                let mut krdiff = KrDiff::new(game.to_string_lossy().into_owned(), path.to_string_lossy().into_owned(), staging.to_string_lossy().into_owned()).with_options(PatchOptions::default().with_threads(ctx.options.patch_threads));
                if tokio::task::spawn_blocking(move || krdiff.apply()).await.unwrap_or(false) {
                    ctx.progress.credit_install(unpacked(diff));
                } else {
                    ctx.fail(&diff.dest, &diff.dest, "failed to apply krdiff");
                }
                match tokio::fs::remove_file(&path).await {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
                    _ => (),
                }
            }
        }

        if preloaded {
            let _moving = ctx.progress.enter(Phase::Moving);
            ctx.progress.emit(Phase::Moving);
            for resource in index.resource.iter().filter(|resource| is_raw(&resource.dest)) {
                if !tokio::fs::metadata(staging.join(&resource.dest)).await.is_ok_and(|metadata| metadata.is_file()) && !in_place(&[KuroEntry { dest: resource.dest.clone(), size: resource.size, md5: Some(resource.md5.clone()) }]).await? {
                    ctx.fail(&resource.dest, &resource.dest, "preloaded file is missing and not in place");
                }
            }
            let raw = index.resource.iter().map(|resource| &resource.dest).filter(|dest| is_raw(dest));
            let owned: Vec<&String> = raw.chain(zips.iter().chain(&diffs).flat_map(|info| info.entries.iter().map(|entry| &entry.dest))).collect();
            let manager = FileManager::new(game, &[] as &[&str], true, false, true)?;
            let staged = staging.strip_prefix(game).map(|relative| relative.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>().join("/")).map_err(|_| FischlError::NotPermitted(staging.clone()))?;
            for dest in owned {
                if tokio::fs::metadata(staging.join(dest)).await.is_ok_and(|metadata| metadata.is_file()) {
                    manager.rename(&format!("{staged}/{dest}"), dest).await?;
                }
            }
        } else {
            ctx.move_staging().await?;
            ctx.cleanup_dirs().await?;
        }

        let deletes = index.delete_files.unwrap_or_default();
        let manager = FileManager::new(game, &deletes, false, true, true)?;
        for dest in &deletes {
            if let Err(error @ (FischlError::NotPermitted(_) | FischlError::Link(_))) = manager.remove(dest).await {
                ctx.fail(dest, dest, error);
            }
        }
        Ok(())
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let mut index = self.index(ctx).await?;
        let keep = index.resource.iter().map(|resource| resource.dest.clone()).collect();
        if let Some(only) = &ctx.options.only_files {
            index.resource.retain(|resource| only.contains(&resource.dest));
        }
        let specs = self.specs(ctx, &index.resource)?;
        let total = index.resource.iter().map(|resource| resource.size).sum();
        ctx.progress.set_totals(total, total);
        ctx.fetch_all(specs).await?;
        ctx.finish_repair(keep).await
    }

    async fn preload(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let index = self.index(ctx).await?;
        let specs = self.specs(ctx, &index.resource)?;
        ctx.write_preload_marker().await?;
        let total = index.resource.iter().map(|resource| resource.size).sum();
        ctx.progress.set_totals(total, total);
        ctx.fetch_all(pending(ctx, specs).await).await
    }
}
