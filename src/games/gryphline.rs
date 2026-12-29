use crate::engine::{FetchSpec, JobContext, Phase, move_all};
use crate::games::{GameModule, zipped};
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::{FischlError, Result};
use crate::utils::files::FileManager;
use crate::utils::{decrypt_game_files, encode_path, extract_archive, join_url, safe_relative_path};
use hdiffpatch_rs::patchers::{HDiff, PatchOptions};
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Deserialize)]
struct BeyondPatchIndex {
    vfs_base_path: String,
    files: Vec<ZippedPatchFile>,
}

#[derive(Deserialize)]
struct ZippedPatchFile {
    name: String,
    size: u64,
    patch: Option<Vec<ZippedHdiffEntry>>,
}

#[derive(Deserialize)]
struct ZippedHdiffEntry {
    base_file: String,
    patch: String,
}

#[derive(Deserialize)]
struct GameFile {
    path: String,
    md5: String,
    size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gryphline {
    pub archives: Vec<(String, String, u64)>,
    pub password: Option<String>,
    pub files_url: String,
}

impl GameModule for Gryphline {
    const HTTP1_ONLY: bool = true;

    async fn download(&self, ctx: &JobContext) -> Result<()> { zipped::Zipped { archives: self.archives.clone(), password: self.password.clone() }.download(ctx).await }

    async fn patch(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let specs = zipped::specs(ctx, &self.archives)?;
        let (game, staging) = (&ctx.options.game_path, ctx.staging());
        if ctx.options.preloaded {
            for spec in &specs {
                if !tokio::fs::try_exists(&spec.dest).await.unwrap_or(false) {
                    return Err(format!("preloaded archive {} is missing", spec.key).into());
                }
                if !ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&spec.key) {
                    if let Some(checksum) = spec.checksum
                        && !ctx.verify(checksum, &spec.dest).await?
                    {
                        return Err(format!("preloaded archive {} failed verification", spec.key).into());
                    }
                    ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(spec.key.clone());
                }
            }
        } else if !zipped::fetch_all(ctx, &specs).await? {
            return Ok(());
        }
        let Some(first) = specs.iter().min_by_key(|spec| &spec.key) else { return Err("archive list is empty".into()) };
        {
            let _installing = ctx.progress.enter(Phase::Installing);
            let (progress, seen, total) = (ctx.progress.clone(), AtomicU64::new(0), AtomicU64::new(0));
            extract_archive(first.dest.clone(), staging.clone(), false, self.password.clone(), ctx.immediate_cancel(), move |done, size| {
                progress.add_to_totals(0, size.saturating_sub(total.fetch_max(size, Ordering::SeqCst)));
                progress.credit_install(done.saturating_sub(seen.fetch_max(done, Ordering::SeqCst)));
            })
            .await?;
        }

        let manifest = tokio::fs::read(staging.join("patch.json")).await.map_err(|error| format!("patch.json: {error}"))?;
        let index: BeyondPatchIndex = serde_json::from_slice(&manifest)?;
        let vfs_base = index.vfs_base_path;
        ctx.progress.add_to_totals(0, index.files.iter().filter(|file| file.patch.is_some()).map(|file| file.size).sum());

        let _ = move_all(game, &staging.join("vfs_files").join("files"), &staging).await;

        let vfs_patch = staging.join("vfs_files").join("vfs_patch");
        let mut diff_dir = None;
        if let Ok(mut entries) = tokio::fs::read_dir(&vfs_patch).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("diff_") && entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
                    diff_dir = Some(format!("{name}/"));
                    break;
                }
            }
        }

        {
            let _installing = ctx.progress.enter(Phase::Installing);
            for file in &index.files {
                let Some(entries) = &file.patch else { continue };
                ctx.check_cancelled()?;
                let output = staging.join(&vfs_base).join(&file.name);
                if let Some(parent) = output.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let mut patched = false;
                for entry in entries.iter().filter(|entry| diff_dir.as_ref().is_none_or(|dir| entry.patch.starts_with(dir.as_str()))) {
                    ctx.check_cancelled()?;
                    let base = game.join(&vfs_base).join(&entry.base_file);
                    let patch = vfs_patch.join(&entry.patch);
                    if !tokio::fs::try_exists(&base).await.unwrap_or(false) || !tokio::fs::try_exists(&patch).await.unwrap_or(false) {
                        continue;
                    }
                    let mut hdiff = HDiff::new(base.to_string_lossy().into_owned(), patch.to_string_lossy().into_owned(), output.to_string_lossy().into_owned()).with_options(PatchOptions::default().with_threads(ctx.options.patch_threads));
                    if tokio::task::spawn_blocking(move || hdiff.apply()).await? {
                        patched = true;
                        break;
                    }
                }
                if patched {
                    ctx.progress.credit_install(file.size);
                } else if !entries.is_empty() {
                    ctx.fail(&file.name, &file.name, "no hdiff patch could be applied");
                }
            }
        }

        if let Ok(list) = tokio::fs::read_to_string(staging.join("delete_files.txt")).await {
            let deletes: Vec<String> = list.lines().filter_map(|line| safe_relative_path(line.trim()).ok()).collect();
            let manager = FileManager::new(game, &deletes, false, true, true)?;
            for line in &deletes {
                if let Err(error @ (FischlError::NotPermitted(_) | FischlError::Link(_))) = manager.remove(line).await {
                    ctx.fail(line, line, error);
                }
            }
        }
        let leftovers = ["vfs_files/", "patch.json", "delete_files.txt"];
        if let Ok(manager) = FileManager::new(&staging, &leftovers, false, true, true) {
            for leftover in leftovers {
                let _ = manager.remove(leftover).await;
            }
        }

        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        if self.files_url.is_empty() {
            return Err("gryphline files_url is empty".into());
        }
        let game = &ctx.options.game_path;
        let list = match tokio::fs::read(game.join("game_files")).await {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => fetch_bytes(&ctx.client, &join_url(&self.files_url, "game_files"), Some(&ctx.options.cancel_token)).await?,
            listed => listed?,
        };
        let mut specs = Vec::new();
        for line in decrypt_game_files(&list)?.lines().filter(|line| !line.trim().is_empty()) {
            let file: GameFile = serde_json::from_str(line)?;
            let key = safe_relative_path(&file.path)?;
            specs.push(FetchSpec { url: join_url(&self.files_url, &encode_path(&key)), dest: game.join(&key), key, size: Some(file.size), checksum: Some(Checksum::parse(&file.md5)?), install_credit: file.size, ranges: Vec::new() });
        }
        ctx.prepare_dirs().await?;
        let keep: Vec<String> = specs.iter().map(|spec| spec.key.clone()).collect();
        if let Some(only) = &ctx.options.only_files {
            specs.retain(|spec| only.contains(&spec.key));
        }
        let total = specs.iter().map(|spec| spec.install_credit).sum();
        ctx.progress.set_totals(total, total);
        ctx.fetch_all(specs).await?;
        if let Some(keep_files) = &ctx.options.keep_files {
            keep_files.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(keep);
        }
        ctx.cleanup_dirs().await
    }

    async fn preload(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        ctx.write_preload_marker().await?;
        zipped::fetch_all(ctx, &zipped::specs(ctx, &self.archives)?).await?;
        Ok(())
    }
}
