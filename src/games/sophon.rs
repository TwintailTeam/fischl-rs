use crate::engine::{CancelPolicy, FetchSpec, JobContext, Parallelism, ParallelismOptions, Phase, VerifyMode};
use crate::games::{GameModule, Operation};
use crate::utils::checksum::Checksum;
use crate::utils::downloader::fetch_bytes;
use crate::utils::error::{FischlError, Result};
use crate::utils::files::FileManager;
use crate::utils::sophon_proto::{ManifestFile, PatchChunk, PatchFile, SophonDiff, SophonManifest};
use crate::utils::{join_url, safe_relative_path};
use hdiffpatch_rs::patchers::{HDiff, PatchOptions};
use prost::Message;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sophon {
    pub manifest_url: String,
    pub chunk_base: String,
    pub version: String,
}

async fn decode<M: Message + Default + Send + 'static>(ctx: &JobContext, url: &str) -> Result<M> {
    let bytes = fetch_bytes(&ctx.client, url, Some(&ctx.options.cancel_token)).await?;
    tokio::task::spawn_blocking(move || -> Result<M> {
        let raw = ttarchive::codecs::zstd::decompress(&bytes, 0).map_err(|error| format!("sophon manifest: {error}"))?;
        M::decode(raw.as_slice()).map_err(|error| format!("sophon manifest: {error}").into())
    })
    .await?
}

fn unique_blobs(diff: &SophonDiff, version: &str) -> HashMap<String, (u64, String)> {
    let mut blobs: HashMap<String, (u64, String)> = HashMap::new();
    for chunk in diff.files.iter().filter_map(|file| file.chunks.get(version)) {
        let size = chunk.patch_size.max(chunk.patch_offset.saturating_add(chunk.patch_length));
        blobs.entry(chunk.patch_name.clone()).and_modify(|(known, _)| *known = (*known).max(size)).or_insert((size, chunk.patch_md5.clone()));
    }
    blobs
}

async fn release(ctx: &JobContext, file: &ManifestFile, uses: &Mutex<HashMap<String, usize>>) {
    for chunk in &file.chunks {
        let unused = {
            let mut uses = uses.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let count = uses.entry(chunk.chunk_name.clone()).or_default();
            *count = count.saturating_sub(1);
            *count == 0
        };
        if unused {
            let _ = tokio::fs::remove_file(ctx.chunks().join(&chunk.chunk_name)).await;
        }
    }
}

fn select(manifest: SophonManifest, only: Option<&HashSet<String>>) -> Result<(HashSet<String>, Vec<ManifestFile>)> {
    let mut files: Vec<ManifestFile> = manifest.files.into_iter().filter(|file| file.r#type != 64).collect();
    for file in &mut files {
        file.name = safe_relative_path(&file.name)?;
    }
    let keep = files.iter().map(|file| file.name.clone()).collect();
    if let Some(only) = only {
        files.retain(|file| only.contains(&file.name));
    }
    Ok((keep, files))
}

impl Sophon {
    async fn assemble_all(&self, ctx: &JobContext, root: &Path) -> Result<HashSet<String>> {
        ctx.prepare_dirs().await?;
        let manifest: SophonManifest = decode(ctx, &self.manifest_url).await?;
        let (keep, files) = select(manifest, ctx.options.only_files.as_ref())?;
        let download_total = files.iter().flat_map(|file| &file.chunks).map(|chunk| chunk.chunk_size).sum();
        ctx.progress.set_totals(download_total, files.iter().map(|file| file.size).sum());
        let mut uses: HashMap<String, usize> = HashMap::new();
        for chunk in files.iter().flat_map(|file| &file.chunks) {
            *uses.entry(chunk.chunk_name.clone()).or_default() += 1;
        }
        tokio::fs::create_dir_all(root).await?;

        let job = (ctx.clone(), root.to_path_buf(), self.chunk_base.clone(), Arc::new(Mutex::new(uses)));
        ctx.pool(ctx.parallelism.files)
            .run(files, move |file| {
                let (ctx, root, base, uses) = job.clone();
                async move {
                    let target = root.join(&file.name);
                    let compressed: u64 = file.chunks.iter().map(|chunk| chunk.chunk_size).sum();
                    let md5 = match Checksum::parse(&file.md5) {
                        Ok(md5) => md5,
                        Err(error) => return ctx.fail(&file.name, "", error),
                    };
                    let fast = ctx.operation == Operation::Repair && ctx.options.verify_mode == VerifyMode::SizeOnly;
                    let present = {
                        let _verifying = ctx.progress.enter(Phase::Verifying);
                        let verified = ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&file.name);
                        match tokio::fs::metadata(&target).await {
                            Ok(metadata) if verified => metadata.is_file(),
                            Ok(metadata) if fast => metadata.is_file() && metadata.len() == file.size,
                            Ok(metadata) => {
                                metadata.is_file()
                                    && match ctx.verify(md5, &target).await {
                                        Ok(valid) => valid,
                                        Err(_) => return,
                                    }
                            }
                            Err(_) => false,
                        }
                    };
                    if present {
                        ctx.progress.credit_download(compressed);
                        ctx.progress.credit_install(file.size);
                        ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name.clone());
                        return release(&ctx, &file, &uses).await;
                    }

                    let failed: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
                    for round in 0..4 {
                        if round > 0 {
                            let _ = tokio::fs::remove_file(&target).await;
                            for chunk in &file.chunks {
                                if let Ok(metadata) = tokio::fs::metadata(ctx.chunks().join(&chunk.chunk_name)).await {
                                    ctx.progress.uncredit_download(metadata.len().min(chunk.chunk_size));
                                }
                            }
                        }
                        failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
                        let created = async {
                            if let Some(parent) = target.parent() {
                                tokio::fs::create_dir_all(parent).await?;
                            }
                            tokio::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&target).await?.set_len(file.size).await
                        };
                        if let Err(error) = created.await {
                            failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((String::new(), error.to_string()));
                            continue;
                        }

                        let job = (ctx.clone(), target.clone(), base.clone(), failed.clone());
                        ctx.pool(ctx.parallelism.chunks)
                            .run(file.chunks.clone(), move |chunk| {
                                let (ctx, target, base, failed) = job.clone();
                                async move {
                                    let placed = async {
                                        let blob = ctx.chunks().join(&chunk.chunk_name);
                                        let spec = FetchSpec { url: join_url(&base, &chunk.chunk_name), dest: blob.clone(), key: chunk.chunk_name.clone(), size: Some(chunk.chunk_size), checksum: Some(Checksum::parse(&chunk.chunk_md5)?), install_credit: 0, ranges: Vec::new() };
                                        ctx.fetch(spec, false).await?;
                                        let offset = chunk.chunk_on_file_offset;
                                        let written = tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
                                            let mut out = std::fs::OpenOptions::new().write(true).open(&target)?;
                                            out.seek(SeekFrom::Start(offset))?;
                                            std::io::copy(&mut ttarchive::codecs::zstd::Reader::new(std::io::BufReader::new(std::fs::File::open(&blob)?), chunk.chunk_decompressed_size).limit_window(128 * 1024 * 1024), &mut out)?;
                                            Ok(out.stream_position()? - offset)
                                        })
                                        .await??;
                                        ctx.progress.disk.add_bytes(written);
                                        Ok::<(), FischlError>(())
                                    };
                                    if let Err(error) = placed.await {
                                        failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((chunk.chunk_name, error.to_string()));
                                    }
                                }
                            })
                            .await;
                        if ctx.options.cancel_token.load(Ordering::SeqCst) {
                            return;
                        }

                        let Ok(valid) = ({
                            let _validating = ctx.progress.enter(Phase::Validating);
                            ctx.verify(md5, &target).await
                        }) else {
                            return;
                        };
                        if valid {
                            ctx.progress.credit_install(file.size);
                            ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name.clone());
                            return release(&ctx, &file, &uses).await;
                        }
                    }

                    if ctx.operation != Operation::Repair {
                        let _ = tokio::fs::remove_file(&target).await;
                    }
                    let failed = std::mem::take(&mut *failed.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
                    if failed.is_empty() {
                        ctx.fail(&file.name, "", "md5 mismatch after 4 attempts");
                    }
                    for (chunk, error) in failed {
                        ctx.fail(&file.name, &chunk, error);
                    }
                }
            })
            .await;
        ctx.check_cancelled()?;
        Ok(keep)
    }

    async fn stage_blobs(&self, ctx: &JobContext, blobs: HashMap<String, (u64, String)>, download: bool) -> Arc<Mutex<HashSet<String>>> {
        let good: Arc<Mutex<HashSet<String>>> = Arc::default();
        let job = (ctx.clone(), self.chunk_base.clone(), good.clone());
        ctx.pool(ctx.parallelism.files)
            .run(blobs, move |(name, (size, md5))| {
                let (ctx, base, good) = job.clone();
                async move {
                    let dest = ctx.chunks().join(&name);
                    let valid = match Checksum::parse(&md5) {
                        Err(_) => false,
                        Ok(checksum) if download => {
                            let install_credit = if ctx.operation == Operation::Preload { size } else { 0 };
                            let spec = FetchSpec { url: join_url(&base, &name), dest, key: name.clone(), size: Some(size), checksum: Some(checksum), install_credit, ranges: Vec::new() };
                            ctx.fetch(spec, false).await.is_ok()
                        }
                        Ok(checksum) => {
                            let _verifying = ctx.progress.enter(Phase::Verifying);
                            match ctx.verify(checksum, &dest).await {
                                Ok(valid) => valid,
                                Err(_) => return,
                            }
                        }
                    };
                    if valid {
                        good.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(name);
                    }
                }
            })
            .await;
        good
    }
}

impl GameModule for Sophon {
    const PARALLELISM: ParallelismOptions = ParallelismOptions { files: Parallelism::Fixed(5), chunks: Parallelism::Fixed(24), install: Parallelism::Fixed(5) };

    fn cancel_policy(operation: Operation) -> CancelPolicy {
        match operation {
            Operation::Download | Operation::Repair => CancelPolicy::Immediate,
            Operation::Patch | Operation::Preload => CancelPolicy::Graceful,
        }
    }

    async fn download(&self, ctx: &JobContext) -> Result<()> {
        self.assemble_all(ctx, &ctx.staging()).await?;
        ctx.move_staging().await?;
        ctx.cleanup_dirs().await
    }

    async fn patch(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        let mut diff: SophonDiff = decode(ctx, &self.manifest_url).await?;
        let blobs = unique_blobs(&diff, &self.version);
        let deletes = diff.delete_files.remove(&self.version);
        let mut files: Vec<(usize, PatchFile, PatchChunk)> = diff.files.into_iter().enumerate().filter_map(|(index, mut file)| file.chunks.remove(&self.version).map(|chunk| (index, file, chunk))).collect();
        for (_, file, chunk) in &mut files {
            file.name = safe_relative_path(&file.name)?;
            if !chunk.original_filename.is_empty() {
                chunk.original_filename = safe_relative_path(&chunk.original_filename)?;
            }
        }
        let download_total = blobs.values().map(|(size, _)| size).sum();
        ctx.progress.set_totals(download_total, files.iter().map(|(_, _, chunk)| chunk.patch_length).sum());
        tokio::fs::create_dir_all(ctx.staging()).await?;
        if ctx.options.preloaded {
            ctx.progress.credit_download(download_total);
        }
        let good = self.stage_blobs(ctx, blobs, !ctx.options.preloaded).await;
        ctx.check_cancelled()?;

        let shared = ctx.clone();
        ctx.pool(ctx.parallelism.install)
            .run(files, move |(index, file, chunk)| {
                let (ctx, good) = (shared.clone(), good.clone());
                async move {
                    let output = ctx.staging().join(&file.name);
                    let md5 = match Checksum::parse(&file.md5) {
                        Ok(md5) => md5,
                        Err(error) => return ctx.fail(&file.name, &chunk.patch_name, error),
                    };
                    let present = {
                        let _verifying = ctx.progress.enter(Phase::Verifying);
                        let verified = ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&file.name);
                        tokio::fs::try_exists(&output).await.unwrap_or(false)
                            && (verified
                                || match ctx.verify(md5, &output).await {
                                    Ok(valid) => valid,
                                    Err(_) => return,
                                })
                    };
                    if present {
                        ctx.progress.credit_install(chunk.patch_length);
                        ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name.clone());
                        return;
                    }
                    if !good.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&chunk.patch_name) {
                        return ctx.fail(&file.name, &chunk.patch_name, "patch blob is missing or invalid");
                    }

                    let installed = {
                        let _installing = ctx.progress.enter(Phase::Installing);
                        let chunks = ctx.chunks();
                        let blob = chunks.join(&chunk.patch_name);
                        let diff = chunks.join(format!("{}_{index}.hdiff", chunk.patch_name));
                        let empty = chunks.join(format!("{}_{index}.empty", chunk.patch_name));
                        let from_empty = chunk.original_filename.is_empty();
                        let source = if from_empty { empty.clone() } else { ctx.options.game_path.join(&chunk.original_filename) };
                        let options = PatchOptions::default().with_threads(ctx.options.patch_threads);
                        let (output, offset, length) = (output.clone(), chunk.patch_offset, chunk.patch_length);
                        tokio::task::spawn_blocking(move || -> Result<()> {
                            if !from_empty && !source.is_file() {
                                return Err(format!("patch source {} does not exist", source.display()).into());
                            }
                            if let Some(parent) = output.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            let mut reader = std::fs::File::open(&blob)?;
                            reader.seek(SeekFrom::Start(offset))?;
                            let mut slice = reader.take(length);
                            let mut magic = Vec::with_capacity(7);
                            (&mut slice).take(7).read_to_end(&mut magic)?;
                            let raw = from_empty && !magic.starts_with(b"HDIFF13");
                            let mut out = std::fs::File::create(if raw { &output } else { &diff })?;
                            out.write_all(&magic)?;
                            std::io::copy(&mut slice, &mut out)?;
                            drop(out);
                            if raw {
                                return Ok(());
                            }
                            if from_empty {
                                std::fs::File::create(&empty)?;
                            }
                            let applied = HDiff::new(source.to_string_lossy().into_owned(), diff.to_string_lossy().into_owned(), output.to_string_lossy().into_owned()).with_options(options).apply();
                            let _ = std::fs::remove_file(&diff);
                            if from_empty {
                                let _ = std::fs::remove_file(&empty);
                            }
                            if applied { Ok(()) } else { Err("hdiff patch failed to apply".into()) }
                        })
                        .await
                    };
                    if let Err(error) = installed.unwrap_or_else(|error| Err(error.into())) {
                        let _ = tokio::fs::remove_file(&output).await;
                        return ctx.fail(&file.name, &chunk.patch_name, error);
                    }

                    let Ok(valid) = ({
                        let _validating = ctx.progress.enter(Phase::Validating);
                        ctx.verify(md5, &output).await
                    }) else {
                        return;
                    };
                    if valid {
                        ctx.progress.credit_install(chunk.patch_length);
                        ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name.clone());
                    } else {
                        let _ = tokio::fs::remove_file(&output).await;
                        ctx.fail(&file.name, &chunk.patch_name, "md5 mismatch after patching");
                    }
                }
            })
            .await;
        ctx.check_cancelled()?;

        ctx.move_staging().await?;
        let failed = !ctx.failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_empty();
        let deletes: Vec<String> = deletes.into_iter().flat_map(|deletes| deletes.files).filter(|_| !failed).filter_map(|file| safe_relative_path(&file.name).ok()).collect();
        let manager = FileManager::new(&ctx.options.game_path, &deletes, false, false, true)?;
        for name in &deletes {
            match manager.remove(name).await {
                Err(error @ (FischlError::NotPermitted(_) | FischlError::Link(_))) => ctx.fail(name, name, error),
                Err(error) => return Err(error),
                Ok(_) => (),
            }
        }
        if !ctx.options.preloaded && !failed {
            ctx.cleanup_dirs().await?;
        }
        Ok(())
    }

    async fn repair(&self, ctx: &JobContext) -> Result<()> {
        let keep = self.assemble_all(ctx, &ctx.options.game_path).await?;
        ctx.finish_repair(keep).await
    }

    async fn preload(&self, ctx: &JobContext) -> Result<()> {
        ctx.prepare_dirs().await?;
        ctx.write_preload_marker().await?;
        let diff: SophonDiff = decode(ctx, &self.manifest_url).await?;
        let blobs = unique_blobs(&diff, &self.version);
        let total = blobs.values().map(|(size, _)| size).sum();
        ctx.progress.set_totals(total, total);

        let good = self.stage_blobs(ctx, blobs, true).await;
        ctx.check_cancelled()?;
        let good = good.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for file in &diff.files {
            let Some(chunk) = file.chunks.get(&self.version) else { continue };
            if good.contains(&chunk.patch_name) {
                ctx.verified.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(file.name.clone());
            } else {
                ctx.fail(&file.name, &chunk.patch_name, "patch blob download failed");
            }
        }
        Ok(())
    }
}
